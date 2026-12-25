import { randomBytes } from "node:crypto";
import { setTimeout as wait } from "node:timers/promises";
import { Agent } from "undici";
import { errorText, log } from "@/agent/log";
import { RELAY_MAIL_PATH } from "@/shared/relay-sync";
import { openLink, type LinkSocket, type OpenSocket } from "./link-socket";
import { OUTLOOK, readRequest, type MailRequest } from "./mail-rules";
import { SignInRefused } from "./sign-in";

// The mailbox of the account for the server this relay joined: a websocket the relay opens to it, with its token
// (/api/relay/mail/socket; webapp-rs, src/mailhub.rs has the messages). The server sends request descriptions, each is
// checked here again (mail-rules.ts) and done with the mail token of this computer (mail-sign-in.ts), and only the
// answer goes back. The token never leaves, nor does the address of an upload, which carries one: the server gets a name
// for it. Nothing of a request or an answer goes to the log. Nothing listens on this computer.

const RETRY_FIRST_MS = 1000;
const RETRY_LONGEST_MS = 30_000;
// the server says something every 10 s: a socket silent this long is a connection that is gone
const SILENT_MS = 30_000;
const AT_ONCE = 4;
const OUTLOOK_MS = 60_000;
const MAX_ANSWER = 48 * 1024 * 1024;
const PIECE = 256 * 1024;
// answers waiting to leave this computer: a small one does not wait behind the whole of a large one
const BUFFERED = 1024 * 1024;
const UPLOAD_MS = 3600_000;
const MAX_UPLOADS = 50;

export type MailState = "ok" | "signin" | "failed";
type Answer = { status: number; body: Buffer; headers: Record<string, string> };
// `error` is one of the words mailhub.rs knows
class NoAnswer extends Error {
  constructor(readonly error: "signin" | "refused" | "unreachable" | "timeout" | "too_large" | "failed") {
    super(error);
  }
}

export type MailLinkOptions = {
  // the server the relay joined, and its token
  url: string;
  token: string;
  mail: { address(): string; state(): MailState; accessToken(force?: boolean): Promise<string> };
  open?: OpenSocket;
  fetch?: typeof fetch;
};

export class MailLink {
  // why the server does not take the mailbox of this relay, "" when it does
  refused = "";
  private accepted = false;
  private socket: LinkSocket | null = null;
  private retry: ReturnType<typeof setTimeout> | null = null;
  private looking: ReturnType<typeof setInterval> | null = null;
  private wait = RETRY_FIRST_MS;
  private heardAt = 0;
  private said = "";
  private stopped = false;
  private running = 0;
  private readonly queue: (() => void)[] = [];
  private readonly uploads = new Map<string, { url: string; at: number }>();
  private readonly agent = new Agent({ allowH2: false });

  constructor(private readonly o: MailLinkOptions) {}

  // The server passes requests on to this relay
  get serving(): boolean {
    return this.accepted && this.socket?.readyState === 1;
  }

  start() {
    this.looking = setInterval(() => this.look(), 1000);
    this.look();
  }

  async stop() {
    this.stopped = true;
    if (this.retry) clearTimeout(this.retry);
    if (this.looking) clearInterval(this.looking);
    this.retry = this.looking = null;
    const s = this.socket;
    this.socket = null;
    s?.close();
    await this.agent.close().catch(() => undefined);
  }

  // Opens the socket once the mailbox is known, says a change of its sign-in, gives up a silent connection
  private look() {
    if (this.stopped || !this.o.mail.address()) return;
    if (!this.socket) {
      if (!this.retry) this.connect();
      return;
    }
    if (Date.now() - this.heardAt > SILENT_MS) {
      const s = this.socket;
      this.dropped();
      s.close();
      return;
    }
    if (this.socket.readyState === 1) this.hello(this.socket);
  }

  private hello(s: LinkSocket) {
    const hello = JSON.stringify({ hello: { address: this.o.mail.address(), state: this.o.mail.state() } });
    if (hello === this.said) return;
    this.said = hello;
    s.send(hello);
  }

  private connect() {
    this.heardAt = Date.now();
    this.said = "";
    try {
      this.socket = openLink(
        { server: this.o.url, path: RELAY_MAIL_PATH, token: this.o.token, dispatcher: this.agent, open: this.o.open, current: () => this.socket },
        {
          open: (s) => {
            this.wait = RETRY_FIRST_MS;
            this.heardAt = Date.now();
            this.hello(s);
          },
          message: (s, data) => this.received(s, data),
          close: () => this.dropped(),
        },
      );
    } catch (e) {
      log.warn("mail", `socket: ${errorText(e)}`);
      this.dropped();
    }
  }

  private dropped() {
    if (this.accepted) log.info("mail", "socket to the server closed, opened again later");
    this.socket = null;
    this.accepted = false;
    if (this.stopped) return;
    const wait = this.wait;
    this.wait = Math.min(RETRY_LONGEST_MS, this.wait * 2);
    this.retry = setTimeout(() => {
      this.retry = null;
      this.look();
    }, wait);
  }

