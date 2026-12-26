// Files of any size through a relay, end to end and offline, each part in a process of its own: the real web app
// (webapp-rs, TEAMSRELAY_WEB: its binary), the real relay (dist/relay.cjs with RELAY_ENGINE=node), a connection between
// them of a limited speed that is cut on the way, and here Microsoft, played by test/fake-microsoft.ts, and the worker of the
// calls (test/fake-worker.ts), whose calls go on while the files move. Skipped without the binary:
//   (cd webapp-rs && cargo build --bin teamsrelay-web) && npm run build:relay
//   TEAMSRELAY_WEB=$PWD/webapp-rs/target/debug/teamsrelay-web npx vitest run test/local/relay-files-e2e.test.ts
import { spawn, type ChildProcess } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net, { type AddressInfo } from "node:net";
import path from "node:path";
import Database from "better-sqlite3";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { callingFolder } from "@/local/calling-files";
import { acquireLoginLock } from "@/local/lock";
import { markControl } from "@/local/sign-in";
import { CHAT, CHAT2, FakeMicrosoft, lightToken, OTHER, SHARED } from "../fake-microsoft";
import { fakeWorkers } from "../fake-worker";
import { tempDir } from "../helpers";

const APP = path.resolve(__dirname, "../..");
const BIN = process.env.TEAMSRELAY_WEB ?? "";
const SIZE = Number(process.env.FILE_MB ?? 300) * 1_000_000;
// the connection is cut once each way after this much
const CUT = 80_000_000;
const MEMORY = 120_000_000;
const PIECE = 1 << 20;
// bytes a ms each way of a connection to the server
const SPEED = 40_000;
// what an answer, a hang-up or the state of a call may take while a file moves
const AT_ONCE = 4_000;

// The same bytes at every place of a file, made as they are read
const block = Buffer.from(Array.from({ length: PIECE }, (_, i) => (i * 31 + (i >> 8)) % 251));
function* content(from: number, to: number) {
  for (let at = from; at < to; ) {
    const start = at % PIECE;
    const piece = block.subarray(start, Math.min(PIECE, start + to - at));
    yield piece;
    at += piece.length;
  }
}
const streamed = (size: number) =>
  (async function* () {
    yield* content(0, size);
  })() as unknown as BodyInit;
const hashOf = (size: number) => {
  const h = createHash("sha256");
  for (const p of content(0, size)) h.update(p);
  return h.digest("hex");
};

type Command = { status: string; result: { f?: string; reason?: string } | null; progress?: number };

