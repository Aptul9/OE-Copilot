import fs from "node:fs";
import path from "node:path";
import { DownloadArgs, FILE_UPLOAD, parseArgs, stagedUploads, type CommandType, type DownloadResult } from "@/shared/slot-db/commands";
import { cmdProgressKey, cmdResultKey } from "@/shared/slot-db/state";
import type { Outcome } from "../commands";
import { fetchShared } from "../files/download";
import type { Source } from "../files/drive";
import { FileFail, type Reason } from "../files/fail";
import { SaysNo, type RelayFiles } from "../files/relay";
import { BACK_MS, maySend, sendFiles, tokenOf } from "../files/send";
import { downloadFile, NoRoom } from "../logic/files";
import { errorText, log } from "../log";
import type { PendingCommand } from "../store/slot-store";
import type { Light } from "./context";

// The files of a relay joined to a server, with RELAY_ENGINE=node. A sendfile: the uploads of the app from the server to
// this computer, then to the account's OneDrive, then one message. A download: from SharePoint to this computer, then to
// the server. Each runs as a task beside the loop (commands.ts), is never whole in memory, and leaves nothing on this
// computer.

const ACCOUNT_MS = 20_000;
const MAX_FILES = 5;
// Reasons that say something of the account, not of this file
const OF_THE_ACCOUNT: readonly Reason[] = ["mcas", "no-grant", "policy", "no-drive", "binding"];

const MCAS = "The tenant controls the session with Defender for Cloud Apps, so files cannot be downloaded here: open it in Teams.";
const UNKNOWN = "The relay does not know whether the tenant controls this session, so it downloads nothing: open the file in Teams.";
const SIGN_IN = "The Teams sign-in of this account gives no access to files now.";
const FAILED = "Microsoft did not give the file.";
const NOT_STORED = "The file did not reach the server.";
const NO_ROOM = "The computer of the relay does not have room for this file: it keeps 5 GB of its disk free.";

// A name that is only a name: something in it, at most 255 UTF-16 units, no path and no control character
const isName = (n: unknown): n is string => typeof n === "string" && !["", ".", ".."].includes(n.trim()) && n.length <= 255 && !/[\\/\p{Cc}]/u.test(n);

// The files and the caption of a sendfile, refused whole when anything is not as the web app writes it
function readCommand(arg2: string): { files: { file: string; name: string }[]; text: string } {
  try {
    const { files, text = "" } = JSON.parse(arg2) as { files: { file: string; name: string }[]; text?: string };
    const good = files.every((f) => FILE_UPLOAD.test(f.file) && isName(f.name)) && new Set(files.map((f) => f.file)).size === files.length;
    if (good && files.length && files.length <= MAX_FILES && typeof text === "string") return { files, text };
  } catch {
    // no JSON, or no such fields
  }
  throw new FileFail("upload", "input");
}

// How far a command is, 0 to 100, for the app: once a second at most, in hundredths, since one of a hundred of a large
// file takes longer than the app waits for a sign of life
function reporter(l: Light, id: number) {
  let at = 0;
  let told = -1;
  return (percent: number) => {
    const p = Math.floor(percent * 100) / 100;
    if (p === told || (Date.now() - at < 1000 && p < 100)) return;
    at = Date.now();
    told = p;
    l.store.setState(cmdProgressKey(id), String(p));
  };
}

const source = (file: fs.promises.FileHandle, size: number): Source => ({
  size,
  async read(at, length) {
    const body = Buffer.allocUnsafe(length);
    for (let n = 0; n < length; ) {
      const { bytesRead } = await file.read(body, n, length - n, at + n);
      if (!bytesRead) throw new Error("shorter than it was");
      n += bytesRead;
    }
    return body;
  },
});

// A copy of a file here goes once it was used. Windows can hold a file somebody still looks at (an antivirus): tried
// again for a moment, then left to the next start of the relay, since the command is over whatever happens to its copy.
async function drop(file: string) {
  await fs.promises.rm(file, { force: true, recursive: true, maxRetries: 5, retryDelay: 200 }).catch((e: unknown) => log.warn("files", `copy left behind: ${errorText(e)}`));
}

