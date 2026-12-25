import type { CsaChat } from "../light/api";
import { TEAMS_WEB_CLIENT } from "../light/session-auth";
import { GRAPH, SignedOut } from "../light/token";
import { errorText, log } from "../log";
import { parseJwtClaims, sendFilesMessage, type FileRef, type TeamsAuth } from "../teams/chatsvc";
import { ensureFolder, Made, PACE, upload, type Pace, type Source } from "./drive";
import { FileFail } from "./fail";
import { ask, GRAPH_API, guid, Miss, type Work } from "./graph";
import { currentRecipients, linkFor } from "./share";

// A file for a chat from a relay: stored in the account's own OneDrive and referenced by one message, by the rules of the
// light agent (webapp-rs, src/agent/files/mod.rs). The grant is checked before anything is uploaded, and every refusal
// carries one of the reasons of fail.ts.

// The account signed in: tenant and object id as lower case GUIDs, and its token for the chat service
export type Who = { tenant: string; oid: string; auth: TeamsAuth };

export type Sender = {
  // the account signed in now, waited for `ms` at most; FileFail when there is none, or behind Defender for Cloud Apps
  who(ms: number): Promise<Who>;
  // an access token of its sign-in
  token(scope: string): Promise<string>;
  // every chat of it, read now
  chats(): Promise<CsaChat[]>;
  // the stop of the relay
  signal: AbortSignal;
};

// phase: everything before the message (check, folder, members, uploads, links), and the time of its files at SLOWEST
export type Limits = { phase: number; cleanup: number; pace: Pace };
const LIMITS: Limits = { phase: 80_000, cleanup: 20_000, pace: PACE };
// The slowest upload a send still waits for, in bytes a second: 2 Mbit/s, what a home line gives
const SLOWEST = 250_000;
// The engine identifies the account again after a relay:login
export const BACK_MS = 2 * 60_000;

const FILES_SCOPES = ["Files.ReadWrite", "Files.ReadWrite.All"];

const sameAccount = (token: string, who: Who) => {
  const c = parseJwtClaims(token);
  return guid(c.tid) === who.tenant && guid(c.oid) === who.oid;
};

// The gate of a file send: the Graph token belongs to the account signed in, holds the file scope, and its drive is a
// business drive of the same person
export async function checkGrant(w: Work, token: string, who: Who) {
  const c = parseJwtClaims(token);
  if (guid(c.tid) !== who.tenant) throw new FileFail("binding", "tenant");
  if (guid(c.oid) !== who.oid) throw new FileFail("binding", "oid");
  if (c.appid !== TEAMS_WEB_CLIENT) throw new FileFail("binding", "client");
  if (!(c.scp ?? "").split(/\s+/).some((s) => FILES_SCOPES.includes(s))) throw new FileFail("no-grant", "scope");
  const r = await ask(w, { method: "GET", url: `${GRAPH_API}/me/drive?$select=id,driveType,owner`, token, ms: 15_000 }).catch((e: unknown) =>
    Promise.reject(e instanceof Miss ? new FileFail("policy", "drive gave no answer") : e),
  );
  if (r.status === 400 || r.status === 404) throw new FileFail("no-drive", `HTTP ${r.status}`);
  if (!r.ok) throw new FileFail("policy", `HTTP ${r.status}`);
  if (typeof r.json.id !== "string" || !r.json.id) throw new FileFail("no-drive", "no drive id");
  if (r.json.driveType !== "business") throw new FileFail("binding", "driveType");
  const owner: unknown = r.json.owner?.user?.id;
  if (typeof owner === "string" && owner && owner.toLowerCase() !== who.oid) throw new FileFail("binding", "drive owner");
}

// The token for Graph: a refusal of Microsoft is final, a failure of the network says nothing of the account
const graphToken = (s: Sender) =>
  s.token(GRAPH).catch((e: unknown) => Promise.reject(e instanceof SignedOut || /^token endpoint 4(?!29)/.test(errorText(e)) ? new FileFail("no-grant", "scope") : new FileFail("upload", "network")));

// The same, of the account the command started with
export async function tokenOf(s: Sender, me: Who): Promise<string> {
  const token = await graphToken(s);
  if (!sameAccount(token, me)) throw new FileFail("binding", "changed");
  return token;
}

// Whether the account may send files at all, before a byte of them moves
export async function maySend(s: Sender, me: Who) {
  await checkGrant({ until: Date.now() + LIMITS.phase, signal: s.signal }, await graphToken(s), me);
}

// Sends the files to the conversation as one message, from `me`, the account signed in when the command started. The
// account is checked again before each upload, each link and the message: another one ends the send, and so does a member
// who came or left meanwhile. The items made so far go again after a failure or a refused message. A message that may have
// been posted (unknown) leaves every item where it is: the files may be the ones the message shows. tell: how much of the
// files Microsoft has, 0 to 1.
export async function sendFiles(s: Sender, me: Who, conv: string, items: readonly { name: string; data: Source }[], caption: string, tell: (share: number) => void, limits = LIMITS) {
  const bytes = items.reduce((sum, i) => sum + i.data.size, 0);
  const made = new Made((n) => tell(Math.min(1, n / bytes)));
  const w: Work = { until: Date.now() + limits.phase + (bytes / SLOWEST) * 1000, signal: s.signal };
  // the last one of this account, for the cleanup
  let token = "";
  const same = async (): Promise<Who> => {
    const now = await s.who(BACK_MS);
    if (now.tenant !== me.tenant || now.oid !== me.oid) throw new FileFail("binding", "changed");
    return now;
  };
  // the token of the start may run out during a long upload: each step takes the one of now, and the last one only while
  // the network fails, never after a refusal
  const graph = async () => {
    const now = await graphToken(s).catch((e: unknown) => (token && e instanceof FileFail && e.detail === "network" ? token : Promise.reject(e)));
    if (token && !sameAccount(now, me)) throw new FileFail("binding", "changed");
    return (token = now);
  };
  const undo = async () => {
    if (!token) return;
    const left = await made.undo({ until: Date.now() + limits.cleanup, signal: s.signal }, token);
    if (left.items || left.sessions) log.warn("files", "cleanup did not finish", left);
  };
  let refs: FileRef[];
  let now: Who;
  try {
    now = await same();
    await checkGrant(w, await graph(), me);
    await ensureFolder(w, token, limits.pace);
    const members = () => currentRecipients(s.chats, conv, me.oid);
    const people = await members();
    for (const i of items) {
      await same();
      await upload(w, await graph(), i.name, i.data, made, limits.pace);
    }
    refs = [];
    for (const i of made.items) {
      await same();
      // the chat with oneself has no one to share with: no link, the message names the item
      const url = people.length ? await linkFor(w, await graph(), i, people) : i.webDavUrl || i.webUrl;
      if (!url.trim()) throw new FileFail("upload", "url");
      refs.push({ id: i.etagGuid, name: i.name, url });
    }
    if ((await members()).join() !== people.join()) throw new FileFail("recipients", "changed");
    now = await same();
    s.signal.throwIfAborted();
  } catch (e) {
    if (!s.signal.aborted) await undo();
    throw e;
  }
  const posted = await sendFilesMessage(now.auth, conv, refs, caption);
  if ("unknown" in posted) throw new FileFail("unknown", posted.unknown);
  if ("rejected" in posted) {
    await undo();
    throw new FileFail("rejected", `status ${posted.rejected}`);
  }
}
