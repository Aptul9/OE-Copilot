// Calls and meetings of an account on another computer, with no Microsoft and no browser: the real bundle of the relay
// (dist/relay.cjs, RELAY_ENGINE=node) and the real web app in Rust (WEBAPP_BIN: teamsrelay-web of webapp-rs) with its
// sockets. Teams is a server of 127.0.0.1 that a preload puts behind fetch and WebSocket, and the worker of the calls does
// what the test says (test/fake-worker.ts). With CALLING_FILES, the folder of the two files of scripts/fetch-calling.mjs,
// the real worker runs too, as far as it goes without Teams. Without WEBAPP_BIN the tests are skipped.
import { fork, spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import path from "node:path";
import Database from "better-sqlite3";
import { build } from "esbuild";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { WebSocket, WebSocketServer } from "ws";
import { bundleOptions, copyCalling } from "../../scripts/bundles.mjs";
import { CallingAudioBridge } from "../../scripts/calling-audio-bridge.mjs";
import { callingFolder } from "@/local/calling-files";
import { acquireLoginLock } from "@/local/lock";
import { CALL_AUDIO_PATH } from "@/shared/relay-sync";
import { fakeWorkers, type FakeWorker } from "../fake-worker";
import { tempDir } from "../helpers";

const BIN = process.env.WEBAPP_BIN ?? "";
const FILES = process.env.CALLING_FILES ?? "";
const APP = path.resolve(__dirname, "../..");
const PASSCODE = "LeakMarker77Zq";
const LINK = `https://teams.microsoft.com/meet/123456789012?p=${PASSCODE}`;
const THREAD = "19:meeting_ZmljdGl0aW91cw@thread.v2";
const TENANT = "00000000-0000-4000-8000-000000000001";
const ORGANIZER = "00000000-0000-4000-8000-000000000002";
const ME = "00000000-0000-4000-8000-00000000000a";
const ANNA = "00000000-0000-4000-8000-00000000000b";
const REGISTRAR = "https://teams.microsoft.com/registrar/prod/V2/registrations";

type Person = { name: string; muted: boolean; lobby: boolean };
type Call = { acc: number; caller: string; since: number; active?: boolean; muted?: boolean; meeting?: { phase: string; count: number; waiting: number; people: Person[] } };
type End = { acc: number; caller: string; since: number; end: string };
type Relay = { slot: number; token: string; state: string; process: ChildProcess; lines: string[]; exited: Promise<number | null> };

let root: string;
let base: string;
let cookie: string;
let web: ChildProcess;
let teams: http.Server;
let trouter: WebSocketServer;
let preload: string;
let fake: Awaited<ReturnType<typeof fakeWorkers>>;
let relay: Relay;
const output: string[] = [];
const relays: Relay[] = [];
const streams: AbortController[] = [];
const asked: { method: string; url: string; body: string }[] = [];
let liveMeeting = false;
let trouterAnswers = true;
// what the app sees: the last events of its stream
let calls: Call[] = [];
let ends: End[] = [];
let accounts: { slot: number; callAudio: boolean; callJoin: boolean }[] = [];

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
async function until<T>(what: string, check: () => T | Promise<T>, timeout = 20_000): Promise<NonNullable<T>> {
  const end = Date.now() + timeout;
  for (;;) {
    const v = await check();
    if (v) return v as NonNullable<T>;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}\n${output.slice(-40).join("\n")}`);
    await sleep(50);
  }
}

const listen = async (s: http.Server) => {
  await new Promise<void>((r) => s.listen(0, "127.0.0.1", r));
  return (s.address() as AddressInfo).port;
};
const jwt = (claims: object) => `x.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.${"x".repeat(120)}`;

// The services of Teams the relay and the worker ask, as far as these tests need them
function answerOf(method: string, url: URL): [number, unknown] {
  const p = url.pathname;
  if (p.endsWith("/oauth2/v2.0/token")) return [200, { access_token: jwt({ oid: ME, upn: "test.user@contoso.example", name: "Test User", exp: Date.now() / 1000 + 3600 }), expires_in: 3600 }];
  if (p === "/api/authsvc/v1.0/authz") {
    return [200, {
      tokens: { skypeToken: jwt({ skypeid: `orgid:${ME}`, tid: TENANT }), expiresIn: 3600 }, region: "emea", partition: "emea01",
      regionGtms: { calling_trouterUrl: "https://go.trouter.teams.microsoft.com/v4/a", calling_registrarUrl: REGISTRAR, calling_conversationServiceUrl: "https://api.flightproxy.teams.microsoft.com/api/v2/epconv" },
    }];
  }
  if (p.startsWith("/registrar/")) return [method === "DELETE" ? 200 : 202, {}];
  if (url.hostname === "config.teams.microsoft.com") return [200, { MDN_TRAP: { Service: { tokenUrl: "https://api.flightproxy.teams.microsoft.com/relay" }, Relay: { Turn: { fqdns: ["relay.teams.microsoft.com"] } } } }];
  if (p.startsWith("/api/csa/")) {
    const last = { id: "1", content: "<p>ciao</p>", originalArrivalTime: new Date(Date.now() - 60_000).toISOString() };
    const chat = (id: string, more: object) => ({ id, isRead: true, members: [{ mri: `8:orgid:${ME}` }, { mri: `8:orgid:${ANNA}` }], lastMessage: last, ...more });
    return [200, { chats: [chat("19:anna@unq.gbl.spaces", { isOneOnOne: true }), chat(THREAD, { title: "Weekly sync", chatType: "meeting" })] }];
  }
  if (p.includes("/fetchShortProfile")) return [200, { value: [{ mri: `8:orgid:${ANNA}`, displayName: "Anna Rossi", givenName: "Anna" }] }];
  if (decodeURIComponent(p).endsWith(`/conversations/${THREAD}`)) {
    return [200, { threadProperties: liveMeeting ? { awareness_conversationLiveState: JSON.stringify({ status: "Active" }), meetingInfo: JSON.stringify({ tenantId: TENANT, organizerId: ORGANIZER }) } : {} }];
  }
  if (url.hostname === "api.flightproxy.teams.microsoft.com") return [500, {}];
  if (url.hostname.startsWith("presence.")) return [200, []];
  return [200, { messages: [], value: [] }];
}

// Trouter as the client of Teams web speaks to it: connected once it sent its token
function serveTrouter(server: http.Server) {
  const wss = new WebSocketServer({ server });
  wss.on("connection", (ws) => {
    ws.send("1::");
    ws.on("message", (d) => {
      if (!trouterAnswers || !String(d).includes("user.authenticate")) return;
      const connected = { surl: "https://fake.trouter.teams.microsoft.com/v4/f/1/", connectparams: { se: Date.now() + 86_400_000 }, ttl: 3600, id: "1", ccid: "1", reconnectUrl: "wss://fake.trouter.teams.microsoft.com/v4/c" };
      ws.send(`5:::${JSON.stringify({ name: "trouter.connected", args: [connected] })}`);
    });
  });
  return wss;
}

// Every address but this computer goes to the server above, in the relay and in the worker, which inherits the option
const PRELOAD = (port: number) => `
const real = globalThis.fetch, Real = globalThis.WebSocket, here = (u) => ["127.0.0.1", "localhost"].includes(new URL(u).hostname);
globalThis.fetch = async (input, init) => {
  const req = new Request(input, init);
  if (here(req.url)) return real(input, init);
  const headers = new Headers(req.headers);
  headers.set("x-url", req.url);
  const body = ["GET", "HEAD"].includes(req.method) ? undefined : Buffer.from(await req.arrayBuffer());
  return real("http://127.0.0.1:${port}/", { method: req.method, headers, body, redirect: "manual", signal: req.signal });
};
globalThis.WebSocket = class extends Real { constructor(url) { super(here(url) ? url : "ws://127.0.0.1:${port}/"); } };
`;

function processOf(command: string, args: string[], env: Record<string, string>) {
  const p = spawn(command, args, { cwd: root, env: { PATH: process.env.PATH ?? "", HOME: root, TMPDIR: root, ...env } as unknown as NodeJS.ProcessEnv, stdio: ["ignore", "pipe", "pipe"] });
  const lines: string[] = [];
  for (const s of [p.stdout, p.stderr]) s.on("data", (d) => (lines.push(...String(d).split("\n").filter(Boolean)), output.push(...String(d).split("\n").filter(Boolean))));
  return { process: p, lines, exited: new Promise<number | null>((r) => p.once("exit", (code) => r(code))) };
}

async function api(method: string, p: string, body?: unknown) {
  const r = await fetch(`${base}${p}`, { method, headers: { origin: base, cookie, ...(body ? { "content-type": "application/json" } : {}) }, body: body ? JSON.stringify(body) : undefined });
  const text = await r.text();
  return { status: r.status, headers: r.headers, body: (text ? JSON.parse(text) : null) as Record<string, unknown> };
}

// The event stream of an open app
async function follow(slot: number) {
  const stream = new AbortController();
  streams.push(stream);
  const r = await fetch(`${base}/api/events?a=${slot}`, { headers: { cookie }, signal: stream.signal });
  let rest = "";
  const text = new TextDecoder();
  for await (const chunk of r.body!) {
    rest += text.decode(chunk as Uint8Array, { stream: true });
    for (let i = rest.indexOf("\n\n"); i >= 0; i = rest.indexOf("\n\n")) {
      const [, name, data] = /^event: (\w+)\ndata: (.*)$/s.exec(rest.slice(0, i)) ?? [];
      rest = rest.slice(i + 2);
      if (name === "calls") calls = JSON.parse(data) as Call[];
      if (name === "callend") ends = JSON.parse(data) as End[];
      if (name === "accounts") accounts = (JSON.parse(data) as { accounts: typeof accounts }).accounts;
    }
  }
}

// The command `id` until the relay ends it, as followCmd
const outcome = (id: number, slot = relay.slot) =>
  until(`command ${id}`, async () => {
    const c = (await api("GET", `/api/cmd/${id}?a=${slot}`)).body as { status: string; result: { reason?: string } | null };
    return c.status === "pending" ? null : c;
  }, 40_000);
async function command(p: string, body: unknown = {}, slot = relay.slot) {
  const r = await api("POST", `${p}?a=${slot}`, body);
  expect(r.status, JSON.stringify(r.body)).toBe(200);
  return outcome(r.body.id as number, slot);
}

const account = (slot = relay.slot) => accounts.find((a) => a.slot === slot);
const joinable = () => account()?.callJoin === true;
const current = () => calls.find((c) => c.acc === relay.slot);
const phase = () => current()?.meeting?.phase;
const worker = (): FakeWorker => fake.workers.at(-1)!;
const ended = (since: number, end: string) => until(`the end ${end}`, () => ends.some((e) => e.since === since && e.end === end));
const status = (r = relay) => JSON.parse(fs.readFileSync(path.join(r.state, "status.json"), "utf8")) as { state: string; busy: boolean; engine: string };
const relayRows = (sql: string) => {
  const db = new Database(path.join(relay.state, "relay.db"), { readonly: true });
  try {
    return db.prepare(sql).all() as Record<string, unknown>[];
  } finally {
    db.close();
  }
};
const cookiesOf = (r: { headers: Headers }) => r.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");

// The page of the app on the sound socket of its account
async function appSound(slot = relay.slot) {
  const ws = new WebSocket(`${base.replace("http", "ws")}${CALL_AUDIO_PATH}?a=${slot}`, { headers: { cookie, origin: base } });
  const texts: string[] = [];
  const frames: Buffer[] = [];
  ws.on("message", (d: Buffer, binary: boolean) => void (binary ? frames.push(d) : texts.push(d.toString())));
  await new Promise((resolve, reject) => ws.once("open", resolve).once("error", reject));
  return { ws, texts, frames };
}

// Join with the link, as the page does; the join as the worker got it
async function join(): Promise<Record<string, unknown>> {
  await until("Join offered", joinable, 40_000);
  const r = await command("/api/call/join-link", { link: LINK });
  expect(r.status, JSON.stringify(r)).toBe("done");
  await until("joining", () => phase() === "joining");
  return worker().got.findLast((m) => m.op === "join")!;
}

// A relay of its own folder: dist/relay.cjs, calling/ beside it, the two files in its state, the packages of this checkout
async function startRelay(name: string, script: (app: string, state: string) => Promise<void>): Promise<Relay> {
  const app = path.join(root, name);
  const state = path.join(app, "state");
  fs.mkdirSync(path.join(app, "dist"), { recursive: true });
  fs.mkdirSync(state);
  await build(bundleOptions("relay", path.join(app, "dist", "relay.cjs")));
  fs.symlinkSync(path.join(APP, "node_modules"), path.join(app, "node_modules"));
  await script(app, state);
  const added = await api("POST", "/api/accounts", { relay: true });
  expect(added.status, JSON.stringify(added.body)).toBe(200);
  fs.writeFileSync(path.join(state, "token"), "r".repeat(32));
  fs.writeFileSync(path.join(state, "light-token.json"), JSON.stringify({ clientId: "fixture", refreshToken: "fixture", tenantId: TENANT, region: "emea", expiresOn: Date.now() / 1000 + 86_400 }));
  const spare = http.createServer();
  const port = await listen(spare);
  await new Promise((r) => spare.close(r));
  const p = processOf(process.execPath, ["--require", preload, path.join(app, "dist", "relay.cjs")], {
    RELAY_APP_DIR: APP, STATE_DIR: state, RELAY_PORT: String(port), HOST_LABEL: "office-pc", RELAY_ENGINE: "node", RELAY_MAIL: "0",
    SERVER_URL: base, SERVER_TOKEN: added.body.token as string, BROWSER_CHANNEL: "chromium", PLAYWRIGHT_BROWSERS_PATH: state, SECRET_OF_THE_RELAY: "not for the worker",
  });
  const r = { slot: added.body.slot as number, token: added.body.token as string, state, ...p };
  relays.push(r);
  void follow(r.slot).catch(() => undefined);
  await until("Teams connected", () => fs.existsSync(path.join(state, "status.json")) && status(r).state === "connected", 40_000);
  return r;
}

beforeAll(async () => {
  if (!BIN) return;
  root = fs.realpathSync(tempDir("teamsrelay-calls-"));
  teams = http.createServer(async (req, res) => {
    let body = "";
    for await (const c of req) body += c;
    const url = new URL(String(req.headers["x-url"]));
    asked.push({ method: req.method ?? "", url: url.href, body });
    const [code, answer] = answerOf(req.method ?? "", url);
    res.writeHead(code, { "content-type": "application/json" }).end(JSON.stringify(answer));
  });
  trouter = serveTrouter(teams);
  preload = path.join(root, "teams.cjs");
  fs.writeFileSync(preload, PRELOAD(await listen(teams)));

  const spare = http.createServer();
  const port = await listen(spare);
  await new Promise((r) => spare.close(r));
  base = `http://127.0.0.1:${port}`;
  fs.mkdirSync(path.join(root, "data"));
  fs.mkdirSync(path.join(root, "ui"));
  web = processOf(BIN, [], { APP_DB: path.join(root, "data", "app.db"), APP_URL: base, PORT: String(port), HOSTNAME: "127.0.0.1", BETTER_AUTH_SECRET: "s".repeat(40), ADMIN_EMAIL: "anna@contoso.example", ADMIN_PASSWORD: "a-password-of-the-test", UI_DIR: path.join(root, "ui"), CONTROL_SOCKET: path.join(root, "none.sock") }).process;
  await until("the web app", () => fetch(`${base}/healthz`).then((r) => r.ok, () => false));
  cookie = "";
  const signIn = await api("POST", "/api/auth/sign-in/email", { email: "anna@contoso.example", password: "a-password-of-the-test" });
  expect(signIn.status).toBe(200);
  cookie = cookiesOf(signIn);
}, 120_000);

