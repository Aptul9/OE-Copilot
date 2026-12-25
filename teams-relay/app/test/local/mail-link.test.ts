// The mail of the relay for the server (src/local/mail-link.ts, mail-rules.ts), with a fake socket and a fake Outlook:
// what is not mail of the signed-in mailbox never reaches Outlook, and neither the token nor the address of an upload
// ever reaches the server or the log.
import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { LinkSocket } from "@/local/link-socket";
import { MailLink, type MailState } from "@/local/mail-link";
import { allowed, MAX_BODY, readRequest } from "@/local/mail-rules";
import { SignInRefused } from "@/local/sign-in";

const TOKEN = "eyJ.secret-token.sig";
const settle = (ms = 30) => new Promise((r) => setTimeout(r, ms));

class FakeSocket implements LinkSocket {
  readyState = 0;
  bufferedAmount = 0;
  texts: Record<string, unknown>[] = [];
  raw: string[] = [];
  pieces = new Map<number, Buffer[]>();
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: unknown) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  constructor(
    readonly url: string,
    readonly token: string,
  ) {}
  send(data: string | Uint8Array) {
    if (typeof data === "string") {
      this.raw.push(data);
      this.texts.push(JSON.parse(data) as Record<string, unknown>);
      return;
    }
    const b = Buffer.from(data);
    this.raw.push(b.subarray(4).toString("latin1"));
    const id = b.readUInt32BE();
    this.pieces.set(id, [...(this.pieces.get(id) ?? []), b.subarray(4)]);
  }
  close() {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({});
  }
  open() {
    this.readyState = 1;
    this.onopen?.({});
  }
  receive(m: unknown) {
    this.onmessage?.({ data: JSON.stringify(m) });
  }
  answer(id: number) {
    return { head: this.texts.find((t) => t.id === id), body: Buffer.concat(this.pieces.get(id) ?? []).toString("utf8") };
  }
}

const links: MailLink[] = [];
afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  for (const l of links.splice(0)) await l.stop();
});

type Asked = { url: string; method: string; headers: Record<string, string>; body: unknown };

function world(outlook: (a: Asked, n: number) => Response | Promise<Response>, mail: { state?: () => MailState; token?: (force: boolean) => Promise<string> } = {}) {
  const sockets: FakeSocket[] = [];
  const asked: Asked[] = [];
  const forced: boolean[] = [];
  const l = new MailLink({
    url: "https://teams.example.com",
    token: "relay-t0ken",
    mail: {
      address: () => "me@contoso.example",
      state: mail.state ?? (() => "ok"),
      accessToken: async (force = false) => {
        forced.push(force);
        return mail.token ? mail.token(force) : TOKEN;
      },
    },
    open: (url, token) => {
      const s = new FakeSocket(url, token);
      sockets.push(s);
      return s;
    },
    fetch: (async (url: string, init: RequestInit) => {
      const a = { url, method: init.method!, headers: init.headers as Record<string, string>, body: init.body };
      asked.push(a);
      return outlook(a, asked.length);
    }) as unknown as typeof fetch,
  });
  links.push(l);
  l.start();
  return { l, sockets, asked, forced };
}

const up = (w: ReturnType<typeof world>) => {
  const s = w.sockets.at(-1)!;
  s.open();
  s.receive({ accepted: true });
  return s;
};

describe("what the server may ask", () => {
  const rules = JSON.parse(fs.readFileSync(path.resolve(__dirname, "../../webapp-rs/src/mail-rules.json"), "utf8")) as Record<"allowed" | "refused", [string, string][]>;

  it("is what the server itself lets through", () => {
    for (const [method, p] of rules.allowed) {
      expect([method, p, allowed(method, p)]).toEqual([method, p, true]);
      expect(readRequest({ id: 1, method, path: p }), p).not.toBeNull();
    }
    for (const [method, p] of rules.refused) expect([method, p, allowed(method, p)]).toEqual([method, p, false]);
  });

  it("carries two headers at most, and a body of a limited size", () => {
    const get = { id: 1, method: "GET", path: "me/messages" };
    expect(readRequest({ ...get, headers: { prefer: 'outlook.timezone="Europe/Rome"' } })?.url).toBe("https://outlook.office.com/api/v2.0/me/messages");
    for (const headers of [{ Authorization: "Bearer x" }, { cookie: "a=b" }, { host: "evil.example" }, { prefer: "a\r\nx: y" }, { "content-range": "bytes 0-1/2" }, { prefer: 1 }, null, "x"]) {
      expect(readRequest({ ...get, headers }), JSON.stringify(headers)).toBeNull();
    }
    expect(readRequest({ ...get, method: "POST", body: "x".repeat(MAX_BODY + 1) })).toBeNull();
    expect(readRequest({ ...get, method: "POST", bytes: "AAAA" })).toBeNull();
    expect(readRequest({ ...get, id: "1" })).toBeNull();
  });
});

