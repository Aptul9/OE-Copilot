// Copies what dist/relay.cjs needs at run time from teams-relay/app into a folder of its own, in the same places:
//   node tools/stage-relay.mjs <teams-relay/app> <output> [win32-x64]
// The packages are the ones the bundle leaves outside and the ones of the worker of the calls (BUNDLES.relay.external and
// .worker in scripts/bundles.mjs), with what they need, from package-lock.json, for that system only: npm ci installed them
// for it. "relay.cjs --check", run by tools/build-relay.ps1, says when one is missing. calling/ has our scripts by name: the
// two files of Teams are Microsoft's, the relay fetches them itself (scripts/fetch-calling.mjs) and no package has them.
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [app, out] = process.argv.slice(2).map((p) => path.resolve(p));
const target = process.argv[4] ?? "win32-x64";
const { BUNDLES, copyCalling } = await import(pathToFileURL(path.join(app, "scripts", "bundles.mjs")).href);

const FILES = [
  "dist/relay.cjs",
  "relay.env.example",
  "scripts/relay-setup.mjs",
  "scripts/gen-vapid.mjs",
  "public/sw.js",
  "public/manifest.webmanifest",
  "public/static/badge.png",
  "public/static/favicon.svg",
  "public/static/icon-180.png",
  "public/static/icon-192.png",
  "public/static/icon-512.png",
];
const FOLDERS = ["src/local/web"];

// needed to compile, or by the command line of the package, never by the relay: node-addon-api builds better-sqlite3, whose
// binary comes ready; @playwright/mcp loads its own playwright-core only
const UNUSED = new Set(["better-sqlite3 node-addon-api", "@playwright/mcp playwright"]);

const kept = (file) => {
  if (/^better-sqlite3\//.test(file)) return /^better-sqlite3\/(lib\/|package\.json$|LICENSE$|prebuilds\/)/.test(file) && (!file.includes("/prebuilds/") || file.endsWith(`/${target}.node`));
  // scripts that install browsers, and guides for the command line
  if (/^playwright-core\/(bin|lib\/tools\/skills)\//.test(file)) return false;
  return !/\.(map|d\.ts|d\.mts)$/.test(file) && !/(^|\/)(README|CHANGELOG)[^/]*\.md$/i.test(file) && !/(^|\/)node_modules\//.test(file.replace(/^(@[^/]+\/)?[^/]+\//, ""));
};

const copy = (from, to) => {
  fs.mkdirSync(path.dirname(to), { recursive: true });
  fs.copyFileSync(from, to);
};

for (const file of FILES) copy(path.join(app, file), path.join(out, file));
copyCalling(path.join(out, "calling"));
for (const folder of FOLDERS) fs.cpSync(path.join(app, folder), path.join(out, folder), { recursive: true });

const { packages } = JSON.parse(fs.readFileSync(path.join(app, "package-lock.json"), "utf8"));
// the folder a require from the package at `from` finds, as Node looks for it
const find = (name, from) => {
  for (let at = from; ; at = at.slice(0, Math.max(0, at.lastIndexOf("/node_modules/")))) {
    const key = `${at ? `${at}/` : ""}node_modules/${name}`;
    if (packages[key]) return key;
    if (!at) return null;
  }
};
// a package with a binary of a system says which
const [os, cpu] = target.split("-");
const fits = (p) => (!p.os || p.os.includes(os)) && (!p.cpu || p.cpu.includes(cpu));
const staged = new Map();
const add = (name, from) => {
  const key = find(name, from);
  if (!key) throw new Error(`${name} is not in package-lock.json`);
  if (staged.has(key)) return;
  staged.set(key, packages[key].version);
  const folder = path.join(app, key);
  if (!fs.existsSync(folder)) throw new Error(`${name} is not installed: npm ci --os=${os} --cpu=${cpu}`);
  for (const entry of fs.readdirSync(folder, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile()) continue;
    const file = path.join(entry.parentPath, entry.name);
    const inside = path.relative(folder, file).replaceAll("\\", "/");
    if (kept(`${name}/${inside}`)) copy(file, path.join(out, key, inside));
  }
  for (const dep of Object.keys(packages[key].dependencies ?? {})) if (!UNUSED.has(`${name} ${dep}`)) add(dep, key);
  for (const dep of Object.keys(packages[key].optionalDependencies ?? {})) {
    const found = find(dep, key);
    if (found && fits(packages[found])) add(dep, key);
  }
};
for (const name of [...BUNDLES.relay.external, ...BUNDLES.relay.worker]) add(name, "");
console.log(JSON.stringify({ packages: Object.fromEntries(staged) }));
