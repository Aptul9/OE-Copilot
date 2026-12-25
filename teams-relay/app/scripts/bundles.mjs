// The Node bundles of the app (dist/*.cjs), one esbuild build each with the same options: `node scripts/bundles.mjs`
// builds them all, `node scripts/bundles.mjs relay agent` those named. The process tests build the same bundles.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { build } from "esbuild";

const APP = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

// entry, output, the packages that stay outside (native, or loaded only when used), source map; worker: the packages the
// worker of the calls loads by itself
export const BUNDLES = {
  agent: { entry: "src/agent/main.ts", out: "dist/agent.cjs", external: ["playwright-core", "better-sqlite3"], sourcemap: true },
  light: { entry: "src/agent/light/main.ts", out: "dist/light.cjs", external: ["playwright-core", "better-sqlite3"], sourcemap: true },
  supervisor: { entry: "src/supervisor/main.ts", out: "dist/supervisor.cjs", external: ["playwright-core"] },
  relay: { entry: "src/local/main.ts", out: "dist/relay.cjs", external: ["playwright-core", "better-sqlite3", "@playwright/mcp"], worker: ["@roamhq/wrtc", "opusscript", "ws"], build: "RELAY_BUILD" },
  hub: { entry: "src/server/call-audio-preload.ts", out: "dist/call-audio.cjs", external: ["bufferutil", "utf-8-validate"] },
  cmdapi: { entry: "src/fleet/cmdapi/main.ts", out: "dist/cmdapi.cjs" },
  fleet: { entry: "src/fleet/cli/main.ts", out: "dist/fleet.cjs" },
  "fleet-agent": { entry: "src/fleet/agent/main.ts", out: "dist/fleet-agent.cjs", external: ["ssh2", "better-sqlite3"] },
};

// The commit built, for the bundle that shows it (status.json of the local relay); "" outside a repository
function commit() {
  try {
    return execFileSync("git", ["rev-parse", "--short=12", "HEAD"], { cwd: APP, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
  } catch {
    return "";
  }
}

// The esbuild options of bundle `name`, written to `outfile` (its own place by default)
/** @param {string} name @param {string} [outfile] @returns {import("esbuild").BuildOptions} */
export function bundleOptions(name, outfile) {
  const b = BUNDLES[name];
  if (!b) throw new Error(`unknown bundle ${name}: ${Object.keys(BUNDLES).join(", ")}`);
  return {
    absWorkingDir: APP,
    entryPoints: [b.entry],
    outfile: outfile ?? path.join(APP, b.out),
    bundle: true,
    platform: "node",
    target: "node24",
    format: "cjs",
    external: b.external ?? [],
    define: b.build ? { [`process.env.${b.build}`]: JSON.stringify(commit()) } : {},
    sourcemap: b.sourcemap ?? false,
    logLevel: "warning",
  };
}

// The worker of the calls of a relay (calling-live-host.mjs) as its scripts say it: every scripts/calling-*.mjs and what
// they import from there
export function callingScripts() {
  const scripts = path.join(APP, "scripts");
  const names = new Set(fs.readdirSync(scripts).filter((f) => /^calling-.*\.mjs$/.test(f)));
  for (const f of names) for (const [, name] of fs.readFileSync(path.join(scripts, f), "utf8").matchAll(/(?:from|import)\s*\(?\s*["']\.\/([\w.-]+\.mjs)["']/g)) names.add(name);
  return [...names].sort();
}

// Into `folder`, calling/ beside dist/ by default, in the place of the scripts of an earlier build
/** @param {string} [folder] */
export function copyCalling(folder = path.join(APP, "calling")) {
  fs.mkdirSync(folder, { recursive: true });
  for (const f of fs.readdirSync(folder)) if (f.endsWith(".mjs")) fs.rmSync(path.join(folder, f));
  for (const f of callingScripts()) fs.copyFileSync(path.join(APP, "scripts", f), path.join(folder, f));
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const names = process.argv.slice(2);
  for (const name of names.length ? names : Object.keys(BUNDLES)) {
    await build(bundleOptions(name));
    if (name === "relay") copyCalling();
  }
}
