// What a relay on the Node engine tells its server about files (src/local/relay-files.ts), and what a killed one leaves.
// Microsoft is played by test/fake-microsoft.ts.
import fs from "node:fs";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { FileLink } from "@/agent/files/relay";
import { LightApi } from "@/agent/light/api";
import type { Light } from "@/agent/light/context";
import { LightToken } from "@/agent/light/token";
import { dropLeftovers, FilesOfRelay } from "@/local/relay-files";
import { markControl } from "@/local/sign-in";
import { FakeMicrosoft, lightToken, ME, OTHER } from "../fake-microsoft";
import { tempDir } from "../helpers";

let ms: FakeMicrosoft;
let dir: string;
let said: string[];
let lines: string[];
let files: FilesOfRelay;
let stop: AbortController;

const save = (o: object = {}) => fs.writeFileSync(path.join(dir, "light-token.json"), JSON.stringify(lightToken(o)));
// an engine that has identified the account, or not yet
function engine(oid = ME) {
  const token = new LightToken(path.join(dir, "light-token.json"));
  const l = { token, api: new LightApi(token, () => "emea"), me: { oid, name: "" }, signedOut: false } as unknown as Light;
  files.use(l);
  return l;
}
const start = (edgeSeen = false) => (files = new FilesOfRelay({ stateDir: dir, edgeSeen, link: {} as FileLink, signal: stop.signal, say: (v) => void said.push(v) }));
// the next look, now
const look = () => vi.advanceTimersByTimeAsync(5_000);

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "Date"] });
  lines = [];
  for (const m of ["log", "error"] as const) vi.spyOn(console, m).mockImplementation((...x) => void lines.push(x.join(" ")));
  ms = new FakeMicrosoft();
  vi.stubGlobal("fetch", ms.fetch);
  dir = tempDir();
  said = [];
  stop = new AbortController();
  save();
  start();
});
afterEach(() => {
  stop.abort();
  vi.useRealTimers();
  expect(lines.join("\n")).not.toMatch(/secret|rt-|contoso|https:/);
});

// setTimeout of node:timers/promises is not the one vitest replaces
vi.mock("node:timers/promises", () => ({
  setTimeout: (ms: number, v?: unknown, o?: { signal?: AbortSignal }) =>
    new Promise((resolve, reject) => {
      const t = setTimeout(() => resolve(v), ms);
      o?.signal?.addEventListener("abort", () => (clearTimeout(t), reject(o.signal!.reason)), { once: true });
    }),
}));

