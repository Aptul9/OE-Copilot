// The package is a public download: node tools/check-package.mjs <folder> fails when it holds anything private.
//   every file          no .env, key, token, database, log, source map or debug file by name; nothing that names this
//                       machine, its user or the authors of the repository; no private key, no token of a known service
//   files built here    also no path of any machine and no mail address but the public ones below. Network addresses are
//                       only listed, to be read: section and version numbers look the same
// The files of others (Node.js, npm packages) are the published ones: tools/build-relay.ps1 checks the SHA-256 of Node.js,
// npm ci the integrity of package-lock.json.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const root = path.resolve(process.argv[2]);
const BAD_NAME = /(^|\/)(\.env[^/]*|\.npmrc|\.git[^/]*|relay\.env|fleet\.[^/]*|token|[^/]*\.(map|pdb|pem|key|p12|pfx|db|db-wal|sqlite|log|lock))$/i;
const OTHERS = /^relay\/(node_modules\/|node\.exe$|node\.LICENSE\.txt$)/;
// examples, the suffix of a Teams chat id, the fields of Microsoft Graph (createUploadSession@microsoft.graph...), and the authors named in ring and ws
const PUBLIC_MAIL = /@(example\.(com|org)|my-site\.com|unq\.gbl|microsoft\.graph)|^(appro@openssl\.org|einaros@gmail\.com)$/;
// 0.x is the version number of a build
const IPS = /^(0\.|127\.|255\.|10\.0\.0\.0$|172\.16\.0\.0$|192\.168\.0\.0$|22[4-9]\.|23\d\.|\d+\.0\.0\.0$)/;

// Machine code of a program spells an address by chance now and then (t4@8kgu.Hc): short, alone among bytes that are no
// text, in mixed case. A real one is longer than that, or stands in a text.
const byChance = (text, hit, at) => {
  const run = /[\x20-\x7e]*$/.exec(text.slice(Math.max(0, at - 16), at))[0].length + /^[\x20-\x7e]*/.exec(text.slice(at, at + hit.length + 16))[0].length;
  const end = hit.slice(hit.lastIndexOf(".") + 1);
  return run < 16 && (hit.length < 9 || (end !== end.toLowerCase() && end !== end.toUpperCase()));
};

const EVERYWHERE = {
  "private key": /-----BEGIN [A-Z ]*PRIVATE KEY-----(?:\\r|\\n|\s)*[A-Za-z0-9+/]{40}/g,
  "service token": /\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_\w{40,}|AKIA[A-Z0-9]{16}|xox[abpr]-[\w-]{20,}|AIza[\w-]{35}|sk-[A-Za-z0-9_-]{32,}|eyJ[\w-]{10,}\.eyJ[\w-]{10,}\.[\w-]{20,})/g,
};
const OURS = {
  "inline source map": /sourceMappingURL=data:/g,
  "local path": /(?:\b[A-Za-z]:[\\/]{1,2}(?:Users|a|src|actions-runner|Program Files)\b[^\s"'`]{0,80}|\/(?:home|Users)\/[\w.-]+\/[^\s"'`]{0,60})/g,
  "mail address": /\b[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,10}\b/g,
  "network address": /\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)\b/g,
  "assigned secret": /\b(?:TOKEN|SECRET|PASSWORD|API_KEY)\s*=\s*["']?[A-Za-z0-9+/_-]{16,}/g,
};

// who and where: a build must not carry its own machine. Short or common words (runner, a CI host) say nothing.
const git = (...args) => execFileSync("git", ["-C", import.meta.dirname, ...args], { encoding: "utf8", maxBuffer: 1 << 26 }).split("\n");
const user = os.userInfo().username.toLowerCase();
const own = new Set([user, os.hostname(), path.basename(path.resolve(import.meta.dirname, "../../..")), ...git("log", "--format=%ae%n%ce", "-n", "5000")].map((s) => s.trim().toLowerCase()));
for (const common of ["", "runner", "runneradmin", "oe-copilot", "noreply@github.com"]) own.delete(common);

const found = [];
let count = 0;
let bytes = 0;
for (const entry of fs.readdirSync(root, { recursive: true, withFileTypes: true })) {
  if (!entry.isFile()) continue;
  const file = path.join(entry.parentPath, entry.name);
  const name = path.relative(root, file).replaceAll("\\", "/");
  const others = OTHERS.test(name);
  const data = fs.readFileSync(file);
  count++;
  bytes += data.length;
  if (BAD_NAME.test(name) && !(others && /\.(key|lock)$/.test(name))) found.push({ file: name, what: "file name", text: "" });
  // once as it is, once without the zeros of UTF-16
  const plain = data.toString("latin1");
  for (const text of plain.includes("\0") ? [plain, plain.replaceAll("\0", "")] : [plain]) {
    const low = text.toLowerCase();
    // in the files of others a user name alone can be a city: only as part of a path
    for (const word of own) if (others && word === user ? low.includes(`users\\${word}`) || low.includes(`users/${word}`) : low.includes(word)) found.push({ file: name, what: "own name", text: word });
    for (const [what, pattern] of Object.entries(others ? EVERYWHERE : { ...EVERYWHERE, ...OURS })) {
      for (const match of text.matchAll(pattern)) {
        const [hit] = match;
        if ((what === "mail address" && PUBLIC_MAIL.test(hit)) || (what === "network address" && IPS.test(hit))) continue;
        if (what === "mail address" && /\.(exe|dll|node)$/.test(name) && byChance(text, hit, match.index)) continue;
        found.push({ file: name, what, text: /key|token|secret/.test(what) ? `${hit.slice(0, 12)}...` : hit });
      }
    }
  }
}
const seen = new Set();
const unique = found.filter((f) => !seen.has(JSON.stringify(f)) && seen.add(JSON.stringify(f)));
const bad = unique.filter((f) => f.what !== "network address");
for (const f of bad.slice(0, 60)) console.error(`${f.file}: ${f.what} ${f.text}`);
const addresses = [...new Set(unique.filter((f) => f.what === "network address").map((f) => f.text))];
console.log(JSON.stringify({ files: count, bytes, found: bad.length, addresses }));
process.exit(bad.length ? 1 : 0);