describe.skipIf(!BIN)("a file larger than a relay ever took", () => {
  const ms = new FakeMicrosoft();
  const cuts = { down: 0, up: 0 };
  let dir: string;
  let web: ChildProcess;
  let relay: ChildProcess;
  let base: string;
  let cookie: string;
  let slot: number;
  let log = "";
  let fake: Awaited<ReturnType<typeof fakeWorkers>>;
  const closing: { close(): unknown }[] = [];
  const state = () => path.join(dir, "state");
  const signIn = (o: object = {}) => fs.writeFileSync(path.join(state(), "light-token.json"), JSON.stringify(lightToken(o)));

  const app = async (method: string, p: string, body?: unknown, o: RequestInit = {}) => {
    const r = await fetch(base + p, {
      method,
      headers: { Origin: base, Cookie: cookie ?? "", ...(body !== undefined && { "Content-Type": "application/json" }), ...(o.headers as Record<string, string>) },
      body: body === undefined ? undefined : JSON.stringify(body),
      ...("body" in o && { body: o.body, duplex: "half" }),
    } as RequestInit);
    return r;
  };
  const json = async <T>(r: Response, status = 200): Promise<T> => {
    const text = await r.text();
    expect(r.status, text).toBe(status);
    return JSON.parse(text) as T;
  };
  const until = async <T>(what: string, check: () => Promise<T | null | undefined | false>, timeout = 60_000): Promise<T> => {
    for (const end = Date.now() + timeout; ; await new Promise((r) => setTimeout(r, 100))) {
      const v = await check();
      if (v) return v;
      if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    }
  };
  // a command to its end, with every percentage the app saw
  const follow = async (id: number) => {
    const seen: number[] = [];
    const end = await until("the end of the command", async () => {
      const c = await json<Command>(await app("GET", `/api/cmd/${id}?a=${slot}`));
      if (c.progress !== undefined && c.progress !== seen.at(-1)) seen.push(c.progress);
      return c.status !== "pending" && c;
    }, 280_000);
    return { ...end, seen };
  };
  const noFiles = async () => (await json<{ accounts: { noFiles: string }[] }>(await app("GET", "/api/accounts"))).accounts[0].noFiles;
  const status = (field: string, pid: number) => Number(new RegExp(`${field}:\\s+(\\d+)`).exec(fs.readFileSync(`/proc/${pid}/status`, "utf8"))![1]) * 1024;
  // how much more memory each process takes at its peak while `work` runs
  const memory = async <T>(work: () => Promise<T>) => {
    const pids = [relay.pid!, web.pid!];
    const before = pids.map((p) => (fs.writeFileSync(`/proc/${p}/clear_refs`, "5"), status("VmRSS", p)));
    const out = await work();
    const [pc, server] = pids.map((p, i) => status("VmHWM", p) - before[i]);
    process.stdout.write(`peak memory up: relay ${Math.round(pc / 1e6)} MB, web app ${Math.round(server / 1e6)} MB, for a file of ${SIZE / 1e6} MB\n`);
    expect(pc).toBeLessThan(MEMORY);
    expect(server).toBeLessThan(MEMORY);
    return out;
  };

  beforeAll(async () => {
    dir = tempDir("relay-files-");
    const freePort = async () => {
      const free = net.createServer().listen(0, "127.0.0.1");
      await new Promise((r) => free.once("listening", r));
      const { port } = free.address() as AddressInfo;
      await new Promise((r) => free.close(r));
      return port;
    };
    const port = await freePort();
    base = `http://127.0.0.1:${port}`;
    const env = {
      APP_DB: path.join(dir, "data", "app.db"), PORT: String(port), HOSTNAME: "127.0.0.1", APP_URL: base, BETTER_AUTH_SECRET: "s".repeat(40),
      ADMIN_EMAIL: "owner@contoso.example", ADMIN_PASSWORD: "a password of the test", MCP_TOKEN: "t".repeat(40), CONTROL_SOCKET: path.join(dir, "none.sock"),
      // far less than the file: an attachment asked for does not count
      RELAY_QUOTA_MB: "20",
    };
    fs.mkdirSync(path.join(dir, "data"));
    web = spawn(BIN, [], { env: env as unknown as NodeJS.ProcessEnv, stdio: ["ignore", "inherit", "inherit"] });
    await until("the web app", () => fetch(`${base}/healthz`).then((r) => r.ok, () => false));
    const signedIn = await app("POST", "/api/auth/sign-in/email", { email: env.ADMIN_EMAIL, password: env.ADMIN_PASSWORD });
    cookie = signedIn.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
    const account = await json<{ slot: number; token: string }>(await app("POST", "/api/accounts", { relay: true }));
    slot = account.slot;

    // the way to the server, cut once each way
    const proxy = net.createServer((c) => {
      const s = net.connect(port, "127.0.0.1");
      const watch = (way: "down" | "up") => {
        let n = 0;
        return (b: Buffer) => {
          n += b.length;
          if (n < CUT || cuts[way]) return;
          cuts[way]++;
          c.destroy();
          s.destroy();
        };
      };
      s.on("data", watch("down")).on("error", () => c.destroy());
      c.on("data", watch("up")).on("error", () => s.destroy());
      const paced = (from: net.Socket, to: net.Socket) => {
        from.on("data", (b: Buffer) => {
          to.write(b);
          from.pause();
          setTimeout(() => from.resume(), b.length / SPEED);
        });
        from.on("end", () => to.end());
      };
      paced(c, s);
      paced(s, c);
    }).listen(0, "127.0.0.1");
    // Microsoft, for the relay: whatever it asks that is not on this computer comes here, with its address in a header
    const microsoft = http.createServer(async (req, res) => {
      const body: Buffer[] = [];
      for await (const b of req) body.push(b as Buffer);
      const { "x-url": url, ...headers } = req.headers as Record<string, string>;
      const r = await ms.fetch(url, { method: req.method, headers, body: Buffer.concat(body) }).catch(() => null);
      if (!r) return void res.destroy();
      res.writeHead(r.status, Object.fromEntries(r.headers));
      res.end(Buffer.from(await r.arrayBuffer()));
    }).listen(0, "127.0.0.1");
    closing.push(proxy, microsoft);
    await Promise.all([proxy, microsoft].map((x) => new Promise((r) => (x.listening ? r(0) : x.once("listening", r)))));
    ms.shared = { size: SIZE, read: (from, to) => Buffer.concat([...content(from, to)]), version: '"1"' };

    // the relay in a folder of its own, as on a PC, its worker played by the test
    const pc = path.join(dir, "app");
    fs.mkdirSync(path.join(pc, "dist"), { recursive: true });
    fs.copyFileSync(path.join(APP, "dist", "relay.cjs"), path.join(pc, "dist", "relay.cjs"));
    fs.symlinkSync(path.join(APP, "node_modules"), path.join(pc, "node_modules"));
    fake = await fakeWorkers(path.join(pc, "calling", "calling-live-host.mjs"), state());
    fs.mkdirSync(callingFolder(state()), { recursive: true });
    for (const f of ["cmd-trouter.js", "calling-pluginless.js"]) fs.writeFileSync(path.join(callingFolder(state()), f), "");
    fs.writeFileSync(path.join(state(), "token"), "t".repeat(32));
    // the token file of an earlier version, which says nothing of Defender for Cloud Apps
    signIn({ mcas: undefined });
    const preload = path.join(dir, "microsoft.cjs");
    fs.writeFileSync(preload, `
      const real = globalThis.fetch;
      globalThis.fetch = (url, init = {}) => {
        const headers = new Headers(init.headers);
        headers.set("x-url", String(url));
        const body = init.body instanceof URLSearchParams ? init.body.toString() : init.body;
        return real("http://127.0.0.1:${(microsoft.address() as AddressInfo).port}/", { ...init, headers, body });
      };
    `);
    relay = spawn(process.execPath, ["--require", preload, path.join(pc, "dist", "relay.cjs")], {
      cwd: dir,
      env: {
        PATH: process.env.PATH, HOME: dir, RELAY_APP_DIR: APP, STATE_DIR: state(), RELAY_PORT: String(await freePort()), RELAY_ENGINE: "node", HOST_LABEL: "test-pc", RELAY_MAIL: "0",
        SERVER_URL: `http://127.0.0.1:${(proxy.address() as AddressInfo).port}`, SERVER_TOKEN: account.token, BROWSER_CHANNEL: "chromium", PLAYWRIGHT_BROWSERS_PATH: dir,
      } as unknown as NodeJS.ProcessEnv,
      stdio: ["ignore", "pipe", "pipe", "ipc"],
    });
    for (const out of [relay.stdout!, relay.stderr!]) out.on("data", (d: Buffer) => (log += d.toString()));
    await until("the chats of the account on the server", async () => (await json<{ name: string }[]>(await app("GET", `/api/chats?a=${slot}`))).some((c) => c.name === CHAT));
  }, 120_000);

  afterAll(async () => {
    if (relay && relay.exitCode === null) {
      const gone = new Promise((r) => relay.once("exit", r));
      relay.send("shutdown");
      await gone;
    }
    web?.kill();
    for (const c of closing) c.close();
    fake?.close();
    if (dir) fs.rmSync(dir, { recursive: true, force: true });
    // no token, address of a file or text of a message in the log
    expect(log).not.toMatch(/secret|tempauth|sharepoint|Bearer|meanwhile|large\.bin/);
  });

  const onServer = (key: string) => {
    const db = new Database(path.join(dir, "data", String(slot), "messages.db"), { readonly: true });
    try {
      return JSON.parse((db.prepare("SELECT v FROM state WHERE k=?").pluck().get(key) as string) || "{}") as { since?: number; ringing?: boolean; active?: boolean };
    } finally {
      db.close();
    }
  };
  let ready = 0;
  // Somebody calls: it rings in the app, is answered and hung up there, each at once
  const aCall = async () => {
    const worker = await until("the worker", async () => fake.workers.at(-1), 20_000);
    if (ready < fake.workers.length) worker.ready([]);
    ready = fake.workers.length;
    await until("calls in the app", async () => (await json<{ accounts: { callAudio: boolean }[] }>(await app("GET", "/api/accounts"))).accounts[0].callAudio);
    const since = Date.now();
    const took: Record<string, number> = {};
    const timed = async (what: string, step: () => Promise<unknown>) => {
      const from = Date.now();
      await step();
      took[what] = Date.now() - from;
    };
    const command = async (p: string, body: object) => {
      const { id } = await json<{ id: number }>(await app("POST", `/api/call/${p}?a=${slot}`, body));
      expect((await follow(id)).status, p).toBe("done");
    };
    await timed("rings", async () => {
      worker.tell({ set: { caller: `8:orgid:${OTHER}`, since, ringing: true, active: false, ended: false, answered: false, muted: false } });
      await until("the ring", async () => onServer("call").since === since && onServer("call").ringing);
    });
    await timed("answer", () => command("answer", { since }));
    await timed("in progress", () => until("the call", async () => onServer("in_call").active));
    await timed("hang-up", () => command("hangup", {}));
    await timed("over", () => until("its end", async () => !onServer("in_call").active));
    process.stdout.write(`call while a file moves, ms: ${JSON.stringify(took)}\n`);
    for (const [what, ms] of Object.entries(took)) expect(ms, what).toBeLessThan(AT_ONCE);
  };
  const progress = async (id: number) => (await json<Command>(await app("GET", `/api/cmd/${id}?a=${slot}`))).progress ?? 0;

  const staged = () => fs.readdirSync(path.join(dir, "data", String(slot), "uploads"));
  const onThePc = () => ["uploads", "files"].flatMap((d) => (fs.existsSync(path.join(dir, "state", d)) ? fs.readdirSync(path.join(dir, "state", d)) : []));

  it("is refused with a clear sentence until the relay knows that nothing controls the session, and the page knows", async () => {
    await until("why not", async () => /^The relay of this account does not know yet whether the tenant controls the session/.test(await noFiles()));
    const refused = await app("PUT", `/api/sendfile/file?a=${slot}`, undefined, { body: Buffer.from("x") });
    expect((await json<{ detail: string }>(refused, 409)).detail).toBe(await noFiles());
    signIn();
    await until("the capability", async () => (await noFiles()) === "");
  });

  it("goes from the app to a chat through a cut connection and a relay:login, in flat memory, with the rest of the relay going on", async () => {
    // slow enough for the app to see it move
    ms.hook = async (s) => (s.kind === "range" && (await new Promise((r) => setTimeout(r, 100))), null);
    const { file } = await json<{ file: string }>(await app("PUT", `/api/sendfile/file?a=${slot}`, undefined, { body: streamed(SIZE) }));
    const end = await memory(async () => {
      const { id } = await json<{ id: number }>(await app("POST", `/api/sendfile?a=${slot}`, { name: CHAT, text: "large", file, filename: "large.bin" }));
      const first = await until("the file on its way", async () => (await json<Command>(await app("GET", `/api/cmd/${id}?a=${slot}`))).progress);
      // from the server to this computer
      await aCall();
      expect(await progress(id)).toBeLessThan(50);
      await until("the file on its way to OneDrive", async () => (await progress(id)) > 50);
      await aCall();
      const text = await json<{ id: number }>(await app("POST", `/api/send?a=${slot}`, { name: CHAT2, text: "meanwhile" }));
      expect((await follow(text.id)).status).toBe("done");
      expect((await json<Command>(await app("GET", `/api/cmd/${id}?a=${slot}`))).status, "the file is still on its way").toBe("pending");
      // relay:login: the engine stops and leaves the profile, for a while, and another one starts
      const release = await acquireLoginLock(path.join(state(), "relay.lock"), true);
      const before = ms.sessions.size && [...ms.sessions.values()][0].at;
      await new Promise((r) => setTimeout(r, 2000));
      if (ms.sessions.size) expect([...ms.sessions.values()][0].at, "it goes on meanwhile").toBeGreaterThan(before);
      release();
      const last = await follow(id);
      return { ...last, seen: [first, ...last.seen] };
    });
    expect([end.status, end.result]).toEqual(["done", null]);
    expect(ms.items).toMatchObject([{ name: "large.bin", size: SIZE, sha256: hashOf(SIZE) }]);
    expect(ms.links.get(ms.posted()[0].objectUrl)!.people).toEqual([OTHER]);
    expect([cuts.down, ms.posts.map((p) => p.body.content)]).toEqual([1, [expect.stringContaining("meanwhile"), "<p>large</p>"]]);
    expect([end.seen.some((p) => p > 0 && p < 50), end.seen.some((p) => p > 50 && p < 100)]).toEqual([true, true]);
    expect(log).toContain("sign-in asked: engine stopped");
    await until("the staged upload gone", async () => !staged().length);
    expect(onThePc()).toEqual([]);
  }, 300_000);

  it("comes from SharePoint to the app through a connection that is cut, in flat memory, past the room of the relay", async () => {
    const end = await memory(async () => {
      const { id } = await json<{ id: number }>(await app("POST", `/api/download?a=${slot}`, { url: SHARED, name: "large.bin" }));
      // from this computer to the server
      await until("the file on its way to the server", async () => (await progress(id)) > 50);
      await aCall();
      const moving = await progress(id);
      expect([moving > 50, moving < 100]).toEqual([true, true]);
      return follow(id);
    });
    expect([end.status, cuts.up]).toEqual(["done", 1]);
    const r = await app("GET", `/files/${end.result!.f}?a=${slot}&name=large.bin`);
    const h = createHash("sha256");
    for await (const chunk of r.body as unknown as AsyncIterable<Uint8Array>) h.update(chunk);
    expect(h.digest("hex")).toBe(hashOf(SIZE));
    expect(onThePc()).toEqual([]);
  }, 300_000);

  // through an upload link of the MCP
  const put = async (status = 200) => {
    const call = Buffer.from(JSON.stringify({ account: slot, chat: CHAT, name: "mcp.bin", text: "" })).toString("base64url");
    return json<{ isError?: boolean; content: { text: string }[]; structuredContent?: { status: string }; detail?: string }>(
      await fetch(`${base}/api/everflow/file`, { method: "PUT", headers: { Authorization: `Bearer ${"t".repeat(40)}`, "X-Call": call }, body: Buffer.concat([...content(0, 5_000_000)]) }),
      status,
    );
  };

  it("goes through an upload link of the MCP too, and is refused there with its reason once Microsoft says no", async () => {
    expect((await put()).structuredContent?.status).toBe("done");
    expect(ms.items.at(-1)).toMatchObject({ name: "mcp.bin", sha256: hashOf(5_000_000) });
    ms.hook = (s) => (s.kind === "drive" ? new Response("{}", { status: 403 }) : null);
    expect((await put()).content[0].text).toBe("files-policy: A policy of the tenant refuses file access for this account.");
    await until("the capability gone", async () => (await noFiles()) === "A policy of the tenant refuses file access for this account.");
    await until("the staged upload gone", async () => !staged().length);
  }, 60_000);

  it("is refused once a sign-in met Defender for Cloud Apps, both ways, and nothing more is asked of Microsoft for it", async () => {
    ms.hook = () => null;
    markControl(state(), true);
    const why = "The tenant controls the session with Defender for Cloud Apps, so files cannot be sent.";
    await until("the capability gone", async () => (await noFiles()) === why);
    const asked = () => ms.seen.filter((s) => s.url.startsWith("https://graph.microsoft.com/") || s.kind === "bytes").length;
    const before = asked();
    expect(await put(409)).toEqual({ detail: `files-mcas: ${why}` });
    expect((await json<{ detail: string }>(await app("PUT", `/api/sendfile/file?a=${slot}`, undefined, { body: Buffer.from("x") }), 409)).detail).toBe(why);
    const { id } = await json<{ id: number }>(await app("POST", `/api/download?a=${slot}`, { url: SHARED, name: "other.pdf" }));
    expect((await follow(id)).result).toEqual({ error: "The tenant controls the session with Defender for Cloud Apps, so files cannot be downloaded here: open it in Teams." });
    expect([asked(), onThePc()]).toEqual([before, []]);
  }, 60_000);
});
