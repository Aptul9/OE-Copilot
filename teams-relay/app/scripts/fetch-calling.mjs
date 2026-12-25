// Fetch only the two reviewed calling artifacts, verifying their exact identities: before image packaging, and by a relay
// into its own data folder (src/local/calling-files.ts). They are Microsoft's: no package of ours carries them.
// HOST_BUNDLES: the folder they go to, the one the calling worker reads them from.
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
const base = 'https://teams.public.onecdn.static.microsoft/teams-modular-packages/hashed-assets/';
/** @type {[remote: string, local: string, hash: string][]} */
export const FILES = [
 ['cmd-trouter-14c2944133b694b2.js', 'cmd-trouter.js', 'ae686dad9c49f198dc2fe41bdd68a78ca29e38b1c070f3d708fd1ea08aeabae8'],
 ['calling-pluginless-24b5e59cf0d574dc.js', 'calling-pluginless.js', '7df71e7009a880cc0fe6cd83b0ae201de00698ec670030369c9e3a893aad74d9'],
];
// A file is under its name only once it is whole and the right one
/** @param {string} folder @param {AbortSignal} [signal] */
export async function fetchCalling(folder, signal, files = FILES) {
 fs.mkdirSync(folder, { recursive: true });
 for (const [remote, local, hash] of files) {
  const timeout = AbortSignal.timeout(60000);
  const r = await fetch(base + remote, { signal: signal ? AbortSignal.any([signal, timeout]) : timeout });
  if (!r.ok) throw new Error(`calling artifact ${r.status}`);
  const bytes = Buffer.from(await r.arrayBuffer());
  if (createHash('sha256').update(bytes).digest('hex') !== hash) throw new Error('calling artifact digest mismatch');
  const file = path.join(folder, local);
  fs.writeFileSync(`${file}.new`, bytes);
  fs.renameSync(`${file}.new`, file);
 }
}
if (path.basename(process.argv[1] ?? '') === 'fetch-calling.mjs') void fetchCalling(process.env.HOST_BUNDLES ?? '/agent/calling');
