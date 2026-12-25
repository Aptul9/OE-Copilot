// The files of a relay on the Node engine as tasks beside its loop (src/agent/light/files.ts, commands.ts), with the
// account they go from (src/local/relay-files.ts): Microsoft is played by test/fake-microsoft.ts, the server by a link of
// the test.
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { loadConfig } from "@/agent/config";
import { SaysNo, type FileLink } from "@/agent/files/relay";
import { lightHandlers, runLightCommands } from "@/agent/light/commands";
import type { Light } from "@/agent/light/context";
import { readList } from "@/agent/light/loop";
import { createLight } from "@/agent/light/slot";
import { NoRoom } from "@/agent/logic/files";
import type { Notify } from "@/agent/push/notifier";
import { SlotStore } from "@/agent/store/slot-store";
import { FilesOfRelay } from "@/local/relay-files";
import { markControl } from "@/local/sign-in";
import { cmdProgressKey, cmdResultKey } from "@/shared/slot-db/state";
import { CHAT, CHAT2, CONV, FakeMicrosoft, lightToken, OTHER, SHARED } from "../fake-microsoft";
import { tempDir } from "../helpers";

const A = "0123456789abcdef.bin";
const B = "fedcba9876543210.bin";
const sha = (b: Buffer) => createHash("sha256").update(b).digest("hex");

let ms: FakeMicrosoft;
let store: SlotStore;
let dir: string;
let l: Light;
let link: FileLink;
let files: FilesOfRelay;
let stop: AbortController;
let onServer: Map<string, Buffer>;
let stored: Map<string, Buffer>;
let lines: string[];
const here = (d: "uploads" | "files") => (fs.existsSync(path.join(dir, d)) ? fs.readdirSync(path.join(dir, d)) : []);
const tokenFile = () => path.join(dir, "light-token.json");
const signIn = (o: object = {}) => fs.writeFileSync(tokenFile(), JSON.stringify(lightToken(o)));

// The engine started again, as after a relay:login
async function engine() {
  const notifier = { message: async () => undefined, alert: async () => 0, notice: async () => 0, call: async () => 0, missedCall: async () => 0, deviceCount: () => 0 } as Notify;
  const env = { ACCOUNT: "1", LOCAL_RELAY: "1", DOMAIN: "relay.example", DB_PATH: path.join(dir, "relay.db"), APP_DB: path.join(dir, "app.db") };
  l = createLight(loadConfig(env), store, notifier);
  files.use(l);
  expect(await readList(l)).toBe(true);
}
const run = () => runLightCommands(l, lightHandlers({ list: async () => true, activity: async () => true }));

beforeEach(async () => {
  vi.clearAllMocks();
  lines = [];
  for (const m of ["log", "error"] as const) vi.spyOn(console, m).mockImplementation((...x) => void lines.push(x.join(" ")));
  ms = new FakeMicrosoft();
  vi.stubGlobal("fetch", ms.fetch);
  dir = tempDir();
  fs.mkdirSync(path.join(dir, "uploads"));
  store = SlotStore.open(path.join(dir, "relay.db"));
  signIn();
  stop = new AbortController();
  onServer = new Map([[A, Buffer.alloc(4_000_000, 7)], [B, Buffer.from("second")]]);
  stored = new Map();
  link = {
    fetchUpload: async (file, target, onShare) => {
      fs.writeFileSync(target, onServer.get(file)!);
      onShare(1);
    },
    hasFile: async (name) => stored.has(name),
    storeFile: async (name, file, onShare) => {
      stored.set(name, fs.readFileSync(file));
      onShare(1);
    },
  };
  files = new FilesOfRelay({ stateDir: dir, edgeSeen: false, link, signal: stop.signal, say: () => undefined });
  await engine();
  ms.seen = [];
});

const arg2 = (...f: [string, string][]) => JSON.stringify({ files: f.map(([file, name]) => ({ file, name })), text: "For you" });
const over = async () => {
  await files.settled();
};
async function send(names: [string, string][] = [[A, "a.pdf"]]) {
  const id = store.enqueue("sendfile", CHAT, arg2(...names));
  await run();
  await over();
  return { id, status: store.commandStatus(id), result: JSON.parse(store.getState(cmdResultKey(id)) || "null") as { reason: string; detail: string } | null };
}