describe("the mail link", () => {
  it("opens its socket with the token of the relay, says its mailbox, answers the pings", async () => {
    const w = world(() => new Response("{}"));
    expect(w.sockets[0].url).toBe("wss://teams.example.com/api/relay/mail/socket");
    expect(w.sockets[0].token).toBe("relay-t0ken");
    expect(w.l.serving).toBe(false);
    const s = up(w);
    s.receive({ ping: 1 });
    expect(s.texts).toEqual([{ hello: { address: "me@contoso.example", state: "ok" } }, { pong: 1 }]);
    expect(w.l.serving).toBe(true);
  });

  it("asks Outlook with its own token and sends back status, two headers and the body, never the token", async () => {
    const big = JSON.stringify({ value: "à".repeat(400_000) });
    const w = world((a) => (a.method === "GET" ? new Response(big, { headers: { "content-type": "application/json", "set-cookie": "s=1", "x-token": TOKEN } }) : new Response("busy", { status: 429, headers: { "retry-after": "9" } })));
    const s = up(w);
    s.receive({ id: 5, method: "GET", path: "me/MailFolders/Inbox/messages?$top=5", headers: { prefer: "p" } });
    s.receive({ id: 6, method: "PATCH", path: "me/messages/x", body: '{"IsRead":true}' });
    await settle(100);
    expect(w.asked[0]).toMatchObject({ url: "https://outlook.office.com/api/v2.0/me/MailFolders/Inbox/messages?$top=5", headers: { Authorization: `Bearer ${TOKEN}`, prefer: "p" } });
    expect(w.asked[1]).toMatchObject({ method: "PATCH", body: '{"IsRead":true}', headers: { "Content-Type": "application/json; charset=utf-8" } });
    expect(s.answer(5)).toEqual({ head: { id: 5, status: 200, size: Buffer.byteLength(big), headers: { "content-type": "application/json" } }, body: big });
    expect(s.pieces.get(5)!.length).toBeGreaterThan(1);
    expect(s.answer(6)).toMatchObject({ head: { status: 429, headers: { "retry-after": "9" } }, body: "busy" });
    expect(s.raw.join("\n")).not.toContain("secret-token");
  });

  it("refuses here too what is outside the mailbox: Outlook is not asked", async () => {
    const warned = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const w = world(() => new Response("{}"));
    const s = up(w);
    s.receive({ id: 1, method: "GET", path: "users/boss@contoso.example/messages" });
    s.receive({ id: 2, method: "GET", path: "me/messages/..%2F..%2Fusers" });
    s.receive({ id: 3, method: "GET", path: "https://evil.example/me/messages" });
    s.receive({ id: 4, method: "POST", path: "me/subscriptions", body: "{}" });
    s.receive({ id: 5, method: "GET", path: "me/messages", headers: { authorization: "Bearer other" } });
    s.receive({ id: 6, method: "PUT", path: "upload/0123456789abcdefghijAB", bytes: "AAAA" });
    await settle();
    expect(w.asked).toEqual([]);
    expect(s.texts.slice(1)).toEqual([1, 2, 3, 4, 5, 6].map((id) => ({ id, error: "refused" })));
    expect(warned.mock.calls.join("\n")).not.toMatch(/boss|evil|Bearer/);
  });

  it("renews the token once when Outlook refuses it", async () => {
    const w = world((a) => (a.headers.Authorization === "Bearer new" ? new Response('{"ok":1}') : new Response("", { status: 401 })), { token: async (force) => (force ? "new" : "old") });
    const s = up(w);
    s.receive({ id: 1, method: "GET", path: "me/messages" });
    await settle();
    expect(w.forced).toEqual([false, true]);
    expect(s.answer(1)).toMatchObject({ head: { status: 200 }, body: '{"ok":1}' });
  });

  it("says why there is no answer, in one word", async () => {
    let token = async () => TOKEN;
    const w = world(
      (a) => {
        if (a.url.endsWith("a")) throw new TypeError("fetch failed to https://outlook.office.com/?private");
        return new Response(new Uint8Array(48 * 1024 * 1024 + 1));
      },
      { token: () => token() },
    );
    const s = up(w);
    s.receive({ id: 1, method: "GET", path: "me/messages/a" });
    s.receive({ id: 2, method: "GET", path: "me/messages/b" });
    await settle(200);
    token = () => Promise.reject(new SignInRefused("private"));
    s.receive({ id: 3, method: "GET", path: "me/messages/c" });
    await settle();
    token = () => Promise.reject(new Error("private"));
    s.receive({ id: 4, method: "GET", path: "me/messages/c" });
    await settle();
    const errors = Object.fromEntries(s.texts.filter((t) => t.id).map((t) => [t.id, t.error]));
    expect(errors).toEqual({ 1: "unreachable", 2: "too_large", 3: "signin", 4: "unreachable" });
  });

  it("keeps the address of an upload, and sends the ranges to it without the token", async () => {
    const upload = "https://outlook.office.com/api/v2.0/Users('x')/AttachmentSessions('y')?authtoken=eyJ-upload-secret";
    const w = world((a) => {
      if (a.method === "POST") return new Response(JSON.stringify({ UploadUrl: upload, ExpirationDateTime: "x", NextExpectedRanges: ["0-"] }), { status: 201 });
      if (a.method === "DELETE") return new Response(null, { status: 204 });
      return a.headers["content-range"].startsWith("bytes 0-") ? new Response(JSON.stringify({ NextExpectedRanges: ["3-"] })) : new Response("", { status: 201, headers: { location: upload } });
    });
    const s = up(w);
    const open = async (id: number) => {
      s.receive({ id, method: "POST", path: "me/messages/x/attachments/createUploadSession", body: "{}" });
      await settle();
      const { UploadUrl } = JSON.parse(s.answer(id).body) as { UploadUrl: string };
      expect(UploadUrl).toMatch(/^relay-upload:[\w-]{22}$/);
      return `upload/${UploadUrl.split(":")[1]}`;
    };
    const ref = await open(1);
    s.receive({ id: 2, method: "PUT", path: ref, headers: { "content-range": "bytes 0-2/5" }, bytes: Buffer.from("abc").toString("base64") });
    await settle();
    s.receive({ id: 3, method: "PUT", path: ref, headers: { "content-range": "bytes 3-4/5" }, bytes: Buffer.from("de").toString("base64") });
    await settle();
    expect(w.asked.slice(1).map((a) => [a.url, String(a.body), a.headers])).toEqual([
      [upload, "abc", { "content-range": "bytes 0-2/5", "Content-Type": "application/octet-stream" }],
      [upload, "de", { "content-range": "bytes 3-4/5", "Content-Type": "application/octet-stream" }],
    ]);
    expect([s.answer(2).head!.status, s.answer(3).head!.status]).toEqual([200, 201]);
    // done: the name is worth nothing any more
    s.receive({ id: 4, method: "PUT", path: ref, headers: { "content-range": "bytes 0-2/5" }, bytes: "YWJj" });
    const given = await open(5);
    s.receive({ id: 6, method: "DELETE", path: given });
    await settle();
    expect(s.answer(4).head).toEqual({ id: 4, error: "refused" });
    expect(s.answer(6).head!.status).toBe(204);
    expect(s.raw.join("\n")).not.toMatch(/upload-secret|authtoken|secret-token/);
  });

  it("does not take an upload to another host", async () => {
    const w = world(() => new Response(JSON.stringify({ uploadUrl: "https://evil.example/up" }), { status: 201 }));
    const s = up(w);
    s.receive({ id: 1, method: "POST", path: "me/messages/x/attachments/createUploadSession", body: "{}" });
    await settle();
    expect(s.answer(1).head).toEqual({ id: 1, error: "failed" });
  });

  it("runs four at a time", async () => {
    let running = 0;
    let most = 0;
    const w = world(async () => {
      most = Math.max(most, ++running);
      await settle(10);
      running--;
      return new Response("{}");
    });
    const s = up(w);
    for (let id = 1; id <= 11; id++) s.receive({ id, method: "GET", path: "me/messages" });
    await settle(300);
    expect(most).toBe(4);
    expect(s.texts.filter((t) => t.status === 200)).toHaveLength(11);
  });

  it("opens again after a drop or a silence, says a change of the sign-in, and why the server refuses it", async () => {
    vi.useFakeTimers();
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    let state: MailState = "ok";
    const w = world(() => new Response("{}"), { state: () => state });
    const s = up(w);
    state = "signin";
    await vi.advanceTimersByTimeAsync(1000);
    expect(s.texts.at(-1)).toEqual({ hello: { address: "me@contoso.example", state: "signin" } });
    s.receive({ refused: "another account serves this mailbox" });
    expect([w.l.serving, w.l.refused]).toEqual([false, "another account serves this mailbox"]);
    s.close();
    await vi.advanceTimersByTimeAsync(1000);
    expect(w.sockets).toHaveLength(2);
    up(w);
    expect(w.l.serving).toBe(true);
    // the connection is gone and nobody said so
    await vi.advanceTimersByTimeAsync(33_000);
    expect(w.sockets).toHaveLength(3);
    // a server that does not know the path: tried again, less and less often
    for (let i = 0; i < 8; i++) {
      w.sockets.at(-1)!.close();
      await vi.advanceTimersByTimeAsync(30_000);
    }
    expect(w.sockets.length).toBeLessThanOrEqual(12);
  });
});