async function sendFile(l: Light, f: RelayFiles, { id, arg1: chat, arg2 }: PendingCommand): Promise<Outcome> {
  const { uploadsDir } = l.config;
  const report = reporter(l, id);
  const open: fs.promises.FileHandle[] = [];
  try {
    const { files, text } = readCommand(arg2);
    const conv = l.list.ids.get(chat);
    if (!conv) throw new FileFail("recipients", "chat");
    const me = await f.who(ACCOUNT_MS);
    await maySend(f, me);
    report(0);
    const items: { name: string; data: Source }[] = [];
    for (const [i, { file, name }] of files.entries()) {
      const target = path.join(uploadsDir, file);
      await f.link.fetchUpload(file, target, (share) => report(((i + share) / files.length) * 50)).catch((e: unknown) => {
        if (!f.signal.aborted) log.warn("files", `not from the server: ${errorText(e)}`, { id });
        throw new FileFail("upload", e instanceof NoRoom ? "no room" : "not from the server");
      });
      const handle = await fs.promises.open(target);
      open.push(handle);
      const { size } = await handle.stat();
      if (!size) throw new FileFail("empty", "empty");
      items.push({ name, data: source(handle, size) });
    }
    await sendFiles(f, me, conv, items, text, (share) => report(50 + share * 50));
    return "done";
  } catch (e) {
    if (f.signal.aborted) throw e;
    const why = e instanceof FileFail ? e : new FileFail("upload", "");
    log.warn("files", "not sent", { id, reason: why.reason, detail: why.detail || undefined });
    l.store.setState(cmdResultKey(id), JSON.stringify({ reason: why.reason, detail: why.detail }));
    if (OF_THE_ACCOUNT.includes(why.reason)) f.recheck();
    return "failed";
  } finally {
    await Promise.all(open.map((h) => h.close()));
    for (const file of stagedUploads(arg2)) await drop(path.join(uploadsDir, file));
  }
}

async function download(l: Light, f: RelayFiles, { id, arg1: url, arg2 }: PendingCommand): Promise<Outcome> {
  const { name } = parseArgs(DownloadArgs, arg2);
  const report = reporter(l, id);
  const file = downloadFile(url, name);
  // never under its own name here: a relay that is killed leaves no half file that looks like a whole one
  const local = path.join(l.config.filesDir, `${file}.part`);
  const end = (outcome: Outcome, result: DownloadResult | { error: string }): Outcome => {
    l.store.setState(cmdResultKey(id), JSON.stringify(result));
    return outcome;
  };
  let said = FAILED;
  try {
    report(0);
    if (!(await f.link.hasFile(file).catch(() => false))) {
      const me = await f.who(ACCOUNT_MS);
      const token = async () => {
        await f.who(BACK_MS);
        return tokenOf(f, me);
      };
      fs.mkdirSync(l.config.filesDir, { recursive: true });
      await fetchShared(url, local, { token, signal: f.signal, onShare: (share) => report(share * 50) });
      said = NOT_STORED;
      await f.link.storeFile(file, local, (share) => report(50 + share * 50));
    }
    return end("done", { f: file });
  } catch (e) {
    if (f.signal.aborted) throw e;
    log.warn("files", `not downloaded: ${errorText(e)}`, { id });
    if (e instanceof FileFail) said = e.reason === "mcas" ? MCAS : e.reason === "no-light" ? UNKNOWN : e.detail === "network" ? FAILED : SIGN_IN;
    return end("failed", { error: e instanceof NoRoom ? NO_ROOM : e instanceof SaysNo ? e.message : said });
  } finally {
    await drop(local);
  }
}

// The task of a sendfile or a download the loop has started. A stop of the relay leaves the command running: the next
// start ends it as unconfirmed, never run again. `after`: what the loop does once a message is out.
export function startFile(l: Light, f: RelayFiles, cmd: PendingCommand, after: () => Promise<unknown>) {
  const sending = cmd.type === "sendfile";
  const done = (sending ? sendFile(l, f, cmd) : download(l, f, cmd))
    .then(async (outcome) => {
      if (sending && outcome === "done") await after().catch(() => undefined);
      l.store.finishCommand(cmd.id, outcome);
    })
    .catch((e: unknown) => {
      if (f.signal.aborted) return;
      log.warn("cmd", errorText(e), { id: cmd.id, type: cmd.type });
      l.store.finishCommand(cmd.id, "failed");
    })
    .finally(() => {
      if (sending) f.sending = null;
      else f.downloading = null;
    });
  if (sending) f.sending = { chat: cmd.arg1, done };
  else f.downloading = done;
}

// A file on its way: a command running then is not one an agent that stopped left
export const moving = (f: RelayFiles | null | undefined) => !!(f?.sending || f?.downloading);

// The commands of a chat that post nothing in it: a file on its way there holds them not
const BESIDE_A_FILE: readonly string[] = ["download", "open", "members", "meeting"] satisfies CommandType[];

// For one pass over the commands that wait, in order: whether each has to wait for a file. While one goes to a chat
// another sendfile waits, and so does every command that changes that chat, or the chat of any command that waits, so the
// messages of a chat keep their order. A download holds no chat, one at a time. What waits for a file does not expire.
export function behindFiles(f: RelayFiles) {
  const chats = new Set<string>();
  let fileWaiting = false;
  return ({ id, type, arg1 }: PendingCommand): boolean => {
    const file = type === "sendfile";
    const waits =
      type === "download"
        ? !!f.downloading
        : !BESIDE_A_FILE.includes(type) && ((!!arg1 && (f.sending?.chat === arg1 || chats.has(arg1))) || (file && (!!f.sending || fileWaiting)));
    if (!waits) return void f.held.delete(id), false;
    f.held.add(id);
    if (type !== "download") {
      fileWaiting ||= file;
      if (arg1) chats.add(arg1);
    }
    return true;
  };
}