describe("a file for a chat", () => {
  it("goes from the server to OneDrive, shared with the chat, as one message, and leaves nothing on this computer", async () => {
    const { id, status, result } = await send([[A, "a.pdf"], [B, "b.txt"]]);
    expect([status, result]).toEqual(["done", null]);
    expect(ms.items.map((i) => [i.name, i.sha256])).toEqual([["a.pdf", sha(onServer.get(A)!)], ["b.txt", sha(onServer.get(B)!)]]);
    expect(ms.posts).toHaveLength(1);
    expect([ms.posts[0].conv, ms.posts[0].body.content]).toEqual([CONV, "<p>For you</p>"]);
    expect(ms.posted().map((f) => f.fileName)).toEqual(["a.pdf", "b.txt"]);
    for (const f of ms.posted()) expect(ms.links.get(f.objectUrl)!.people).toEqual([OTHER]);
    expect(ms.kinds()).not.toContain("stray");
    expect([here("uploads"), store.getState(cmdProgressKey(id))]).toEqual([[], "100"]);
    // no token, name, chat or address in the log
    expect(lines.join("\n")).not.toMatch(/a\.pdf|Project files|https:|Bearer|\.s{50}/);
  });

  it("is refused before a byte moves when Microsoft or the tenant refuses, with the reason, and the account is looked at again", async () => {
    const fetched = vi.spyOn(link, "fetchUpload");
    const again = vi.spyOn(files, "recheck");
    const graphSays = (status: number, body: string) => (ms.hook = (s, b) => (s.kind === "token" && b.toString().includes("graph.microsoft.com") ? new Response(body, { status }) : null));
    const cases: [string, () => void][] = [
      ["no-grant scope", () => graphSays(400, '{"error":"interaction_required"}')],
      ["no-grant scope", () => graphSays(400, '{"error":"invalid_grant"}')],
      ["no-grant scope", () => (ms.graphClaims = { scp: "User.Read Files.Read" })],
      ["binding oid", () => (ms.graphClaims = { oid: OTHER })],
      ["binding tenant", () => (ms.graphClaims = { tid: OTHER })],
      // the token for the chat service is of somebody else than the engine identified
      ["binding account", () => (ms.teamsClaims = { oid: OTHER })],
      ["policy HTTP 403", () => (ms.hook = (s) => (s.kind === "drive" ? new Response("{}", { status: 403 }) : null))],
      ["upload network", () => graphSays(503, "{}")],
    ];
    for (const [want, given] of cases) {
      ms.graphClaims = ms.teamsClaims = {};
      ms.hook = () => null;
      l.token.renewAll();
      given();
      const { status, result } = await send();
      expect([status, `${result?.reason} ${result?.detail}`]).toEqual(["failed", want]);
    }
    expect([fetched.mock.calls.length, again.mock.calls.length, ms.posts.length, new Set(ms.kinds())]).toEqual([0, cases.length - 1, 0, new Set(["token", "drive"])]);
    // a refusal for files is no sign-out: the chats go on
    expect(l.signedOut).toBe(false);
  });

  it("asks Microsoft for nothing behind Defender for Cloud Apps, nor before that is known", async () => {
    signIn({ mcas: true });
    expect((await send()).result).toEqual({ reason: "mcas", detail: "session control" });
    signIn();
    markControl(dir, true);
    expect((await send()).result).toEqual({ reason: "mcas", detail: "session control" });
    markControl(dir, false);
    signIn({ mcas: undefined });
    expect((await send()).result).toEqual({ reason: "no-light", detail: "" });
    expect([ms.seen, here("uploads")]).toEqual([[], []]);
    signIn();
    expect((await send()).status).toBe("done");
  });

  it("met by a sign-in while a file is on its way, ends it and takes it back", async () => {
    ms.hook = (s) => (s.kind === "createLink" && markControl(dir, true), null);
    expect((await send()).result).toEqual({ reason: "mcas", detail: "session control" });
    expect([ms.items, ms.posts, ms.kinds().filter((k) => k === "delete").length]).toEqual([[], [], 1]);
  });

  it("takes back only its own items when anything fails before the message", async () => {
    ms.items = [{ id: "NOT-MINE", name: "a.pdf", size: 1, sha256: "" }];
    let n = 0;
    const cases: [string, FakeMicrosoft["hook"]][] = [
      ["share-denied status 403", (s) => (s.kind === "createLink" ? new Response("{}", { status: 403 }) : null)],
      // somebody joined the chat meanwhile
      ["recipients changed", (s) => ((s.kind === "permissions" && ms.members.push("a0a0a0a0-0000-4000-8000-000000000009"), null))],
      // a relay:login signs another account in once the file is up
      ["binding changed", async (s) => {
        if (s.kind !== "createLink") return null;
        ms.teamsClaims = ms.graphClaims = { oid: OTHER };
        await engine();
        return null;
      }],
      // Microsoft withdraws the files while one goes up
      ["no-grant scope", (s, b) => {
        if (s.kind === "range") l.token.renewAll();
        return s.kind === "token" && b.toString().includes("graph.microsoft.com") && ms.items.length > 1 ? new Response('{"error":"invalid_grant"}', { status: 400 }) : null;
      }],
      ["rejected status 403", (s) => (s.kind === "post" ? new Response("{}", { status: 403 }) : null)],
    ];
    for (const [want, hook] of cases) {
      ms.members = ms.members.slice(0, 2);
      ms.teamsClaims = ms.graphClaims = {};
      ms.hook = () => null;
      await engine();
      ms.hook = hook;
      const { status, result } = await send();
      expect([status, `${result?.reason} ${result?.detail}`]).toEqual(["failed", want]);
      expect(ms.items.map((i) => i.id), want).toEqual(["NOT-MINE"]);
      expect(ms.kinds().filter((k) => k === "delete"), want).toHaveLength(++n);
    }
    expect([ms.posts, here("uploads")]).toEqual([[], []]);
  });

  it("leaves the items of a message that may be out, and never posts it twice", async () => {
    for (const [answer, detail] of [[new Response("{}", { status: 503 }), "status 503"], [new TypeError("fetch failed"), "network"]] as const) {
      ms.items = [];
      ms.seen = [];
      ms.hook = (s) => (s.kind === "post" ? answer : null);
      expect((await send()).result).toEqual({ reason: "unknown", detail });
      expect([ms.items.length, ms.kinds().filter((k) => k === "post").length, ms.kinds().includes("delete")]).toEqual([1, 1, false]);
    }
  });

  it("is refused whole when the command is not as the web app writes it, its own uploads deleted", async () => {
    const bad = [
      arg2([A, "../a"]), arg2([A, "a"], [A, "b"]), arg2([A, "a"], ["../x.bin", "b"]), "{", JSON.stringify({ files: [] }), JSON.stringify({ files: [{ file: A, name: "a" }], text: 5 }),
    ];
    for (const args of bad) {
      fs.writeFileSync(path.join(dir, "uploads", A), "x");
      fs.writeFileSync(path.join(dir, "uploads", B), "x");
      const id = store.enqueue("sendfile", CHAT, args);
      await run();
      await over();
      expect(JSON.parse(store.getState(cmdResultKey(id))), args).toEqual({ reason: "upload", detail: "input" });
      expect(here("uploads")).toEqual(args.includes(A) && args !== "{" ? [B] : [A, B]);
    }
    expect(ms.posts).toEqual([]);
  });

  it("holds the commands of its chat and the next file, however long it takes, and nothing else", async () => {
    let arrive!: () => void;
    const gate = new Promise<void>((r) => (arrive = r));
    const { fetchUpload } = link;
    link.fetchUpload = async (...x) => (await gate, fetchUpload(...x));
    const file = store.enqueue("sendfile", CHAT, arg2([A, "a.pdf"]));
    await run();
    const text = store.enqueue("send", CHAT, "after the file");
    const second = store.enqueue("sendfile", CHAT2, arg2([B, "b.txt"]));
    const behindSecond = store.enqueue("send", CHAT2, "after the second");
    const other = store.enqueue("activity", "", "");
    await run();
    const status = () => [file, text, second, behindSecond, other].map((id) => store.commandStatus(id));
    expect(status()).toEqual(["running", "pending", "pending", "pending", "done"]);
    // ten minutes later they still wait, and a command nobody holds does not
    const late = Math.floor(Date.now() / 1000) - 600;
    (store as unknown as { db: import("better-sqlite3").Database }).db.prepare("UPDATE commands SET ts=? WHERE status='pending'").run(late);
    const forgotten = store.enqueue("resync", "", "", null, late);
    await run();
    expect([...status(), store.commandStatus(forgotten)]).toEqual(["running", "pending", "pending", "pending", "done", "failed"]);
    arrive();
    await over();
    await run();
    await over();
    await run();
    expect(status()).toEqual(["done", "done", "done", "done", "done"]);
    expect(ms.posts.map((p) => p.body.content)).toEqual(["<p>For you</p>", expect.stringContaining("after the file"), "<p>For you</p>", expect.stringContaining("after the second")]);
    expect(files.held.size).toBe(0);
  });

  it("holds no answer, hang-up or mute of a call with a person of that chat, nor a join", async () => {
    let arrive!: () => void;
    const gate = new Promise<void>((r) => (arrive = r));
    link.fetchUpload = async () => gate;
    store.enqueue("sendfile", CHAT, arg2([A, "a.pdf"]));
    await run();
    const asked: string[] = [];
    l.calls = { command: async (op: string) => (asked.push(op), true) } as unknown as Light["calls"];
    const ids = (["answer", "mute", "hangup"] as const).map((type) => store.enqueue(type, CHAT, "{}"));
    const meeting = store.enqueue("meeting", CHAT, "");
    await runLightCommands(l, lightHandlers({ list: async () => true, activity: async () => true }), "calls");
    expect([asked, ids.map((id) => store.commandStatus(id))]).toEqual([["answer", "mute", "hangup"], ["done", "done", "done"]]);
    await runLightCommands(l, lightHandlers({ list: async () => true, activity: async () => true }), "other");
    expect([store.commandStatus(meeting), files.held.size]).toEqual(["failed", 0]);
    arrive();
    await over();
  });

  it("cut by a stop of the relay is unconfirmed at the next start, posted no more, its upload gone", async () => {
    ms.hook = (s) => (s.kind === "createLink" && stop.abort(new Error("stopping")), null);
    const id = store.enqueue("sendfile", CHAT, arg2([A, "a.pdf"]));
    await run();
    await over();
    expect([store.commandStatus(id), store.getState(cmdResultKey(id)), ms.posts, here("uploads")]).toEqual(["running", "", [], []]);
    await run();
    expect(store.commandStatus(id)).toBe("unconfirmed");
  });
});

