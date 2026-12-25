// The Rust engine as the relay runs it (src/local/engine.ts), played by a small Node program that speaks its protocol
// (JSON lines on stdin and stdout, log lines between them). The real one is covered by the tests of webapp-rs.
import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Notify } from "@/agent/push/notifier";
import { loadConfig } from "@/local/config";
import { Engine, engineEnv, engineSlot, shownLine } from "@/local/engine";
import { tempDir } from "../helpers";

const TOKEN = "t".repeat(43);

// writes what it was given to `seen`, says the lines of LINES, ends on "die" or when its stdin closes
const PROGRAM = `
const fs = require("fs");
fs.appendFileSync(process.argv[2], JSON.stringify({ env: { ...process.env } }) + "\\n");
for (const l of JSON.parse(process.env.LINES || "[]")) console.log(l);
if (process.env.DIE) process.exit(3);
const lines = require("readline").createInterface({ input: process.stdin });
lines.on("line", (l) => fs.appendFileSync(process.argv[2], l + "\\n"));
lines.on("close", () => { fs.appendFileSync(process.argv[2], JSON.stringify("closed") + "\\n"); process.exit(0); });
`;

const stops: AbortController[] = [];
afterEach(() => {
  for (const s of stops.splice(0)) s.abort();
  vi.restoreAllMocks();
});

function engine(env: Record<string, string> = {}) {
  const dir = tempDir();
  const program = path.join(dir, "engine.cjs");
  const seen = path.join(dir, "seen");
  fs.writeFileSync(program, PROGRAM);
  const pushed: unknown[][] = [];
  const told = (name: string) => async (...a: unknown[]) => void pushed.push([name, ...a]);
  const notifier = { message: told("message"), alert: told("alert"), notice: told("notice"), call: told("call"), missedCall: told("missedCall"), deviceCount: () => 0 } as unknown as Notify;
  const e = new Engine({ command: process.execPath, args: [program, seen], env: { ...process.env, ...env }, slot: { ACCOUNT: "1" }, notifier, minDelayMs: 20 });
  const stop = new AbortController();
  stops.push(stop);
  const run = e.run(stop.signal);
  const read = () => (fs.existsSync(seen) ? fs.readFileSync(seen, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l) as unknown) : []);
  return { e, stop, run, read, pushed };
}

const until = (check: () => unknown) => vi.waitFor(() => expect(check()).toBeTruthy(), { timeout: 15_000, interval: 50 });

describe("the Rust engine", () => {
  it("gets its slot on stdin, and ends when its stdin closes", async () => {
    const { e, stop, run, read } = engine();
    await until(() => read().length === 2);
   expect(read()[1]).toEqual({ op: "start", slot: 1, env: { ACCOUNT: "1" } });
    stop.abort();
    await run;
    expect(read().at(-1)).toBe("closed");
    expect(e.failures).toBe(0);
  });

  it("starts again after it ended, says it is down after three short runs", async () => {
    const { e, stop, run, read } = engine({ DIE: "1" });
    expect(e.down).toBe(false);
    await until(() => e.down);
    expect(read().length).toBeGreaterThanOrEqual(3);
    expect(e.problem).toBe("code 3");
    stop.abort();
    await run;
  });

  it("is down when its program is missing", async () => {
    const stop = new AbortController();
    const e = new Engine({ command: path.join(tempDir(), "missing.exe"), env: {}, slot: {}, notifier: {} as Notify, minDelayMs: 5 });
    const run = e.run(stop.signal);
    await until(() => e.down);
    expect(e.problem).toContain("ENOENT");
    stop.abort();
    await run;
  });

  it("sends its notifications the way of the relay, and logs neither names nor texts", async () => {
    const out = vi.spyOn(console, "log").mockImplementation(() => undefined);
    const lines = [
      "[1] light: start slot=1 poll=15",
      '[1] NEWMSG: Anna Rossi preview="see you at six"',
      '[1] CMD: send id=4 arg="Anna Rossi"',
      JSON.stringify({ slot: 1, event: "push", push: { op: "message", title: "Anna Rossi", body: "see you at six", chat: "Anna Rossi" } }),
      JSON.stringify({ slot: 1, event: "push", push: { op: "call", caller: "Anna Rossi", state: "ringing", since: 5, seconds: 0 } }),
      JSON.stringify({ slot: 1, event: "started" }),
    ];
    const { pushed } = engine({ LINES: JSON.stringify(lines) });
    await until(() => pushed.length === 2);
    expect(pushed).toEqual([
      ["message", "Anna Rossi", "see you at six", "Anna Rossi"],
      ["call", "Anna Rossi", "ringing", 5, 0],
    ]);
    expect(out.mock.calls.map((c) => c[0])).toEqual(["light: start slot=1 poll=15", "NEWMSG:", "CMD: send id=4"]);
    expect(shownLine('chats: names of a 1:1 chat: HTTP 500 chat="A \\"B\\" C" id=3')).toBe("chats: names of a 1:1 chat: HTTP 500 id=3");
  });
});

describe("what the engine is given", () => {
  const env = { RELAY_ENGINE: "rust", STATE_DIR: "/relay/state", HOST_LABEL: "test-pc" };

  it("the files of the relay, no calls without a server", () => {
    const c = loadConfig(env, "/relay", undefined, "win32");
    const slot = engineSlot(c);
    expect(slot).toMatchObject({ ACCOUNT: "1", LOCAL_RELAY: "1", DB_PATH: c.dbPath, LIGHT_POLL: "15", ALERT_SIGN_IN: "Run npm run relay:login on test-pc" });
    expect(Object.keys(slot).filter((k) => /CALL|VAPID/.test(k))).toEqual([]);
  });

  it("joined to a server, the calls, their sound on the route of the relay with its token, unless switched off", () => {
    const joined = { ...env, SERVER_URL: "https://teams.example.com/", SERVER_TOKEN: TOKEN };
    const c = loadConfig(joined, "/relay", undefined, "win32");
    expect(engineSlot(c)).toMatchObject({
      NATIVE_CALLS: "1",
      CALLING_HOST: path.resolve("/relay", "dist", "teamsrelay-calling.exe"),
      CALL_AUDIO_URL: "wss://teams.example.com/api/call/audio/socket",
      CALL_AUDIO_TOKEN: TOKEN,
    });
    expect(engineSlot(loadConfig({ ...joined, RELAY_CALLS: "0" }, "/relay", undefined, "win32"))).not.toHaveProperty("NATIVE_CALLS");
    // the worker of the calls goes out the way of the relay
    expect(engineSlot(c, { HTTPS_PROXY: "http://proxy", PATH: "p" })).toMatchObject({ HTTPS_PROXY: "http://proxy" });
    expect(engineSlot(c, { PATH: "p" })).not.toHaveProperty("PATH");
  });

  it("the environment of the relay without its secrets", () => {
    expect(engineEnv({ PATH: "p", HTTPS_PROXY: "http://proxy", SERVER_TOKEN: TOKEN, CMDAPI_SECRET: "x" })).toEqual({ PATH: "p", HTTPS_PROXY: "http://proxy", NODE_CHANNEL_FD: "stdio" });
  });
});