afterAll(async () => {
  for (const s of streams) s.abort();
  for (const r of relays) if (r.process.exitCode === null && r.process.signalCode === null) r.process.kill("SIGKILL");
  web?.kill("SIGKILL");
  for (const w of fake?.workers ?? []) if (!w.gone) w.tell({ crash: true });
  fake?.close();
  trouter?.close();
  teams?.closeAllConnections();
  teams?.close();
  if (process.env.RELAY_LOG) fs.writeFileSync(process.env.RELAY_LOG, output.join("\n"));
});

describe.skipIf(!BIN)("a relay without a browser, joined to the web app", () => {
  beforeAll(async () => {
    // a registration a worker that died left behind
    relay = await startRelay("relay", async (app, state) => {
      fake = await fakeWorkers(path.join(app, "calling", "calling-live-host.mjs"), state);
      fs.mkdirSync(callingFolder(state), { recursive: true });
      for (const f of ["cmd-trouter.js", "calling-pluginless.js"]) fs.writeFileSync(path.join(callingFolder(state), f), "");
      fs.writeFileSync(path.join(state, "owned-registration.json"), JSON.stringify({ endpoint: ORGANIZER, registrar: REGISTRAR }));
    });
  }, 90_000);

  it("has calls once its worker is ready, and meetings once the worker says it joins them", async () => {
    expect(relay.lines).toContain("calling: calls on");
    await until("the worker", () => fake.workers.length === 1);
    expect(asked.filter((a) => a.method === "DELETE").map((a) => a.url)).toEqual([`${REGISTRAR}/${ORGANIZER}`]);
    // nothing of the relay but what it needs
    expect(Object.keys(worker().up.env).filter((k) => !/^(NODE_CHANNEL|_$|PWD$|SHLVL$)/.test(k)).sort()).toEqual(["CALLING_NAME", "CALLING_OID", "CALL_AUDIO_INTERNAL", "CALL_AUDIO_TOKEN_FILE", "CALL_AUDIO_URL", "HOST_BUNDLES", "HOST_STATE", "WRTC_DIR"]);
    expect(JSON.stringify(worker().up)).not.toContain(relay.token);
    await until("the account", () => account());
    expect(account()).toMatchObject({ callAudio: false, callJoin: false });
    // the worker of today: calls only
    worker().ready([]);
    await until("calls in the app", () => account()?.callAudio);
    await sleep(1_500);
    expect(joinable()).toBe(false);
    expect((await api("POST", `/api/call/join-link?a=${relay.slot}`, { link: LINK })).body.detail).toBe("This account cannot join meetings.");
    worker().ready();
    await until("Join offered", joinable);
    expect(status()).toMatchObject({ engine: "node", busy: false });
  }, 60_000);

  it("rings, answers with the sound in the app both ways, mutes and hangs up", async () => {
    worker().tell({ set: { caller: `8:orgid:${ANNA}`, since: 1_790_000_000_000, ringing: true, active: false, ended: false, answered: false, muted: false } });
    const ringing = await until("the call in the app", () => calls.find((c) => !c.active));
    expect(ringing).toMatchObject({ caller: "Anna Rossi", since: 1_790_000_000_000 });
    await until("busy", () => status().busy);
    const app = await appSound();
    expect((await command("/api/call/answer", { since: ringing.since, audio: true })).status).toBe("done");
    await until("in progress", () => current()?.active && !current()?.meeting);
    // the token of the relay opened the socket of its account
    await until("the sound", () => app.frames.length);
    expect(worker().audio[0]).toBe("open");
    expect(app.frames[0].toString("hex")).toBe("0100070707");
    expect(app.texts).toEqual(expect.arrayContaining(["AUDIO_STARTED", "CAPTURE_DEMAND microphone 1"]));
    app.ws.send(Buffer.from([2, 9, 9]));
    await until("the microphone of the app", () => worker().audio.includes("mic 020909"));
    expect((await command("/api/call/mute", { on: true })).status).toBe("done");
    await until("muted", () => current()?.muted === true);
    expect((await api("POST", `/api/call/join-link?a=${relay.slot}`, { link: LINK })).status).toBe(409);
    expect((await command("/api/call/hangup")).status).toBe("done");
    await until("over", () => !calls.length);
    expect(relayRows("SELECT caller, since FROM calls")).toEqual([{ caller: "Anna Rossi", since: 1_790_000_000_000 }]);
    await until("free again", () => !status().busy);
    app.ws.close();
  }, 60_000);

  it("places a call to the person of a 1:1 chat", async () => {
    expect((await command("/api/call/start", { name: "Anna Rossi", audio: true })).status).toBe("done");
    expect(worker().got.findLast((m) => m.op === "call")).toMatchObject({ thread: "19:anna@unq.gbl.spaces", peer: `8:orgid:${ANNA}`, name: "Anna Rossi" });
    await until("in progress", () => current()?.caller === "Anna Rossi" && current()?.active);
    expect((await command("/api/call/hangup")).status).toBe("done");
    await until("over", () => !calls.length);
  }, 60_000);

  it("joins by a link, muted, through the lobby; shows who is there and a mute of the organizer; leaves", async () => {
    const got = await join();
    expect(got).toMatchObject({ via: "link", target: { code: "123456789012", passcode: PASSCODE } });
    expect(current()).toMatchObject({ caller: "Teams meeting", muted: true });
    worker().tell({ set: { meeting: { phase: "lobby" } } });
    await until("the lobby", () => phase() === "lobby");
    const people = [{ name: "Anna Rossi", muted: false, lobby: false }, { name: "Test User", muted: true, lobby: false }];
    worker().tell({ set: { answered: true, meeting: { phase: "in", count: 2, waiting: 1, people } } });
    await until("in the meeting", () => phase() === "in");
    expect(current()?.meeting).toMatchObject({ count: 2, waiting: 1, people });
    expect(status().busy).toBe(true);
    expect((await command("/api/call/mute", { on: false })).status).toBe("done");
    await until("unmuted", () => current()?.muted === false);
    worker().tell({ set: { muted: true } });
    await until("muted by the organizer", () => current()?.muted === true);
    const { since } = current()!;
    const t0 = Date.now();
    expect((await command("/api/call/hangup")).status).toBe("done");
    expect(Date.now() - t0).toBeLessThan(3_000);
    await ended(since, "left");
    await until("no call", () => !calls.length);
  }, 60_000);

  it("joins the meeting of a chat once Teams says it is on", async () => {
    const look = async () => (await api("POST", `/api/meeting?a=${relay.slot}`, { name: "Weekly sync" })).body as { live: boolean; ok: boolean; obs: string };
    await look();
    await until("the chat read", () => asked.some((a) => decodeURIComponent(a.url).includes(`/conversations/${THREAD}?`)));
    expect(await look()).toMatchObject({ live: false, ok: false });
    liveMeeting = true;
    // the app asks every 30 s, and an observation that old is made again
    const seen = await until("the meeting on", async () => ((n) => (n.ok ? n : null))(await look()), 45_000);
    expect((await command("/api/call/join", { name: "Weekly sync", obs: seen.obs })).status).toBe("done");
    expect(worker().got.findLast((m) => m.op === "join")).toMatchObject({ via: "chat", name: "Weekly sync", expect: THREAD, target: { thread: THREAD, tenant: TENANT, organizer: ORGANIZER } });
    await until("joining", () => current()?.caller === "Weekly sync" && phase() === "joining");
    worker().tell({ over: "removed" });
    await until("removed", () => ends.some((e) => e.caller === "Weekly sync" && e.end === "removed"));
    await until("no call", () => !calls.length);
  }, 90_000);

  it.each(["denied", "ended", "not-found", "media"])("tells how a meeting ended: %s", async (end) => {
    await join();
    const { since } = current()!;
    worker().tell({ over: end });
    await ended(since, end);
    await until("no call", () => !calls.length);
  }, 60_000);

  it("says why the worker did not join, and gives it a fresh token when it asks", async () => {
    await until("Join offered", joinable);
    worker().tell({ refuse: "bad target" });
    await sleep(200);
    expect(await command("/api/call/join-link", { link: LINK })).toMatchObject({ status: "failed", result: { reason: "bad-link" } });
    const before = asked.filter((a) => a.url.endsWith("/authz")).length;
    worker().tell({ say: { refreshToken: true } });
    await until("the token", () => worker().got.some((m) => m.tokenUpdated));
    expect(asked.filter((a) => a.url.endsWith("/authz")).length).toBe(before + 1);
  }, 60_000);

  it("runs no answer and no join asked while the computer slept", async () => {
    const db = new Database(path.join(root, "data", String(relay.slot), "messages.db"));
    const put = (type: string, arg2: object) => Number(db.prepare("INSERT INTO commands(ts, type, arg1, arg2) VALUES(?, ?, '', ?)").run(Math.floor(Date.now() / 1000) - 40, type, JSON.stringify(arg2)).lastInsertRowid);
    const [join, answer] = [put("joinlink", { input: "x" }), put("answer", { since: 5 })];
    db.close();
    const before = worker().ops().length;
    expect(await outcome(join)).toMatchObject({ status: "failed", result: { reason: "expired" } });
    expect((await outcome(answer)).status).toBe("failed");
    expect(worker().ops().length).toBe(before);
  }, 60_000);

  it("shows a meeting as over when the worker crashes, hides Join, and joins again with the next worker", async () => {
    await join();
    const { since } = current()!;
    const n = fake.workers.length;
    worker().tell({ crash: true });
    await ended(since, "error");
    await until("no call", () => !calls.length);
    await until("Join gone", () => !joinable());
    expect(status().busy).toBe(false);
    await until("another worker", () => fake.workers.length > n, 30_000);
    worker().ready();
    await join();
    expect((await command("/api/call/hangup")).status).toBe("done");
    await until("no call", () => !calls.length);
  }, 90_000);

  it("ends a meeting for relay:login, and joins again after it", async () => {
    await join();
    worker().tell({ set: { answered: true, meeting: { phase: "in", count: 1 } } });
    await until("in the meeting", () => phase() === "in");
    const { since } = current()!;
    const [w, n] = [worker(), fake.workers.length];
    const release = await acquireLoginLock(path.join(relay.state, "relay.lock"), true);
    try {
      // the worker left the meeting before the sign-in got the profile
      expect(w.ending).toMatchObject({ why: "disconnect", call: { since, active: true } });
      expect(w.gone).toBe(true);
      await ended(since, "error");
      await until("no call", () => !calls.length, 5_000);
      await until("Join gone", () => !joinable());
      expect(status().busy).toBe(false);
      expect(fake.workers.length).toBe(n);
    } finally {
      release();
    }
    await until("another worker", () => fake.workers.length > n, 30_000);
    worker().ready();
    await join();
    expect((await command("/api/call/hangup")).status).toBe("done");
    await until("no call", () => !calls.length);
  }, 120_000);

  it("stops in a meeting: the worker leaves it, and the app hears at once that it is over", async () => {
    await join();
    const { since } = current()!;
    const w = worker();
    relay.process.kill("SIGTERM");
    await until("no call", () => !calls.length, 5_000);
    expect(ends.some((e) => e.since === since && e.end === "error")).toBe(true);
    expect(await relay.exited).toBe(0);
    expect(w.ending).toMatchObject({ why: "disconnect" });
    await until("the worker gone", () => w.gone);
  }, 60_000);

  it("keeps the link out of every file, database and log, on the server and on the computer", () => {
    expect(output.join("\n")).not.toMatch(new RegExp(`${PASSCODE}|123456789012`));
    const files = (dir: string): string[] => fs.readdirSync(dir, { withFileTypes: true }).flatMap((f) => (f.isDirectory() ? files(path.join(dir, f.name)) : f.isFile() ? [path.join(dir, f.name)] : []));
    const all = files(root);
    expect(all.length).toBeGreaterThan(10);
    for (const f of all) expect(fs.readFileSync(f).includes(PASSCODE), f).toBe(false);
    // it did go to the worker, more than once
    expect(fake.workers.flatMap((w) => w.got).filter((m) => m.op === "join" && m.via === "link").length).toBeGreaterThan(5);
    expect(asked.some((a) => (a.url + a.body).includes(PASSCODE))).toBe(false);
  });
});

