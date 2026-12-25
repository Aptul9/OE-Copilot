import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import { errorText, log } from "@/agent/log";
import { fetchCalling, FILES } from "../../scripts/fetch-calling.mjs";

// The two files of Teams the worker of the calls runs, in the data folder of the relay. They are Microsoft's and come from
// Microsoft, checked by their SHA-256, with the certificates this Node trusts, as every other request of the relay.

const RETRY_FIRST_MS = 60_000;
const RETRY_MAX_MS = 30 * 60_000;

// A folder for each pair of files pinned: a relay updated to newer ones fetches those, and drops the old folder
export const callingFolder = (stateDir: string) => path.join(stateDir, "calling", createHash("sha256").update(FILES.map(([, , hash]) => hash).join()).digest("hex").slice(0, 12));

export const callingFilesThere = (folder: string, files = FILES) => files.every(([, local]) => fs.existsSync(path.join(folder, local)));

// Until they are there, or the relay stops
export async function getCallingFiles(folder: string, signal: AbortSignal, files = FILES) {
  const all = path.dirname(folder);
  for (const old of fs.existsSync(all) ? fs.readdirSync(all) : []) {
    if (old !== path.basename(folder)) await fs.promises.rm(path.join(all, old), { recursive: true, force: true }).catch(() => undefined);
  }
  for (let tries = 0; !signal.aborted && !callingFilesThere(folder, files); tries++) {
    const next = Math.min(RETRY_MAX_MS, RETRY_FIRST_MS * 2 ** tries);
    try {
      await fetchCalling(folder, signal, files);
      log.info("calling", "the files of Teams are here");
    } catch (e) {
      if (signal.aborted) return;
      log.warn("calling", `no calls until the files of Teams are here, tried again in ${next / 60_000} min: ${errorText(e)}`);
      await wait(next, undefined, { signal }).catch(() => undefined);
    }
  }
}
