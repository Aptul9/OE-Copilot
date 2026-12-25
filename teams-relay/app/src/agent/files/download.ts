import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import { isSharePointUrl, needRoom } from "../logic/files";
import type { Pace } from "./drive";
import { GRAPH_API, passing, retryAfter } from "./graph";
import { SaysNo } from "./relay";
import { shareId } from "./share";

// A file of a chat, downloaded without a browser as the light agent does it (webapp-rs, src/agent/files/download.rs):
// Graph is asked for the item behind the sharing link, then the address that item gives is read without a token, a range
// at a time, straight to disk. A failure is a sentence the app shows.

const CHUNK = 8 * 1024 * 1024;
export const DOWNLOAD_PACE: Pace = { chunk: CHUNK, backoff: [1000, 2000, 4000] };
const CALL_MS = 120_000;

const LINK = "This link cannot be downloaded here: open it in Teams.";
const DENIED = "Microsoft refused this account access to the file.";
const GONE = "The file is no longer there.";
const FAILED = "Microsoft did not give the file.";

const refused = (status: number) => new SaysNo([401, 403].includes(status) ? DENIED : status === 404 ? GONE : FAILED);

type Download = {
  // an access token for Graph, of the account the file is for
  token: () => Promise<string>;
  signal: AbortSignal;
  onShare: (share: number) => void;
  pace?: Pace;
};

type Got = { status: number; range: string; version: string; body: Buffer };

// One GET, tried again after no answer, a 429 or a 5xx. An answer of more than `max` bytes is not read to its end, and its
// status is told as 0.
async function get(url: string, headers: Record<string, string>, max: number, { signal, pace = DOWNLOAD_PACE }: Download): Promise<Got> {
  for (let retry = 0; ; retry++) {
    let after = 0;
    try {
      const r = await fetch(url, { headers, redirect: "manual", signal: AbortSignal.any([signal, AbortSignal.timeout(CALL_MS)]) });
      if (!passing(r.status)) {
        const parts: Uint8Array[] = [];
        let size = 0;
        for await (const part of r.body ?? []) {
          size += part.length;
          if (size > max) break;
          parts.push(part);
        }
        return { status: size > max ? 0 : r.status, range: r.headers.get("content-range") ?? "", version: r.headers.get("etag") ?? "", body: Buffer.concat(parts) };
      }
      await r.body?.cancel();
      after = retryAfter(r);
    } catch {
      signal.throwIfAborted();
    }
    if (retry >= pace.backoff.length) throw new SaysNo(FAILED);
    await wait(Math.max(pace.backoff[retry], after), undefined, { signal });
  }
}

// The size of the file behind a link and the address that gives its bytes
async function itemOf(url: string, o: Download): Promise<{ size: number; from: string }> {
  const r = await get(`${GRAPH_API}/shares/${shareId(url)}/driveItem`, { Accept: "application/json", Authorization: `Bearer ${await o.token()}` }, CHUNK, o);
  if (r.status !== 200) throw refused(r.status);
  let v: Record<string, unknown> = {};
  try {
    v = JSON.parse(r.body.toString()) as typeof v;
  } catch {
    // no JSON: every field is missing
  }
  if (!v?.file) throw new SaysNo(v?.folder ? LINK : FAILED);
  const from = v["@microsoft.graph.downloadUrl"];
  if (!Number.isSafeInteger(v.size) || Number(v.size) < 0 || typeof from !== "string" || !isSharePointUrl(from)) throw new SaysNo(FAILED);
  return { size: Number(v.size), from };
}

// The file behind `url` into `target`, whole there once it returns; what a failure leaves of it is the caller's
export async function fetchShared(url: string, target: string, o: Download) {
  if (!isSharePointUrl(url)) throw new SaysNo(LINK);
  const item = await itemOf(url, o);
  const { size } = item;
  let { from } = item;
  if (!size) throw new SaysNo("The file is empty.");
  await needRoom(path.dirname(target), size);
  const { chunk } = o.pace ?? DOWNLOAD_PACE;
  const out = await fs.promises.open(target, "w");
  try {
    let renewed = false;
    let version = "";
    for (let at = 0; at < size; ) {
      const end = Math.min(at + chunk, size) - 1;
      const r = await get(from, { Range: `bytes=${at}-${end}`, "Accept-Encoding": "identity" }, chunk, o);
      // the address holds its own permission, which runs out: the item gives a new one
      if ([401, 403, 404].includes(r.status) && !renewed) {
        const now = await itemOf(url, o);
        if (now.size !== size) throw new SaysNo(FAILED);
        from = now.from;
        renewed = true;
        continue;
      }
      const whole = r.status === 200 && !at && end + 1 === size;
      if (!whole && (r.status !== 206 || r.range !== `bytes ${at}-${end}/${size}`)) throw refused(r.status);
      // somebody may save the file while it is read
      if (r.body.length !== end + 1 - at || (at && r.version !== version)) throw new SaysNo(FAILED);
      version = r.version;
      await out.appendFile(r.body);
      at = end + 1;
      renewed = false;
      o.onShare(at / size);
    }
  } finally {
    await out.close();
  }
}
