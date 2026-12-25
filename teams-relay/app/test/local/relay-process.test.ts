// The bundle of the relay as pm2 runs it (IPC channel, shutdown message).
import { createServer } from "node:net";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { build } from "esbuild";
import { bundleOptions } from "../../scripts/bundles.mjs";
import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { tempDir } from "../helpers";

const APP = path.resolve(__dirname, "../..");
let bundle = "";
let child: ChildProcess | null = null;

beforeAll(async () => {
  bundle = path.join(tempDir("teamsrelay-relay-process-"), "relay.cjs");
  await build(bundleOptions("relay", bundle));
});

afterEach(() => {
  child?.kill();
  child = null;
});

// the relay waiting for a sign-in that this process holds; its output, and its exit
function waitingRelay() {
  const state = tempDir();
  fs.writeFileSync(path.join(state, "relay.lock"), JSON.stringify({ pid: process.pid, mode: "login", since: new Date().toISOString() }));
  const lines: string[] = [];
  const p = spawn(process.execPath, [bundle], {
    cwd: state,
    env: { ...process.env, NODE_PATH: path.join(APP, "node_modules"), STATE_DIR: state },
    stdio: ["ignore", "pipe", "pipe", "ipc"],
  });
  for (const s of [p.stdout, p.stderr]) s?.on("data", (d) => lines.push(...String(d).split(/\r?\n/).filter(Boolean)));
  const exited = new Promise<number | null>((resolve) => p.once("exit", (code) => resolve(code)));
  child = p;
  return { p, lines, exited, state };
}

async function until(check: () => boolean, ms: number, what: string) {
  const end = Date.now() + ms;
  while (!check()) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 100));
  }
}

describe("relay process under pm2", () => {
  it("uses a saved sign-in to read Teams via Node with no browser or Rust executable", async () => {
    const state = tempDir();
    const server = createServer();
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const address = server.address();
    if (!address || typeof address === "string") throw new Error("missing port");
    await new Promise<void>((resolve) => server.close(() => resolve()));
    fs.writeFileSync(path.join(state, "token"), "t".repeat(32));
    fs.writeFileSync(path.join(state, "light-token.json"), JSON.stringify({ clientId: "fixture", refreshToken: "fixture", tenantId: "example", expiresOn: Date.now() / 1000 + 86400 }));
    const preload = path.join(state, "teams.cjs");
    fs.writeFileSync(preload, `
      const access_token = 'x.' + Buffer.from(JSON.stringify({oid:'fixture',upn:'test@example.com'})).toString('base64url') + '.x';
      global.fetch = async url => Response.json(String(url).endsWith('/token') ? {access_token,expires_in:3600} : {chats:[],value:[]});
    `);
    const p = child = spawn(process.execPath, ["--require", preload, bundle], {
      cwd: state, stdio: ["ignore", "pipe", "pipe", "ipc"],
      env: { ...process.env, NODE_PATH: path.join(APP, "node_modules"), RELAY_APP_DIR: APP, STATE_DIR: state, RELAY_PORT: String(address.port), RELAY_ENGINE: "node", BROWSER_CHANNEL: "chromium", PLAYWRIGHT_BROWSERS_PATH: state },
    });
    const status = path.join(state, "status.json");
    await until(() => p.exitCode !== null || (fs.existsSync(status) && JSON.parse(fs.readFileSync(status, "utf8")).state === "connected"), 15000, "Node API scan");
    expect(p.exitCode).toBeNull();
    expect(JSON.parse(fs.readFileSync(status, "utf8"))).toMatchObject({ engine: "node", account: "test@example.com", state: "connected" });
    expect(fs.existsSync(path.join(state, "profile"))).toBe(false);
    p.send("shutdown");
    await until(() => p.exitCode !== null, 5000, "shutdown");
    expect(p.exitCode).toBe(0);
  }, 30000);

  it("stops at once on the shutdown message of pm2 while it waits for the sign-in", async () => {
    const r = waitingRelay();
    await until(() => r.lines.some((l) => l.includes("waiting for the sign-in to finish")), 15_000, "the waiting line");
    const t0 = Date.now();
    r.p.send("shutdown");
    const code = await Promise.race([r.exited, new Promise<"still running">((resolve) => setTimeout(() => resolve("still running"), 5000))]);
    expect(code).toBe(0);
    expect(Date.now() - t0).toBeLessThan(5000);
    expect(r.lines).toContain("relay: stopping");
    // the sign-in keeps its lock
    expect(JSON.parse(fs.readFileSync(path.join(r.state, "relay.lock"), "utf8")).pid).toBe(process.pid);
  }, 30_000);
});