  private received(s: LinkSocket, data: unknown) {
    this.heardAt = Date.now();
    let m: Record<string, unknown>;
    try {
      m = JSON.parse(String(data)) as typeof m;
    } catch {
      return;
    }
    if (m.ping) return s.send('{"pong":1}');
    if (m.accepted) {
      if (!this.accepted) log.info("mail", "the server reads the mailbox through this relay");
      this.accepted = true;
      this.refused = "";
      return;
    }
    if (typeof m.refused === "string") {
      this.accepted = false;
      if (this.refused !== m.refused) log.warn("mail", `the server does not take this mailbox: ${m.refused.slice(0, 100)}`);
      this.refused = m.refused;
      return;
    }
    if (!Number.isInteger(m.id)) return;
    const r = readRequest(m);
    if (!r) {
      log.warn("mail", "refused a request of the server");
      return this.fail(s, m.id as number, "refused");
    }
    this.queue.push(() => void this.answer(s, r));
    this.next();
  }

  private next() {
    while (this.running < AT_ONCE && this.queue.length) {
      this.running++;
      this.queue.shift()!();
    }
  }

  private fail(s: LinkSocket, id: number, error: string) {
    if (this.socket === s && s.readyState === 1) s.send(JSON.stringify({ id, error }));
  }

  private async answer(s: LinkSocket, r: MailRequest) {
    try {
      // the server is gone, and its question with it
      if (this.socket !== s) return;
      const a = await this.run(r);
      if (this.socket !== s || s.readyState !== 1) return;
      s.send(JSON.stringify({ id: r.id, status: a.status, size: a.body.length, headers: a.headers }));
      for (let at = 0; at < a.body.length; at += PIECE) {
        while ((s.bufferedAmount ?? 0) > BUFFERED && this.socket === s) await wait(10);
        if (this.socket !== s || s.readyState !== 1) return;
        const head = Buffer.alloc(4);
        head.writeUInt32BE(r.id);
        s.send(Buffer.concat([head, a.body.subarray(at, at + PIECE)]));
      }
    } catch (e) {
      this.fail(s, r.id, e instanceof NoAnswer ? e.error : "failed");
    } finally {
      this.running--;
      this.next();
    }
  }

  private async run(r: MailRequest): Promise<Answer> {
    if (r.upload) return this.upload(r);
    for (let force = false; ; force = true) {
      let token: string;
      try {
        token = await this.o.mail.accessToken(force);
      } catch (e) {
        throw new NoAnswer(e instanceof SignInRefused ? "signin" : "unreachable");
      }
      const a = await this.outlook(r.url, r, { Authorization: `Bearer ${token}`, Accept: "application/json", ...(r.body !== undefined && { "Content-Type": "application/json; charset=utf-8" }) });
      if (a.status === 401 && !force) continue;
      return r.method === "POST" ? this.withoutUploadUrl(a) : a;
    }
  }

  // An upload session answers with its address, which authorizes whoever has it: it stays here, under a name of its own
  private withoutUploadUrl(a: Answer): Answer {
    let j: Record<string, unknown>;
    try {
      j = JSON.parse(a.body.toString("utf8")) as typeof j;
    } catch {
      // no JSON: an upload address has no place in it
      return a.status < 300 && a.body.length ? { ...a, body: Buffer.alloc(0) } : a;
    }
    const key = j && typeof j === "object" ? Object.keys(j).find((k) => k.toLowerCase() === "uploadurl") : undefined;
    if (!key) return a;
    const u = URL.parse(String(j[key]));
    if (!u || u.origin !== OUTLOOK || u.username || u.password) throw new NoAnswer("failed");
    for (const [k, v] of this.uploads) if (Date.now() - v.at > UPLOAD_MS) this.uploads.delete(k);
    if (this.uploads.size >= MAX_UPLOADS) throw new NoAnswer("failed");
    const ref = randomBytes(16).toString("base64url");
    this.uploads.set(ref, { url: u.href, at: Date.now() });
    return { ...a, body: Buffer.from(JSON.stringify({ UploadUrl: `relay-upload:${ref}` })) };
  }

  private async upload(r: MailRequest): Promise<Answer> {
    const u = this.uploads.get(r.upload);
    if (!u || Date.now() - u.at > UPLOAD_MS) throw new NoAnswer("refused");
    const a = await this.outlook(u.url, r, r.body !== undefined ? { "Content-Type": "application/octet-stream" } : {});
    if (a.status === 201 || r.method === "DELETE") this.uploads.delete(r.upload);
    return a.status < 300 ? { ...a, body: Buffer.alloc(0) } : a;
  }

  private async outlook(url: string, r: MailRequest, headers: Record<string, string>): Promise<Answer> {
    const signal = AbortSignal.timeout(OUTLOOK_MS);
    try {
      const res = await (this.o.fetch ?? fetch)(url, { method: r.method, headers: { ...r.headers, ...headers }, body: r.body as BodyInit | undefined, redirect: "manual", signal });
      const pieces: Uint8Array[] = [];
      let size = 0;
      for await (const piece of res.body ?? []) {
        size += piece.length;
        if (size > MAX_ANSWER) throw new NoAnswer("too_large");
        pieces.push(piece);
      }
      const kept = Object.fromEntries(["content-type", "retry-after"].flatMap((k) => (res.headers.get(k) ? [[k, res.headers.get(k)!]] : [])));
      return { status: res.status, body: Buffer.concat(pieces), headers: kept };
    } catch (e) {
      if (e instanceof NoAnswer) throw e;
      throw new NoAnswer(signal.aborted ? "timeout" : "unreachable");
    }
  }
}
