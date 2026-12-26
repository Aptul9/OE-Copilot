import { FileFail, type Detail } from "./fail";
import { ask, enc, GRAPH_API, isHttps, Miss, passing, pause, retryAfter, type Answer, type Ask, type Work } from "./graph";

// The upload of a file to the "Microsoft Teams Chat Files" folder of the account's own OneDrive, as the light agent does
// it (webapp-rs, src/agent/files/drive.rs): a free name, one upload session, ranges in order. Graph calls carry the
// access token; the upload address is a secret of its own and every request to it goes out without one. An item that was
// completed is recorded for the caller before it is checked.

const CHAT_FILES = "Microsoft Teams Chat Files";
const FOLDER = `${GRAPH_API}/me/drive/root:/${enc(CHAT_FILES)}`;

// A range of an upload: ten times 327,680 bytes
const CHUNK = 3_276_800;
// Names tried for one file, the plain one included
const PROBES = 50;
const MAX_UNITS = 255;
const MAX_EXT = 64;
const CALL_MS = 15_000;
const RANGE_MS = 60_000;
const DELETE_MS = 10_000;

// The size of a range and the waits before each retry of a failed one
export type Pace = { chunk: number; backoff: readonly number[] };
export const PACE: Pace = { chunk: CHUNK, backoff: [1000, 2000, 4000] };

// The bytes of one upload, read a range at a time: a large file is never whole in memory
export type Source = { size: number; read(at: number, length: number): Promise<Buffer> };

// An item as the last range of its upload answered; a field the answer lacked is empty or 0
export type Uploaded = { driveId: string; itemId: string; name: string; webUrl: string; webDavUrl: string; etagGuid: string; size: number };

// What the uploads of one send have made: the items, and the sessions still open, whose addresses are secrets
export class Made {
  readonly items: Uploaded[] = [];
  readonly open = new Set<string>();

  // tell: the bytes Microsoft has accepted of all the files
  constructor(private readonly tell: (bytes: number) => void = () => undefined) {}

  accepted(n: number) {
    this.tell(this.items.reduce((sum, i) => sum + i.size, 0) + n);
  }

  // Closed once the answer is a success or a 404
  async close(w: Work, url: string) {
    const r = await ask(w, { method: "DELETE", url, ms: DELETE_MS }).catch(() => null);
    if (r?.ok || r?.status === 404) this.open.delete(url);
  }

  // Deletes the items made, and only them, then cancels the sessions still open. How many of both are left.
  async undo(w: Work, token: string): Promise<{ items: number; sessions: number }> {
    let items = 0;
    for (const i of this.items) if (!(await deleteItem(w, token, i))) items++;
    for (const url of [...this.open]) await this.close(w, url);
    return { items, sessions: this.open.size };
  }
}

// The longest start of `s` of at most `max` UTF-16 units, cut between characters
function cut(s: string, max: number): string {
  if (s.length <= max) return s;
  const end = /[\uD800-\uDBFF]/.test(s[max - 1] ?? "") ? max - 1 : max;
  return s.slice(0, Math.max(0, end));
}

// The stem and the extension (with its dot); a leading dot or a very long tail is no extension
function split(name: string): [string, string] {
  const i = name.lastIndexOf(".");
  return i > 0 && i + 1 < name.length && name.length - i <= MAX_EXT ? [name.slice(0, i), name.slice(i)] : [name, ""];
}

const tail = (s: string) => s.replace(/[. ]+$/, "");