describe("whether files can go", () => {
  it("is told once the account is identified and Microsoft gives its OneDrive, with the engine's own sign-in", async () => {
    void files.run();
    await look();
    const l = engine("");
    await look();
    expect([said, ms.seen]).toEqual([[], []]);
    l.me.oid = ME;
    await look();
    expect(said).toEqual(["1"]);
    expect(ms.kinds()).toEqual(["token", "token", "drive"]);
    expect(fs.readdirSync(dir)).toEqual(["light-token.json"]);
    // not again at each look, but every half hour
    await look();
    expect(ms.kinds()).toHaveLength(3);
    await vi.advanceTimersByTimeAsync(30 * 60_000);
    expect(ms.kinds().filter((k) => k === "drive")).toHaveLength(2);
    // Teams signed out, and back
    l.signedOut = true;
    await look();
    l.signedOut = false;
    await look();
    expect(said).toEqual(["1", "", "1"]);
  });

  it("is no behind Defender for Cloud Apps, whatever the engine does, and nothing is asked", async () => {
    markControl(dir, true);
    void files.run();
    engine();
    await look();
    expect(said).toEqual(["mcas"]);
    await expect(files.who(0)).rejects.toMatchObject({ reason: "mcas", detail: "session control" });
    markControl(dir, false);
    save({ mcas: true });
    await look();
    expect([said, ms.seen]).toEqual([["mcas"], []]);
    // a new sign-in did not meet it
    save();
    await look();
    expect(said).toEqual(["mcas", "1"]);
  });

  it("is no while nobody looked for it: the token file of an earlier version", async () => {
    save({ mcas: undefined });
    void files.run();
    engine();
    await look();
    await look();
    expect([said, ms.seen]).toEqual([["unsettled"], []]);
    save();
    await look();
    expect(said).toEqual(["unsettled", "1"]);
  });

  it("is no with Microsoft Edge until the owner has looked at it, whose word overrides nothing the relay met or Microsoft says", async () => {
    save({ mcas: "hidden" });
    void files.run();
    engine();
    await look();
    expect([said, ms.seen]).toEqual([["edge"], []]);
    await expect(files.who(0)).rejects.toMatchObject({ reason: "no-light" });
    stop.abort();
    stop = new AbortController();
    said = [];
    start(true);
    void files.run();
    engine();
    await look();
    expect(said).toEqual(["1"]);
    ms.hook = (s) => (s.kind === "drive" ? new Response("{}", { status: 403 }) : null);
    files.recheck();
    await look();
    expect(said).toEqual(["1", "policy"]);
    ms.hook = () => null;
    markControl(dir, true);
    await look();
    expect(said).toEqual(["1", "policy", "mcas"]);
    markControl(dir, false);
    save({ mcas: undefined });
    await look();
    expect(said.at(-1)).toBe("unsettled");
  });

  it("is no-grant, policy or binding where Microsoft or the tenant refuses, asked again in half an hour or after a refused send", async () => {
    const graphSays = (status: number, body: string): FakeMicrosoft["hook"] => (s, b) => (s.kind === "token" && b.toString().includes("graph.microsoft.com") ? new Response(body, { status }) : null);
    const drive = (status: number): FakeMicrosoft["hook"] => (s) => (s.kind === "drive" ? new Response("{}", { status }) : null);
    const cases: [string, FakeMicrosoft["hook"], object?][] = [
      ["no-grant", graphSays(400, '{"error":"interaction_required"}')],
      ["no-grant", graphSays(400, '{"error":"invalid_grant"}')],
      ["policy", drive(403)],
      ["no-drive", drive(404)],
      ["binding", () => null, { oid: OTHER }],
    ];
    void files.run();
    const checks = vi.spyOn(files, "who");
    for (const [want, hook, claims = {}] of cases) {
      ms.hook = hook;
      ms.graphClaims = claims;
      said = [];
      engine();
      await look();
      expect(said).toEqual([want]);
      const n = checks.mock.calls.length;
      await look();
      expect(checks).toHaveBeenCalledTimes(n);
      files.recheck();
      await look();
      expect(checks).toHaveBeenCalledTimes(n + 1);
      ms.hook = () => null;
      ms.graphClaims = {};
      engine();
      await look();
      expect(said.at(-1), want).toBe("1");
    }
  });

  it("stays as it was while the network fails", async () => {
    void files.run();
    engine();
    await look();
    expect(said).toEqual(["1"]);
    for (const down of [new TypeError("fetch failed"), new Response("{}", { status: 503 }), new Response("{}", { status: 429 })]) {
      ms.hook = () => down;
      // nothing kept in memory
      engine();
      await look();
    }
    ms.hook = () => null;
    await vi.advanceTimersByTimeAsync(15 * 60_000);
    expect([said, ms.kinds().at(-1)]).toEqual([["1"], "drive"]);
  });

  it("gives a file on its way the account again once the new engine has identified it, and ends with the relay", async () => {
    engine();
    expect(await files.who(0)).toMatchObject({ oid: ME });
    const l = engine("");
    await expect(files.who(0)).rejects.toMatchObject({ reason: "binding", detail: "account unknown" });
    const waiting = files.who(60_000);
    await look();
    l.me.oid = ME;
    await look();
    expect(await waiting).toMatchObject({ oid: ME });
    l.me.oid = "";
    const stopped = files.who(60_000).catch(() => "ended");
    await look();
    stop.abort();
    expect(await stopped).toBe("ended");
  });
});

it("a start removes the files a killed relay left half way, and no other", () => {
  const [uploadsDir, filesDir] = [path.join(dir, "uploads"), path.join(dir, "files")];
  const put = (d: string, ...names: string[]) => (fs.mkdirSync(d), names.forEach((n) => fs.writeFileSync(path.join(d, n), "x")));
  put(uploadsDir, "0123456789abcdef.bin", "0123456789abcdef.png");
  put(filesDir, "0123456789abcdef.pdf", "0123456789abcdef.pdf.part");
  dropLeftovers({ uploadsDir, filesDir });
  expect([fs.readdirSync(uploadsDir), fs.readdirSync(filesDir)]).toEqual([["0123456789abcdef.png"], ["0123456789abcdef.pdf"]]);
  dropLeftovers({ uploadsDir: path.join(dir, "none"), filesDir });
});