// 20 ms frames of a tone, 48 kHz mono, and the loudest tone of some samples
const RATE = 48_000;
const toneAt = (hz: number, n: number, i: number) => Math.round(9_000 * Math.sin((2 * Math.PI * hz * (n * 960 + i)) / RATE));
function loudest(x: Int16Array): number {
  let best = 0;
  let most = -1;
  for (let hz = 200; hz <= 1_500; hz += 20) {
    let [a, b] = [0, 0];
    x.forEach((v, i) => ((a += v * Math.cos((2 * Math.PI * hz * i) / RATE)), (b += v * Math.sin((2 * Math.PI * hz * i) / RATE))));
    if (a * a + b * b > most) [best, most] = [hz, a * a + b * b];
  }
  return best;
}

describe.skipIf(!BIN || !FILES)("the worker of today, without Teams", () => {
  let own: Relay;
  beforeAll(async () => {
    own = await startRelay("today", async (app, state) => {
      copyCalling(path.join(app, "calling"));
      fs.cpSync(FILES, callingFolder(state), { recursive: true });
    });
  }, 90_000);

  it("starts, registers and gives the account its calls and meetings; its sound reaches the app with a call", async () => {
    await until("the worker ready", () => own.lines.some((l) => l.startsWith("calling: worker ready")), 60_000);
    expect(asked.some((a) => a.method === "POST" && a.url === REGISTRAR)).toBe(true);
    await until("calls in the app", () => account(own.slot)?.callAudio);
    await until("meetings in the app", () => account(own.slot)?.callJoin);
    // no Teams takes the call, but the stack dials it: the worker is on the socket of the app meanwhile, and hears it
    const app = await appSound(own.slot);
    expect((await command("/api/call/start", { name: "Anna Rossi", audio: true }, own.slot)).status).toBe("done");
    await until("the microphone asked for", () => app.texts.includes("AUDIO_STARTED") && app.texts.includes("CAPTURE_DEMAND microphone 1"));
    const mine = () => calls.find((c) => c.acc === own.slot);
    await until("the call in the app", () => mine()?.caller === "Anna Rossi" && mine()?.active);
    const codec = createRequire(import.meta.url)("opusscript");
    const opus = new codec(RATE, 1, codec.Application.VOIP);
    for (let n = 0; n < 10; n++) app.ws.send(Buffer.concat([Buffer.from([2]), opus.encode(Buffer.alloc(1920), 960)]));
    opus.delete();
    await sleep(300);
    // the stack may have given it up by itself
    if (mine()) await api("POST", `/api/call/hangup?a=${own.slot}`, {});
    await until("over", () => !mine());
    expect(own.lines.find((l) => l.startsWith("calling: call audio"))).toMatch(/ upPackets=10 /);
    await until("the microphone let go", () => app.texts.at(-1) === "CAPTURE_DEMAND microphone 0");
    app.ws.close();
  }, 90_000);

  it("ends with its channel: its registration goes, and the relay stops cleanly", async () => {
    const marker = path.join(own.state, "owned-registration.json");
    const { endpoint } = JSON.parse(fs.readFileSync(marker, "utf8")) as { endpoint: string };
    own.process.kill("SIGTERM");
    expect(await own.exited).toBe(0);
    expect(asked.some((a) => a.method === "DELETE" && a.url === `${REGISTRAR}/${endpoint}`)).toBe(true);
    expect(fs.existsSync(marker)).toBe(false);
    const receipt = JSON.parse(fs.readFileSync(path.join(own.state, "host-receipt.json"), "utf8")) as Record<string, unknown>;
    expect(receipt).toMatchObject({ cleanupDone: true, ownedRegistrationRemoved: true });
  }, 60_000);

  it("ends with its channel while it still registers", async () => {
    trouterAnswers = false;
    const state = path.join(root, "alone");
    fs.mkdirSync(state);
    fs.writeFileSync(path.join(state, "discovery.json"), JSON.stringify(answerOf("POST", new URL("https://teams.microsoft.com/api/authsvc/v1.0/authz"))[1]));
    const child = fork(path.join(root, "today", "calling", "calling-live-host.mjs"), ["--mode=serve"], {
      env: { HOST_STATE: state, HOST_BUNDLES: FILES, WRTC_DIR: APP } as unknown as NodeJS.ProcessEnv, execArgv: ["--require", preload], stdio: ["ignore", "ignore", "inherit", "ipc"],
    });
    const exited = new Promise<number | null>((r) => child.once("exit", (code) => r(code)));
    await until("its registration on the way", () => fs.existsSync(path.join(state, "owned-registration.json")));
    await sleep(500);
    child.disconnect();
    expect(await Promise.race([exited, sleep(15_000).then(() => "still there")])).toBe(0);
    expect(fs.existsSync(path.join(state, "owned-registration.json"))).toBe(false);
    trouterAnswers = true;
  }, 60_000);

  it("its bridge carries both ways of the sound over the socket of the web app, with the token of the relay only", async () => {
    // an account whose relay says that it carries the sound
    const added = await api("POST", "/api/accounts", { relay: true });
    const { slot, token } = added.body as { slot: number; token: string };
    await fetch(`${base}/api/relay/sync`, { method: "POST", headers: { authorization: `Bearer ${token}`, "content-type": "application/json" }, body: JSON.stringify({ host: "office-pc", now: Date.now(), state: { call_audio: "1" } }) });
    const url = `${base.replace("http", "ws")}${CALL_AUDIO_PATH}`;
    const refused = new WebSocket(url, { headers: { Authorization: `Bearer ${"x".repeat(43)}` } });
    expect(await new Promise((r) => refused.once("unexpected-response", (_, res) => r(res.statusCode)).on("error", () => undefined))).toBe(403);

    const codec = createRequire(import.meta.url)("opusscript");
    const socket = new WebSocket(url, { headers: { Authorization: `Bearer ${token}` } });
    const bridge = new CallingAudioBridge({ codec, send: (v: string | Buffer) => socket.send(v) });
    socket.on("message", (d: Buffer, binary: boolean) => binary && bridge.receive(d));
    await new Promise((resolve, reject) => socket.once("open", resolve).once("error", reject));
    const app = await appSound(slot);
    bridge.start();
    await until("the microphone asked for", () => app.texts.includes("CAPTURE_DEMAND microphone 1"));
    const opus = new codec(RATE, 1, codec.Application.VOIP);
    const pcm = (hz: number, n: number) => Int16Array.from({ length: 960 }, (_, i) => toneAt(hz, n, i));
    for (let n = 0; n < 25; n++) {
      app.ws.send(Buffer.concat([Buffer.from([2]), opus.encode(Buffer.from(pcm(440, n).buffer), 960)]));
      bridge.speaker({ samples: pcm(660, n), sampleRate: RATE, channelCount: 1, numberOfFrames: 960 });
    }
    await until("both ways", () => bridge.stats.up === 25 && app.frames.length === 25);
    const mic = new Int16Array(480 * 40);
    for (let n = 0; n < 40; n++) mic.set(bridge.microphone(), n * 480);
    expect(loudest(mic.subarray(4_800))).toBe(440);
    const heard = app.frames.map((f) => (expect(f.subarray(0, 2).toString("hex")).toBe("0100"), opus.decode(f.subarray(2)) as Buffer));
    const down = Buffer.concat(heard);
    expect(loudest(new Int16Array(down.buffer.slice(down.byteOffset, down.byteOffset + down.length)).subarray(4_800))).toBe(660);
    expect(bridge.stats).toMatchObject({ up: 25, down: 25, invalid: 0 });
    bridge.close();
    await until("the microphone let go", () => app.texts.at(-1) === "CAPTURE_DEMAND microphone 0");
    opus.delete();
    socket.close();
    app.ws.close();
  }, 60_000);
});