// A name OneDrive accepts: no reserved character, no trailing dot or space, at most 255 UTF-16 units with the extension
// kept, "file" when nothing is left
export function cleanName(name: string): string {
  const [stem, ext] = split(tail(name.replace(/[\p{Cc}\\/:*?"<>|\u200B-\u200F\u202A-\u202E\u2066-\u2069\uFEFF]/gu, "_").replace(/^ +/, "")));
  let out = `${tail(cut(stem, MAX_UNITS - ext.length)) || "file"}${ext}`.replaceAll("_vti_", "_vti-").replace(/^~\$/, "__");
  if (/^(CON|PRN|AUX|NUL|COM\d|LPT\d) *(\.|$)/i.test(out) || /^(\.lock|desktop\.ini)$/i.test(out)) out = `_${out}`;
  const [s, e] = split(out);
  return cut(s, MAX_UNITS - e.length) + e;
}

// `name` with a number before its extension, within the limit: a.pdf, 1 gives "a 1.pdf"; 0 is the name itself
export function numbered(name: string, n: number): string {
  if (!n) return name;
  const [stem, ext] = split(name);
  const tag = ` ${n}`;
  return `${tail(cut(stem, MAX_UNITS - ext.length - tag.length)) || "file"}${tag}${ext}`;
}

const etagGuid = (etag: unknown) => (typeof etag === "string" ? (/^\s*(?:W\/)?"*\{([0-9a-f-]+)\}/i.exec(etag)?.[1] ?? "") : "");

const fail = (detail: Detail) => new FileFail("upload", detail);
const status = (s: number) => fail(`status ${s}`);
// A stop of the relay goes on as it is
const missed = (e: unknown) => (e instanceof Miss ? fail(e.why) : e);

// Why the ranges of a session did not end in an item
class Stop extends Error {
  constructor(readonly why: "taken" | "expired" | "lost" | "no-folder") {
    super(why);
  }
}

// A call tried again while it gets no answer, a 429 or a 5xx; the last answer is returned
async function retrying(w: Work, pace: Pace, a: Omit<Ask, "ms">): Promise<Answer> {
  for (let retry = 0; ; retry++) {
    const r = await ask(w, { ...a, ms: CALL_MS }).catch((e: unknown) => (e instanceof Miss && e.why === "network" ? e : Promise.reject(missed(e))));
    const failed = r instanceof Miss || passing(r.status);
    if (!failed || retry >= pace.backoff.length) {
      if (r instanceof Miss) throw missed(r);
      return r;
    }
    if (!(await pause(w, Math.max(pace.backoff[retry], r instanceof Miss ? 0 : retryAfter(r))))) throw fail("deadline");
  }
}

async function hasFolder(w: Work, token: string, pace: Pace): Promise<boolean> {
  const r = await retrying(w, pace, { method: "GET", url: `${FOLDER}?$select=id,folder`, token });
  if (r.status === 404) return false;
  if (r.status !== 200) throw status(r.status);
  if (!r.json.folder || typeof r.json.folder !== "object") throw fail("not-folder");
  return true;
}

// The folder exists afterwards: an existing one is left as it is, a missing one is created once, a file of that name is a
// refusal
export async function ensureFolder(w: Work, token: string, pace: Pace = PACE) {
  if (await hasFolder(w, token, pace)) return;
  const json = { name: CHAT_FILES, folder: {}, "@microsoft.graph.conflictBehavior": "fail" };
  const r = await retrying(w, pace, { method: "POST", url: `${GRAPH_API}/me/drive/root/children`, token, json });
  if (r.status === 200 || r.status === 201) return;
  if (r.status !== 409) throw status(r.status);
  if (!(await hasFolder(w, token, pace))) throw fail("folder");
}

async function openSession(w: Work, token: string, name: string, pace: Pace): Promise<string> {
  const json = { item: { "@microsoft.graph.conflictBehavior": "fail" } };
  const r = await retrying(w, pace, { method: "POST", url: `${FOLDER}/${enc(name)}:/createUploadSession`, token, json });
  if (r.status === 409) throw new Stop("taken");
  if (r.status === 404) throw new Stop("no-folder");
  if (r.status !== 200) throw status(r.status);
  if (!isHttps(r.json.uploadUrl)) throw fail("session");
  return r.json.uploadUrl;
}

// The offset a session asks for next: the start of its first expected range, -1 when it says none
function nextStart(r: Answer): number {
  const m = /^(\d+)-/.exec(String(r.json.nextExpectedRanges?.[0] ?? ""));
  return m ? Number(m[1]) : -1;
}

// The ranges, in order, resumed from the session's status after a failure. A failure counts until a range beyond all
// earlier ones is accepted, so the loop ends: by the retries, by the end of the send, or by the last range. Once a PUT of
// the last range got no clear answer the session may be complete, and a 404 of that session from then on is "lost"
// whatever happened in between: never a second upload.
async function putAll(w: Work, url: string, data: Source, pace: Pace, made: Made): Promise<{ r: Answer; last: boolean }> {
  const total = data.size;
  let at = 0;
  let best = 0;
  let fails = 0;
  let after = 0;
  let resync = false;
  let maybeDone = false;
  const failed = (r?: Answer) => {
    fails++;
    after = r ? retryAfter(r) : 0;
  };
  // null: no answer
  const answer = (a: Ask) => ask(w, a).catch((e: unknown) => (e instanceof Miss && e.why === "network" ? null : Promise.reject(missed(e))));
  for (;;) {
    if (fails > pace.backoff.length) throw fail("range");
    if (fails && !(await pause(w, Math.max(pace.backoff[fails - 1], after)))) throw fail("deadline");
    if (resync) {
      const r = await answer({ method: "GET", url, ms: CALL_MS });
      if (r?.status === 404) throw new Stop(maybeDone ? "lost" : "expired");
      if (r && r.status !== 200 && !passing(r.status)) throw status(r.status);
      const next = r?.status === 200 ? nextStart(r) : -1;
      if (next < 0 || next >= total || next % pace.chunk) {
        failed(r ?? undefined);
        continue;
      }
      at = next;
      resync = false;
    }
    const end = Math.min(at + pace.chunk, total);
    const last = end === total;
    const body = await data.read(at, end - at).catch(() => Promise.reject(fail("input")));
    const headers = { "Content-Range": `bytes ${at}-${end - 1}/${total}`, "Content-Type": "application/octet-stream" };
    const r = await answer({ method: "PUT", url, headers, body, ms: RANGE_MS });
    if (r?.status === 200 || r?.status === 201) {
      made.accepted(end);
      return { r, last };
    }
    if (r?.status === 202) {
      if (nextStart(r) === end && !last) {
        at = end;
        if (at > best) {
          best = at;
          fails = 0;
          made.accepted(at);
        }
      } else {
        failed();
        resync = true;
      }
      continue;
    }
    if (r?.status === 404) throw new Stop(maybeDone ? "lost" : "expired");
    if (r?.status === 409) throw new Stop(maybeDone ? "lost" : "taken");
    if (r && r.status !== 416 && !passing(r.status)) throw status(r.status);
    failed(r ?? undefined);
    resync = true;
    maybeDone ||= last;
  }
}

// Records the item of a finished upload before checking it: every field, and the size of the data
function finish(r: Answer, last: boolean, size: number, url: string, made: Made) {
  const text = (v: unknown) => (typeof v === "string" ? v : "");
  const { json: v } = r;
  made.open.delete(url);
  if (!text(v.id)) throw fail("item");
  const item: Uploaded = {
    driveId: text(v.parentReference?.driveId),
    itemId: v.id,
    name: text(v.name),
    webUrl: text(v.webUrl),
    webDavUrl: text(v.webDavUrl),
    etagGuid: etagGuid(v.eTag),
    size: Number(v.size) || 0,
  };
  made.items.push(item);
  if (!last || item.size !== size || !item.driveId || !item.name || !item.webUrl || !item.etagGuid) throw fail("item");
}

// Uploads `data` under the first free numbered form of `name`; an existing item is never replaced. A failed session is
// cancelled; one that cannot be cancelled stays open in `made`.
export async function upload(w: Work, token: string, name: string, data: Source, made: Made, pace: Pace = PACE) {
  if (!data.size) throw new FileFail("empty", "empty");
  const base = cleanName(name);
  let restarted = false;
  let folder = false;
  let n = 0;
  for (let probed = 0; ; ) {
    for (; ; n++, probed++) {
      if (probed >= PROBES) throw fail("names");
      const r = await retrying(w, pace, { method: "GET", url: `${FOLDER}/${enc(numbered(base, n))}?$select=id`, token });
      if (r.status === 404) break;
      if (r.status !== 200) throw status(r.status);
    }
    probed++;
    let url = "";
    try {
      url = await openSession(w, token, numbered(base, n), pace);
      made.open.add(url);
      const { r, last } = await putAll(w, url, data, pace, made);
      return finish(r, last, data.size, url, made);
    } catch (e) {
      if (!(e instanceof Stop)) {
        if (made.open.has(url)) await made.close(w, url);
        throw e;
      }
      if (e.why === "taken") {
        if (url) await made.close(w, url);
        n++;
      } else if (e.why === "no-folder") {
        if (folder) throw fail("folder");
        folder = true;
        await ensureFolder(w, token, pace);
      } else {
        made.open.delete(url);
        if (e.why === "lost") throw fail("last-range");
        if (restarted) throw fail("session");
        restarted = true;
      }
    }
  }
}

// An item that is already gone counts as deleted. An empty drive id is the own drive.
async function deleteItem(w: Work, token: string, i: Uploaded): Promise<boolean> {
  const url = i.driveId ? `${GRAPH_API}/drives/${enc(i.driveId)}/items/${enc(i.itemId)}` : `${GRAPH_API}/me/drive/items/${enc(i.itemId)}`;
  const r = await ask(w, { method: "DELETE", url, token, ms: DELETE_MS }).catch(() => null);
  return r?.status === 204 || r?.status === 404;
}