describe("a relay:login while files are on their way", () => {
  it("leaves them alone: the engine that comes back neither ends nor runs them again, and one message is posted", async () => {
    let arrive!: () => void;
    const gate = new Promise<void>((r) => (arrive = r));
    const { fetchUpload } = link;
    link.fetchUpload = async (...x) => (await gate, fetchUpload(...x));
    const id = store.enqueue("sendfile", CHAT, arg2([A, "a.pdf"]));
    await run();
    await engine();
    await run();
    expect(store.commandStatus(id)).toBe("running");
    const text = store.enqueue("send", CHAT, "after the file");
    await run();
    expect(store.commandStatus(text)).toBe("pending");
    arrive();
    await over();
    await run();
    expect([store.commandStatus(id), store.commandStatus(text), ms.posts.length, ms.items.length]).toEqual(["done", "done", 2, 1]);
  });
});

describe("an attachment for the app", () => {
  const data = Buffer.from(Array.from({ length: 20_000_000 }, (_, i) => (i * 31) % 251));
  beforeEach(() => void (ms.shared = { size: data.length, read: (from, to) => data.subarray(from, to), version: "v1" }));
  async function get(url = SHARED, name = "report.bin") {
    const id = store.enqueue("download", url, JSON.stringify({ name }));
    await run();
    await over();
    return { id, status: store.commandStatus(id), result: JSON.parse(store.getState(cmdResultKey(id))) as { f?: string; error?: string } };
  }
  const ranges = () => ms.seen.filter((s) => s.kind === "bytes").map((s) => s.range);

  it("comes through Graph in ranges, goes to the server before the command is done, and leaves this computer", async () => {
    const { id, status, result } = await get();
    const f = result.f!;
    expect(f).toMatch(/^[0-9a-f]{16}\.bin$/);
    expect([status, sha(stored.get(f)!)]).toEqual(["done", sha(data)]);
    expect(ms.kinds()).toEqual(["token", "item", "bytes", "bytes", "bytes"]);
    expect(ranges()).toEqual(["bytes=0-8388607", "bytes=8388608-16777215", "bytes=16777216-19999999"]);
    expect(ms.seen.filter((s) => s.kind === "bytes").every((s) => !s.authorized)).toBe(true);
    expect([here("files"), store.getState(cmdProgressKey(id))]).toEqual([[], "100"]);
    // asked again, the server has it
    expect((await get()).result).toEqual({ f });
    expect(ranges()).toHaveLength(3);
    expect(lines.join("\n")).not.toMatch(/report\.bin|https:|tempauth|secret/);
  });

  it("goes on after a range without an answer, and takes a new address where the first one ran out", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout"], shouldAdvanceTime: true, advanceTimeDelta: 200 });
    let n = 0;
    ms.hook = (s) => (s.kind !== "bytes" ? null : ([null, new TypeError("terminated"), new Response("", { status: 503 }), new Response("", { status: 403 })][n++] ?? null));
    const { status, result } = await get();
    vi.useRealTimers();
    expect([status, sha(stored.get(result.f!)!)]).toEqual(["done", sha(data)]);
    expect(ms.kinds().filter((k) => k === "item")).toHaveLength(2);
  });

  it("is refused in the words of its reason, and never comes in pieces of two versions", async () => {
    const DENIED = "Microsoft refused this account access to the file.";
    const FAILED = "Microsoft did not give the file.";
    const on = (kind: string, make: (n: number) => Response | null) => {
      let n = 0;
      ms.hook = (s) => (s.kind === kind ? make(n++) : null);
    };
    const cases: [string, () => void][] = [
      [DENIED, () => on("item", () => new Response("{}", { status: 403 }))],
      ["The file is no longer there.", () => on("item", () => new Response("{}", { status: 404 }))],
      ["This link cannot be downloaded here: open it in Teams.", () => on("item", () => Response.json({ size: 1, folder: {} }))],
      [FAILED, () => on("item", () => Response.json({ size: 1, file: {}, "@microsoft.graph.downloadUrl": "https://files.example.test/x" }))],
      ["The file is empty.", () => (ms.shared.size = 0)],
      // denied again with a new address
      [DENIED, () => on("bytes", () => new Response("", { status: 403 }))],
      // a page in place of the file, and more bytes than asked
      [FAILED, () => on("bytes", () => new Response("<html>", { status: 200 }))],
      [FAILED, () => on("bytes", () => new Response(data, { status: 200, headers: { "content-length": String(data.length) } }))],
      [FAILED, () => on("bytes", (n) => (n === 1 && (ms.shared.version = "v2"), null))],
      ["The Teams sign-in of this account gives no access to files now.", () => (ms.graphClaims = { oid: OTHER })],
    ];
    for (const [error, given] of cases) {
      ms.hook = () => null;
      ms.graphClaims = {};
      l.token.renewAll();
      Object.assign(ms.shared, { size: data.length, version: "v1" });
      given();
      expect(await get()).toMatchObject({ status: "failed", result: { error } });
    }
    expect((await get("https://files.example.test/report.bin")).result).toEqual({ error: "This link cannot be downloaded here: open it in Teams." });
    expect([stored.size, here("files")]).toEqual([0, []]);
  });

  it("asks Microsoft for nothing behind Defender for Cloud Apps", async () => {
    markControl(dir, true);
    expect((await get()).result).toEqual({ error: "The tenant controls the session with Defender for Cloud Apps, so files cannot be downloaded here: open it in Teams." });
    expect(ms.seen).toEqual([]);
  });

  it("says why when a disk is full, here or there", async () => {
    link.storeFile = async () => Promise.reject(new SaysNo("The server does not have room for this file: it keeps 5 GB of its disk free."));
    expect((await get()).result).toEqual({ error: "The server does not have room for this file: it keeps 5 GB of its disk free." });
    vi.spyOn(fs.promises, "statfs").mockResolvedValue({ bavail: 5_010_000, bsize: 1000 } as fs.StatsFs);
    expect((await get()).result).toEqual({ error: "The computer of the relay does not have room for this file: it keeps 5 GB of its disk free." });
    vi.mocked(fs.promises.statfs).mockRestore();
    link.fetchUpload = async () => Promise.reject(new NoRoom());
    expect((await send()).result).toEqual({ reason: "upload", detail: "no room" });
    expect([here("files"), here("uploads")]).toEqual([[], []]);
  });

  it("does not hold a text or another file, and a copy that cannot be deleted does not change how it ended", async () => {
    let arrive!: () => void;
    const gate = new Promise<void>((r) => (arrive = r));
    const { storeFile } = link;
    link.storeFile = async (...x) => (await gate, storeFile(...x));
    const first = store.enqueue("download", SHARED, JSON.stringify({ name: "report.bin" }));
    const second = store.enqueue("download", SHARED, JSON.stringify({ name: "report.txt" }));
    const text = store.enqueue("send", CHAT, "meanwhile");
    await run();
    await run();
    expect([first, second, text].map((id) => store.commandStatus(id))).toEqual(["running", "pending", "done"]);
    const rm = vi.spyOn(fs.promises, "rm").mockRejectedValue(new Error("EBUSY"));
    arrive();
    await over();
    expect(store.commandStatus(first)).toBe("done");
    rm.mockRestore();
    await run();
    await over();
    expect(store.commandStatus(second)).toBe("done");
  });
});
