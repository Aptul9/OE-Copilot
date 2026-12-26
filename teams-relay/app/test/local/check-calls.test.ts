// What a relay needs for its calls on a computer without this repository: the two files of Teams it fetches
// (src/local/calling-files.ts), the check of a computer (src/local/check-calls.ts) and the package (scripts/bundles.mjs,
// windows/tools/stage-relay.mjs). Nothing here reaches Microsoft.
import { execFile, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import dgram from "node:dgram";
import fs from "node:fs";
import net, { type AddressInfo } from "node:net";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BUNDLES, callingScripts } from "../../scripts/bundles.mjs";
import { callingFilesThere, getCallingFiles } from "@/local/calling-files";
import { connects, stun } from "@/local/check-calls";
import { callingWorker } from "@/local/config";
import { tempDir } from "../helpers";

const APP = path.resolve(__dirname, "../..");
const sha = (s: string) => createHash("sha256").update(s).digest("hex");
const FILES: [string, string, string][] = [["a-1.js", "a.js", sha("one")], ["b-1.js", "b.js", sha("two")]];

afterEach(() => vi.unstubAllGlobals());

// the waits of node:timers/promises on the timers a test can move
vi.mock("node:timers/promises", () => ({ setTimeout: (ms: number, v?: unknown) => new Promise((r) => setTimeout(() => r(v), ms)) }));

describe("the files of Teams", () => {
  it("are fetched until they are there, whole and the right ones, and never again", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout"] });
    const lines: string[] = [];
    for (const m of ["log", "error"] as const) vi.spyOn(console, m).mockImplementation((...x) => void lines.push(x.join(" ")));
    const dir = path.join(tempDir(), "calling", "of-now");
    // the ones an earlier version pinned
    fs.mkdirSync(path.join(path.dirname(dir), "of-before"), { recursive: true });
    const answers = [new TypeError("fetch failed"), new Response("no", { status: 503 }), new Response("one"), new Response("not two"), new Response("one"), new Response("two")];
    const asked: string[] = [];
    vi.stubGlobal("fetch", async (url: string) => {
      asked.push(url.split("/").at(-1)!);
      const a = answers.shift()!;
      if (a instanceof Error) throw a;
      return a;
    });
    const got = getCallingFiles(dir, new AbortController().signal, FILES);
    let over = false;
    void got.finally(() => (over = true));
    while (!over) await vi.advanceTimersByTimeAsync(60_000);
    vi.useRealTimers();
    expect(asked).toEqual(["a-1.js", "a-1.js", "a-1.js", "b-1.js", "a-1.js", "b-1.js"]);
    expect([fs.readdirSync(dir).sort(), callingFilesThere(dir, FILES)]).toEqual([["a.js", "b.js"], true]);
    expect(fs.readdirSync(path.dirname(dir))).toEqual(["of-now"]);
    expect(lines.filter((l) => l.includes("no calls until the files of Teams are here"))).toHaveLength(3);
    expect(lines.join("\n")).toContain("tried again in 1 min: fetch failed");
    await getCallingFiles(dir, new AbortController().signal, FILES);
    expect(asked).toHaveLength(6);
  });
});

describe("the media relays", () => {
  it("answer a STUN request, or a connection, or not", async () => {
    const server = dgram.createSocket("udp4");
    server.on("message", (m, from) => m.readUInt16BE(0) === 1 && server.send(Buffer.concat([Buffer.from([1, 1, 0, 0]), m.subarray(4)]), from.port, from.address));
    await new Promise<void>((r) => server.bind(0, "127.0.0.1", r));
    const tcp = net.createServer().listen(0, "127.0.0.1");
    await new Promise((r) => tcp.once("listening", r));
    const { port } = tcp.address() as AddressInfo;
    expect(await stun("127.0.0.1", server.address().port)).toEqual(expect.any(Number));
    expect(await connects("127.0.0.1", port)).toEqual(expect.any(Number));
    server.close();
    await new Promise((r) => tcp.close(r));
    expect(await connects("127.0.0.1", port)).toBeNull();
  });
});

describe("the package of the relay", () => {
  it("has the scripts of the worker by what they import, and nothing of Microsoft", () => {
    const names = callingScripts();
    expect(names).toEqual(expect.arrayContaining(["calling-audio-bridge.mjs", "calling-host-helpers.mjs", "calling-live-host.mjs", "trouter-live-probe.mjs", "trouter-offline-probe.mjs"]));
    for (const f of names) {
      for (const [, name] of fs.readFileSync(path.join(APP, "scripts", f), "utf8").matchAll(/from "\.\/([^"]+)"/g)) expect(names, `${f} needs it`).toContain(name);
    }
  });

  // the staged folder as a PC gets it, for the system of this test: it starts with nothing of this checkout around it
  it("carries all the worker needs: relay.cjs --check and --check-calls run from it alone, and leave no trace", async () => {
    const out = tempDir("teamsrelay-stage-");
    execFileSync(process.execPath, [path.join(APP, "scripts", "bundles.mjs"), "relay"], { stdio: "pipe" });
    // what a developer may have there stays there
    fs.writeFileSync(path.join(APP, "calling", "cmd-trouter.js"), "Microsoft's");
    try {
      execFileSync(process.execPath, [path.join(APP, "..", "windows", "tools", "stage-relay.mjs"), APP, out, `${process.platform}-${process.arch}`], { stdio: "pipe" });
    } finally {
      fs.rmSync(path.join(APP, "calling", "cmd-trouter.js"));
    }
    expect(fs.readdirSync(path.join(out, "calling")).sort()).toEqual(callingScripts());
    for (const name of BUNDLES.relay.worker) expect(fs.existsSync(path.join(out, "node_modules", name)), name).toBe(true);
    expect(callingWorker(path.join(out, "dist"), "").missing).toBe("");
    const cwd = tempDir();
    const env = { PATH: process.env.PATH, HOME: cwd, TMPDIR: cwd } as unknown as NodeJS.ProcessEnv;
    const relay = path.join(out, "dist", "relay.cjs");
    execFileSync(process.execPath, [relay, "--check"], { cwd, env, stdio: "pipe" });
    // no network: the names and the files of Microsoft are out of reach
    const offline = path.join(cwd, "offline.cjs");
    fs.writeFileSync(offline, 'globalThis.fetch = async () => { throw Object.assign(new TypeError("fetch failed"), { cause: { code: "SELF_SIGNED_CERT_IN_CHAIN" } }); }; require("node:dns/promises").lookup = async () => { throw new Error("none"); };');
    const ended = await promisify(execFile)(process.execPath, ["--require", offline, relay, "--check-calls"], { cwd, env }).then((r) => ({ code: 0, ...r }), (e: { code: number; stdout: string; stderr: string }) => e);
    expect(ended.code, ended.stderr).toBe(1);
    const lines = ended.stdout.trim().split("\n");
    expect(lines).toHaveLength(1);
    expect(JSON.parse(lines[0])).toEqual({
      v: 1, ok: false, system: `${process.platform}-${process.arch}`, node: process.version,
      library: { ok: true }, tone: { ok: true, ms: expect.any(Number) }, files: { ok: false, error: "SELF_SIGNED_CERT_IN_CHAIN" },
      media: { name: false, udp: { 3478: null, 3479: null, 3480: null, 3481: null }, tcp: { 443: null } },
    });
    for (const own of [os.userInfo().username, os.hostname(), cwd]) expect(lines[0]).not.toContain(own);
    expect(fs.readdirSync(cwd)).toEqual(["offline.cjs"]);
  }, 120_000);
});
