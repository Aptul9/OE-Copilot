import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import Database from "better-sqlite3";
import { nowSeconds } from "@/agent/context";
import { Agent, fetch as undiciFetch } from "undici";
import type * as webpush from "web-push";
import type { z } from "zod";
import { SaysNo, type FileLink } from "@/agent/files/relay";
import { MAX_DOWNLOAD, needRoom, NoRoom } from "@/agent/logic/files";
import { errorText, log } from "@/agent/log";
import type { Notify } from "@/agent/push/notifier";
import type { SlotStore } from "@/agent/store/slot-store";
import {
  ActivityRow,
  CallRow,
  ChatName,
  ChatRow,
  COMMANDS_WAIT_MS,
  HOST_LENGTH,
  MessageRow,
  ReadByRow,
  SERVER_COMMAND_KEY,
  serverCommandKey,
  RELAY_FILE_NAME,
  StateKey,
  StateValue,
  SYNC_MAX,
  LIVE_KEYS,
  type CommandsAnswer,
  type HaveAnswer,
  type HaveBody,
  type PushBody,
  type ServerCommand,
  type SyncBody,
} from "@/shared/relay-sync";
import { CALL_LANE, DownloadResult, ImageArgs, parseArgs, WithAudio, type CommandStatus, type CommandType } from "@/shared/slot-db/commands";
import { MEDIA_NAME, parseExtra } from "@/shared/slot-db/rows";
import { rowColumns } from "@/shared/slot-db/schema";
import { CMD_RESULT_KEY, CMD_STATE_KEY, cmdResultKey, Identity, parseState, STATE, Viewing } from "@/shared/slot-db/state";

// The relay of an account on another computer, joined to a TeamsRelay server (docs/design/2026-09-27-relay-joins-
// server.md): relay.db mirrored into data/N/messages.db of the server, the commands the app queues there run here,
// the notifications sent by the server. The relay opens every connection; the server never reaches this computer.

// What one sync carries at most, well under what the server takes (SyncBody): about 4 MB each of messages, of state and
// of "Read by", and at most this many chats, keys, rows and statuses. What is left goes at the next sync, at once.
const PER_SYNC = { chats: 1000, keys: 1000, readby: 5000, statuses: 1000, bytes: 4e6 };
// the statuses of the commands of the server queued in the last day: the app waits for a command for seconds, and a
// relay that starts again does not send those of every command it ever ran
const STATUSES_FOR_S = 86_400;
const SYNC_EVERY_MS = 1000;
// a notification waits its turn this long at most: later it would only confuse
const PUSH_STALE_MS = 120_000;
const PUSH_TIMEOUT_MS = 10_000;
// a file on its way whose bytes stop for this long is a connection that is gone
const STILL_MS = 60_000;
// a file starts again, or goes on, this many times without a byte more, after 1 s, 2 s, 4 s... up to 30 s
const FILE_TRIES = 8;
// the commands asked for again at a start: queued once by their key, and one may have been waiting for its image
const ASKED_AGAIN = 100;
const SERVER_FULL = "The server does not have room for this file: it keeps 5 GB of its disk free.";
// LIVE_KEYS are read right before the rows go (live()): the server takes them by their age, and the files before the
// rows may take a while; none names a file. The app offers Hang up and Mute only while the call in progress is fresh.

const hash = (json: string) => crypto.createHash("sha1").update(json).digest("base64");
const digest = (v: unknown) => hash(JSON.stringify(v));

// the digests of what the server took into what it holds: null for a key removed there
function takeDigests(sent: Map<string, string>, taken: Map<string, string | null>) {
  for (const [k, d] of taken) {
    if (d === null) sent.delete(k);
    else sent.set(k, d);
  }
}

class ServerError extends Error {
  constructor(
    readonly status: number,
    readonly detail: string,
  ) {
    super(
      status === 401
        ? "token refused (401): the account was removed from the server or got a new token, set SERVER_TOKEN"
        : `HTTP ${status}${detail ? `: ${detail.slice(0, 200)}` : ""}`,
    );
  }
}

// Why the server did not answer last, and since when it does not (ms); refused: the token of this relay is no good
export type LinkProblem = { text: string; since: number; refused: boolean };

// What the server has taken, by digest: what changed since goes in the next sync
type Sent = {
  chats: string;
  activity: string;
  calls: string;
  messages: Map<string, string>;
  state: Map<string, string>;
  readby: Map<string, string>;
  commands: Map<number, CommandStatus>;
};
const nothingSent = (): Sent => ({ chats: "", activity: "", calls: "", messages: new Map(), state: new Map(), readby: new Map(), commands: new Map() });

// Names of files of the media and files folders, as a sync names them
type Named = { media: Set<string>; files: Set<string> };
const nothingNamed = (): Named => ({ media: new Set(), files: new Set() });

// Room left in one sync for one part: so many rows or keys, and about so many bytes of JSON; the first always fits
class Room {
  private taken = 0;
  constructor(
    private readonly count: number,
    private bytes = PER_SYNC.bytes,
  ) {}

  take(size: number): boolean {
    if (this.taken && (this.taken >= this.count || size > this.bytes)) return false;
    this.taken++;
    this.bytes -= size;
    return true;
  }
}

export type ServerLinkOptions = {
  url: string;
  token: string;
  // name of this computer, shown by the app (HOST_LABEL)
  host: string;
  dbPath: string;
  store: SlotStore;
  mediaDir: string;
  filesDir: string;
  uploadsDir: string;
  fetch?: typeof fetch;
  // wall clock for the age of the notifications waiting their turn (ms)
  clock?: () => number;
  // an answer or a call of the app whose sound goes to the app, before the agent gets it
  onCallAudio?: () => void;
};

// The signal of a request that has no time of its own: it ends once its bytes stop
function moving() {
  const still = new AbortController();
  const timer = setTimeout(() => still.abort(new Error("the connection stopped")), STILL_MS);
  return { signal: still.signal, moved: () => void timer.refresh(), end: () => clearTimeout(timer) };
}

// ends early, without an error, once `signal` aborts
const pause = (ms: number, signal: AbortSignal) => wait(ms, undefined, { signal }).catch(() => undefined);

export class ServerLink implements FileLink {
  // devices of the owner on the server, from the last answer about commands: the health of the relay reports them
  devices = 0;
  // a second connection to relay.db, for reading only: PRAGMA data_version on it tells a write of the agent
  private readonly db: Database.Database;
  private version = -1;
  private sent = nothingSent();
  // when the account took its slot on the server (the series of its command ids), 0 until the server said
  private added = 0;
  // the last command of the series queued here
  private after = 0;
  // `ts` of the viewing the server has, sent from here or received, by the clock of the server
  private viewingTs = 0;
  // the clock of the server minus the clock of this computer, in seconds; null until the server answered
  private offset: number | null = null;
  // the loops that fail now
  private readonly problems = new Map<string, LinkProblem>();
  // when the server last took a sync (ms), 0 before the first one
  lastSync = 0;
  // rows the server would refuse, logged once each
  private readonly leftOut = new Set<string>();
  // files a sync named that did not go for a failure of the server or of the network: they go at the next sync, logged
  // once each
  private readonly retry = nothingNamed();
  // files the server refused, logged once each: they go again when a later sync names them
  private readonly refused = nothingNamed();
  // the commands that wait for an image to come from the server, in order, and how many
  private images: Promise<unknown> = Promise.resolve();
  private behindImages = 0;
  // notifications, one after the other in the order they came
  private pushes: Promise<unknown> = Promise.resolve();
  // the stop of the relay: every request ends with it
  private signal: AbortSignal | undefined;
  // HTTP/1.1, a connection for each request in flight: Node 26's fetch takes the HTTP/2 Caddy offers and sends every
  // request down one connection, where the sync and the notifications wait for the long poll of the commands
  private readonly agent = new Agent({ allowH2: false });
  private readonly fetch: typeof fetch;

  constructor(private readonly o: ServerLinkOptions) {
    this.fetch = o.fetch ?? (((input: string, init: RequestInit) => undiciFetch(input, { ...(init as object), dispatcher: this.agent })) as unknown as typeof fetch);
    this.db = new Database(o.dbPath, { fileMustExist: true });
    this.db.pragma("busy_timeout = 8000");
  }

  // Sync out and commands in, until `signal` aborts
  async run(signal: AbortSignal) {
    this.signal = signal;
    log.info("server", "joining", { url: this.o.url });
    await Promise.all([
      this.loop("sync", signal, () => this.syncOnce().then((more) => (more ? 0 : SYNC_EVERY_MS))),
      this.loop("commands", signal, () => this.pollCommands()),
    ]);
    await this.images;
    this.db.close();
    await this.agent.close().catch(() => undefined);
  }

  // A step again and again: after an error it waits longer each time, up to 30 s, and logs each new error once
  private async loop(name: string, signal: AbortSignal, step: () => Promise<number>) {
    let failures = 0;
    while (!signal.aborted) {
      let wait: number;
      try {
        wait = await step();
        if (failures) log.info("server", `${name}: back`);
        failures = 0;
        this.problems.delete(name);
      } catch (e) {
        if (signal.aborted) break;
        failures++;
        const text = errorText(e);
        const before = this.problems.get(name);
        if (before?.text !== text) log.warn("server", `${name}: ${text}`);
        this.problems.set(name, { text, since: before?.since ?? Date.now(), refused: e instanceof ServerError && e.status === 401 });
        wait = Math.min(30_000, 1000 * 2 ** Math.min(failures - 1, 5));
      }
      await pause(wait, signal);
    }
  }

  // null while the server answers
  get problem(): LinkProblem | null {
    return [...this.problems.values()].sort((a, b) => Number(b.refused) - Number(a.refused) || a.since - b.since)[0] ?? null;
  }

  // file: the body, read as it goes; signal: in place of a time for the whole request (moving)
  private async call(method: string, p: string, o: { json?: unknown; file?: { size: number; body: AsyncIterable<Uint8Array> }; from?: number; signal?: AbortSignal; timeout?: number } = {}): Promise<Response> {
    // a stop of the relay ends the request at once: it waits for no server that does not answer
    const signals = [o.signal ?? AbortSignal.timeout(o.timeout ?? 30_000), ...(this.signal ? [this.signal] : [])];
    const headers: Record<string, string> = { Authorization: `Bearer ${this.o.token}` };
    if (o.json !== undefined) headers["Content-Type"] = "application/json";
    if (o.file) Object.assign(headers, { "Content-Type": "application/octet-stream", "Content-Length": String(o.file.size) });
    if (o.from) headers.Range = `bytes=${o.from}-`;
    const r = await this.fetch(this.o.url + p, {
      method,
      headers,
      body: o.json !== undefined ? JSON.stringify(o.json) : o.file?.body,
      ...(o.file && { duplex: "half" }),
      signal: AbortSignal.any(signals),
    } as RequestInit);
    if (!r.ok) {
      let detail = "";
      try {
        detail = String(((await r.json()) as { detail?: unknown }).detail ?? "");
      } catch {
        // no JSON: the status says enough
      }
      throw new ServerError(r.status, detail);
    }
    return r;
  }

  // One sync: what changed in relay.db is read first, then the files those rows name go, then the rows. The agent writes
  // a file before the row that names it (src/agent/media.ts), so the files the rows name are on the server before the
  // rows; no other file of the folders goes. The health and the call are read last, as they are when the rows go. True
  // when part of what changed is left for the next sync.
  async syncOnce(): Promise<boolean> {
    const version = this.db.pragma("data_version", { simple: true }) as number;
    const changes = version === this.version ? null : this.changes();
    await this.callsMeanwhile(this.uploadFiles(changes?.named ?? nothingNamed()));
    if (!changes) return false;
    const { body, complete, commit } = changes;
    // the outcome of a call may have gone meanwhile, newer than what was read before the files
    if (body.commands) {
      const now = new Map([...this.serverCommands().values()].map((c) => [c.id, c.status]));
      for (const c of body.commands) c.status = now.get(c.id) ?? c.status;
    }
    const live = this.live();
    if (Object.keys(live.state).length) body.state = { ...body.state, ...live.state };
    if (Object.keys(body).length > 1) {
      await this.call("POST", "/api/relay/sync", { json: { ...body, now: Date.now() } satisfies SyncBody, timeout: 60_000 });
      this.lastSync = Date.now();
    }
    commit();
    live.commit();
    // what is left goes at the next sync, which reads again even without a new write
    if (complete) this.version = version;
    return !complete;
  }

  // Files may take minutes to go: the health, the calls and the outcome of their commands go every second meanwhile, or the
  // app would take a call in progress for over (CALL_FRESH_FOR) and a hang-up for failed
  private async callsMeanwhile(upload: Promise<void>) {
    const done = new AbortController();
    const signal = this.signal ? AbortSignal.any([this.signal, done.signal]) : done.signal;
    const beat = (async () => {
      for (;;) {
        await pause(SYNC_EVERY_MS, signal);
        if (signal.aborted) return;
        // a server that does not answer shows in the sync itself
        await this.syncCalls().catch(() => undefined);
      }
    })();
    try {
      await upload;
    } finally {
      done.abort();
      await beat;
    }
  }

  async syncCalls(timeout?: number) {
    const live = this.live();
    const state = live.state;
    const commands: { id: number; status: CommandStatus }[] = [];
    for (const [local, c] of this.serverCommands()) {
      if (!CALL_LANE.includes(c.type) || this.sent.commands.get(c.id) === c.status) continue;
      commands.push({ id: c.id, status: c.status });
      const why = this.o.store.getState(cmdResultKey(local));
      if (why) state[cmdResultKey(c.id)] = why;
    }
    if (!commands.length && !Object.keys(state).length) return;
    const body: SyncBody = { host: this.o.host.slice(0, HOST_LENGTH), now: Date.now(), state, commands };
    await this.call("POST", "/api/relay/sync", { json: body, timeout });
    live.commit();
    for (const c of commands) this.sent.commands.set(c.id, c.status);
  }

  // A row the server would refuse (a field longer than it takes) stays here, logged once: it must not hold up the sync
  // of everything else
  private fits<T>(schema: z.ZodType<T>, value: unknown, what: string): boolean {
    if (schema.safeParse(value).success) return true;
    if (!this.leftOut.has(what)) {
      this.leftOut.add(what);
      log.warn("server", "left out of the sync: larger than the server takes", { what: what.slice(0, 200) });
    }
    return false;
  }

  private changes(): { body: Omit<SyncBody, "now">; named: Named; complete: boolean; commit: () => void } {
    const body: Omit<SyncBody, "now"> = { host: this.o.host.slice(0, HOST_LENGTH) };
    // the files the rows of this sync name: those go to the server before the rows, and no other
    const named = nothingNamed();
    const picture = (name: string | null | undefined) => {
      if (name) named.media.add(name);
    };
    const next: Partial<Omit<Sent, "messages" | "state" | "readby" | "commands">> = {};
    const all = <T>(sql: string, ...args: unknown[]) => this.db.prepare(sql).all(...args) as T[];
    let complete = true;

    const chats = all<ChatRow>(`SELECT ${rowColumns("chats")} FROM chats ORDER BY pos`)
      .filter((c) => this.fits(ChatRow, c, `chat ${c.name}`))
      .slice(0, SYNC_MAX.chats);
    const chatsDigest = digest(chats);
    if (chatsDigest !== this.sent.chats) {
      body.chats = chats;
      next.chats = chatsDigest;
      for (const c of chats) picture(c.av);
    }

    // the messages of the chats the app lists, and only those: what is kept of a chat that left the list shows nowhere,
    // and a chat that leaves it has its rows removed there
    const listed = new Set(chats.map((c) => c.name));
    const byChat = new Map<string, MessageRow[]>();
    for (const { chat, ...m } of all<MessageRow & { chat: string }>(`SELECT ${rowColumns("chat_messages")} FROM chat_messages ORDER BY chat, idx`)) {
      if (!listed.has(chat)) continue;
      const rows = byChat.get(chat);
      if (rows) rows.push(m);
      else byChat.set(chat, [m]);
    }
    const messages: Record<string, MessageRow[]> = {};
    const messageDigests = new Map<string, string | null>();
    const chatRoom = new Room(PER_SYNC.chats);
    for (const [chat, rows] of byChat) {
      const d = digest(rows);
      if (this.sent.messages.get(chat) === d) continue;
      // never sent, never to remove there
      if (!this.fits(ChatName, chat, `messages of ${chat}`)) continue;
      const fitting = rows.filter((m) => this.fits(MessageRow, m, `message ${m.mid ?? m.idx} of ${chat}`)).slice(0, SYNC_MAX.messages);
      if (!chatRoom.take(JSON.stringify(fitting).length)) {
        complete = false;
        continue;
      }
      messages[chat] = fitting;
      messageDigests.set(chat, d);
      for (const m of fitting) {
        const extra = parseExtra(m.extra);
        for (const im of extra.images ?? []) picture(im.f);
        picture(extra.av);
      }
    }
    for (const chat of this.sent.messages.keys()) {
      if (byChat.has(chat)) continue;
      if (!chatRoom.take(2)) {
        complete = false;
        continue;
      }
      messages[chat] = [];
      messageDigests.set(chat, null);
    }
    if (Object.keys(messages).length) body.messages = messages;

    // results and progress of the commands of the server go under their id there; the viewing by the clock of the server, once
    // known, and only when newer than the server's
    const commands = this.serverCommands();
    const serverIdOf = new Map([...commands].map(([local, c]) => [local, c.id]));
    const state = new Map<string, string>();
    let viewing: { raw: string; ts: number } | null = null;
    for (const { k, v } of all<{ k: string; v: string | null }>("SELECT k, v FROM state")) {
      if (k === STATE.relay || LIVE_KEYS.includes(k)) continue;
      if (k === STATE.viewing) {
        const local = parseState(Viewing, v);
        const ts = local.ts + (this.offset ?? 0);
        if (this.offset !== null && ts > this.viewingTs) viewing = { raw: JSON.stringify({ ...local, ts }), ts };
        continue;
      }
      const own = CMD_STATE_KEY.exec(k);
      if (!own) state.set(k, v ?? "");
      else if (serverIdOf.has(Number(own[2]))) state.set(`cmd_${own[1]}:${serverIdOf.get(Number(own[2]))}`, v ?? "");
    }
    const stateOut: Record<string, string | null> = {};
    const stateDigests = new Map<string, string | null>();
    const keyRoom = new Room(PER_SYNC.keys);
    for (const [k, v] of state) {
      const d = digest(v);
      if (this.sent.state.get(k) === d) continue;
      // a key the server would refuse is never sent, nor removed there; a value too long waits for a new one
      if (!this.fits(StateKey, k, `state ${k}`)) continue;
      if (!this.fits(StateValue, v, `state ${k}`)) {
        stateDigests.set(k, d);
        continue;
      }
      if (!keyRoom.take(k.length + v.length)) {
        complete = false;
        continue;
      }
      stateOut[k] = v;
      stateDigests.set(k, d);
    }
    for (const k of this.sent.state.keys()) {
      if (state.has(k) || LIVE_KEYS.includes(k)) continue;
      if (!keyRoom.take(k.length)) {
        complete = false;
        continue;
      }
      stateOut[k] = null;
      stateDigests.set(k, null);
    }
    if (viewing) stateOut[STATE.viewing] = viewing.raw;
    if (Object.keys(stateOut).length) body.state = stateOut;
    for (const [k, v] of Object.entries(stateOut)) {
      if (k === STATE.me) {
        const me = parseState(Identity, v);
        picture(me.av);
        picture(me.logo);
      } else if (CMD_RESULT_KEY.test(k)) {
        const f = parseState(DownloadResult, v, null)?.f;
        if (f) named.files.add(f);
      }
    }

    const activity = all<ActivityRow>(`SELECT ${rowColumns("activity")} FROM activity ORDER BY pos`)
      .filter((a) => this.fits(ActivityRow, a, `activity ${a.id}`))
      .slice(0, SYNC_MAX.activity);
    const activityDigest = digest(activity);
    if (activityDigest !== this.sent.activity) {
      body.activity = activity;
      next.activity = activityDigest;
      for (const a of activity) picture(a.av);
    }
    const calls = all<CallRow>(`SELECT ${rowColumns("calls")} FROM calls ORDER BY id`)
      .filter((c) => this.fits(CallRow, c, `call ${c.since}`))
      .slice(-SYNC_MAX.calls);
    const callsDigest = digest(calls);
    if (callsDigest !== this.sent.calls) {
      body.calls = calls;
      next.calls = callsDigest;
    }

    const readby: ReadByRow[] = [];
    const readbyDigests = new Map<string, string>();
    const readbyRoom = new Room(PER_SYNC.readby);
    for (const r of all<ReadByRow>(`SELECT ${rowColumns("readby")} FROM readby`)) {
      const json = JSON.stringify(r);
      const d = hash(json);
      if (this.sent.readby.get(r.mid) === d) continue;
      if (!this.fits(ReadByRow, r, `Read by ${r.mid}`)) {
        readbyDigests.set(r.mid, d);
        continue;
      }
      if (!readbyRoom.take(json.length)) {
        complete = false;
        continue;
      }
      readby.push(r);
      readbyDigests.set(r.mid, d);
    }
    if (readby.length) body.readby = readby;

    const changed = [...commands.values()].filter((c) => this.sent.commands.get(c.id) !== c.status).map(({ id, status }) => ({ id, status }));
    const statuses = changed.slice(0, PER_SYNC.statuses);
    if (statuses.length < changed.length) complete = false;
    if (statuses.length) body.commands = statuses;

    const commit = () => {
      Object.assign(this.sent, next);
      takeDigests(this.sent.messages, messageDigests);
      takeDigests(this.sent.state, stateDigests);
      takeDigests(this.sent.readby, readbyDigests);
      for (const c of statuses) this.sent.commands.set(c.id, c.status);
      if (viewing) this.viewingTs = Math.max(this.viewingTs, viewing.ts);
    };
    return { body, named, complete, commit };
  }

  // The health and the call as they are now, when they changed since the server took them
  private live(): { state: Record<string, string | null>; commit: () => void } {
    const state: Record<string, string | null> = {};
    const digests = new Map<string, string | null>();
    const read = this.db.prepare("SELECT v FROM state WHERE k=?").pluck();
    for (const k of LIVE_KEYS) {
      const row = read.get(k) as string | null | undefined;
      if (row === undefined) {
        if (this.sent.state.has(k)) {
          state[k] = null;
          digests.set(k, null);
        }
        continue;
      }
      const v = row ?? "";
      const d = digest(v);
      if (this.sent.state.get(k) === d || !this.fits(StateValue, v, `state ${k}`)) continue;
      state[k] = v;
      digests.set(k, d);
    }
    return { state, commit: () => takeDigests(this.sent.state, digests) };
  }

  // The commands of the server queued here in the last day, of the current series: local id to the id and status there
  private serverCommands(): Map<number, { id: number; status: CommandStatus; type: CommandType }> {
    if (!this.added) return new Map();
    return new Map(this.series(nowSeconds() - STATUSES_FOR_S).map((c) => [c.local, { id: c.id, status: c.status, type: c.type }]));
  }

  // The commands of the current series queued here since `since` (Unix s): local id, id on the server, status, type
  private series(since = 0): { local: number; id: number; status: CommandStatus; type: CommandType }[] {
    const rows = this.db.prepare("SELECT id, key, status, type FROM commands WHERE key LIKE ? AND ts >= ?").all(`srv-${this.added}-%`, since) as {
      id: number;
      key: string;
      status: CommandStatus;
      type: CommandType;
    }[];
    return rows.flatMap((r) => {
      const m = SERVER_COMMAND_KEY.exec(r.key);
      return m ? [{ local: r.id, id: Number(m[2]), status: r.status, type: r.type }] : [];
    });
  }

  // The files a sync names, and those that failed before: the server says which it lacks, those go up one by one.
  // A name stays with one picture or file (src/agent/media.ts), so a name the server has is the same one. The server is
  // asked at every sync that names a file, whatever went before: it removes the pictures no row names any more
  // (src/lib/relay.ts), and one that shows again must go again. A file the server refuses (not the image its name says,
  // too large, no room left for the account) is left out, logged once, and goes again when a later sync names it: the
  // server may have room by then. One that fails for the server or the network goes again at the next sync. Neither
  // holds up the sync of everything else. A file gone from its folder meanwhile (the agent removes the pictures no row
  // names any more) goes nowhere, nor does a large attachment: it goes with its download, beside the syncs (storeFile).
  private async uploadFiles(named: Named) {
    const dirOf = { media: this.o.mediaDir, files: this.o.filesDir };
    const want: HaveBody = { media: [], files: [] };
    for (const kind of ["media", "files"] as const) {
      for (const name of new Set([...named[kind], ...this.retry[kind]])) {
        if (!RELAY_FILE_NAME[kind].test(name)) continue;
        const size = fs.statSync(path.join(dirOf[kind], name), { throwIfNoEntry: false })?.size;
        if (size !== undefined && size <= MAX_DOWNLOAD) want[kind].push(name);
        else this.retry[kind].delete(name);
      }
    }
    if (!want.media.length && !want.files.length) return;
    const missing = (await (await this.call("POST", "/api/relay/have", { json: want })).json()) as HaveBody;
    for (const kind of ["media", "files"] as const) {
      const need = new Set(missing[kind]);
      for (const name of want[kind]) {
        if (need.has(name)) {
          const file = path.join(dirOf[kind], name);
          if (!fs.existsSync(file)) {
            this.retry[kind].delete(name);
            continue;
          }
          try {
            await this.put(`/api/relay/${kind}/${name}`, file);
          } catch (e) {
            if (this.signal?.aborted || (e instanceof ServerError && e.status === 401)) throw e;
            if (!(e instanceof ServerError) || e.status >= 500) {
              if (!this.retry[kind].has(name)) log.warn("server", `${kind} file not sent: ${errorText(e)}`, { file: name });
              this.retry[kind].add(name);
              continue;
            }
            if (!this.refused[kind].has(name)) log.warn("server", `${kind} file refused: ${e.message}`, { file: name });
            this.refused[kind].add(name);
            this.retry[kind].delete(name);
            continue;
          }
        }
        this.retry[kind].delete(name);
      }
    }
  }

  // A file to the server, read from disk as it goes
  private async put(p: string, file: string, onShare?: (share: number) => void) {
    const { size } = await fs.promises.stat(file);
    const still = moving();
    const stream = fs.createReadStream(file, { highWaterMark: 256 * 1024 });
    const body = async function* () {
      let sent = 0;
      for await (const chunk of stream) {
        yield chunk as Uint8Array;
        still.moved();
        sent += (chunk as Uint8Array).length;
        onShare?.(sent / size);
      }
    };
    try {
      await this.call("PUT", p, { file: { size, body: body() }, signal: still.signal });
    } finally {
      still.end();
      stream.destroy();
    }
  }

  // `step` again after a failure of the network or of the server, at most FILE_TRIES times in a row without a byte more
  // (moved: the bytes here so far); a refusal of the server, a full disk or the stop of the relay end it at once
  private async insist(step: () => Promise<void>, moved = () => 0) {
    for (let tries = 1, before = 0; ; tries++) {
      try {
        return await step();
      } catch (e) {
        if (this.signal?.aborted || e instanceof NoRoom || e instanceof SaysNo) throw e;
        if (e instanceof ServerError && e.status < 500 && e.status !== 429) throw new SaysNo(e.detail || e.message);
        if (moved() > before) tries = 1;
        else if (tries >= FILE_TRIES) throw e;
        before = moved();
      }
      await wait(Math.min(30_000, 1000 * 2 ** (tries - 1)), undefined, { signal: this.signal });
    }
  }

  // An upload of the app, streamed to disk; a connection that is cut goes on from the bytes already here. Written under
  // its own name: nothing but the command that waits for it opens it, and a start of the relay drops what is left.
  async fetchUpload(file: string, target: string, onShare: (share: number) => void) {
    const dir = path.dirname(target);
    fs.mkdirSync(dir, { recursive: true });
    let at = 0;
    await this.insist(async () => {
      const still = moving();
      try {
        const r = await this.call("GET", `/api/relay/uploads/${file}`, { from: at, signal: still.signal });
        // all of it again, from a server that knows no ranges
        if (r.status !== 206) at = 0;
        const size = at + Number(r.headers.get("content-length") ?? NaN);
        if (!(size > 0) || !r.body) throw new Error("no length for this file");
        await needRoom(dir, size - at);
        const out = await fs.promises.open(target, at ? "r+" : "w");
        try {
          for await (const chunk of r.body as unknown as AsyncIterable<Uint8Array>) {
            for (let n = 0; n < chunk.length; ) n += (await out.write(chunk, n, chunk.length - n, at + n)).bytesWritten;
            at += chunk.length;
            still.moved();
            onShare(at / size);
          }
        } finally {
          await out.close();
        }
        if (at !== size) throw new Error("the file came short");
      } finally {
        still.end();
      }
    }, () => at);
  }

  private async asked(name: string, bytes?: number): Promise<HaveAnswer> {
    return (await (await this.call("POST", "/api/relay/have", { json: { media: [], files: [name], ...(bytes !== undefined && { bytes }) } satisfies HaveBody })).json()) as HaveAnswer;
  }

  async hasFile(name: string): Promise<boolean> {
    return !(await this.asked(name)).files.length;
  }

  // An attachment the owner asked for, whole on the server once it returns: from the start again after a cut, and not
  // once more when only the answer was lost. The room is asked first: a refusal in the middle of the body can come as a
  // lost connection.
  async storeFile(name: string, file: string, onShare: (share: number) => void) {
    await this.insist(async () => {
      const has = await this.asked(name, (await fs.promises.stat(file)).size);
      if (!has.files.length) return;
      if (has.room === false) throw new SaysNo(SERVER_FULL);
      await this.put(`/api/relay/files/${name}`, file, onShare);
    });
  }

  // The clock of the server against the one of this computer, from the Date of an answer: the times of the commands
  // and of the viewing are the server's. Date has whole seconds, so a second or less counts as none, and the offset
  // moves only by more than a second: the same time read twice converts the same.
  private readClock(r: Response) {
    const date = Date.parse(r.headers.get("date") ?? "");
    if (Number.isNaN(date)) {
      this.offset ??= 0;
      return;
    }
    const seconds = (date + 500 - Date.now()) / 1000;
    const next = Math.abs(seconds) <= 1 ? 0 : Math.round(seconds);
    if (this.offset !== null && Math.abs(next - this.offset) <= 1) return;
    if (next || this.offset) log.info("server", "the clock of the server differs from this one", { seconds: next });
    this.offset = next;
  }

  // One wait for commands: the first one answers at once, with the series of the account
  private async pollCommands(): Promise<number> {
    const wait = this.added ? "" : "&wait=0";
    const r = await this.call("GET", `/api/relay/commands?after=${this.after}&vts=${this.viewingTs}${wait}`, { timeout: COMMANDS_WAIT_MS + 15_000 });
    this.readClock(r);
    const a = (await r.json()) as CommandsAnswer;
    if (a.added !== this.added) {
      log.info("server", this.added ? "the account is new on the server: its commands start again" : "joined", { added: a.added, devices: a.devices });
      this.added = a.added;
      this.after = this.lastQueued();
      this.sent.commands.clear();
      // the answer was asked for the series known before
      return 0;
    }
    this.devices = a.devices;
    if (a.viewing && a.viewing.ts > this.viewingTs) {
      this.viewingTs = a.viewing.ts;
      // by the clock of this computer, as the agent reads it
      const ts = a.viewing.ts - (this.offset ?? 0);
      const local = parseState(Viewing, this.o.store.getState(STATE.viewing));
      if (ts > local.ts) this.o.store.setState(STATE.viewing, JSON.stringify({ chat: a.viewing.chat, ts }));
    }
    for (const c of a.commands) this.take(c);
    return 0;
  }

  // An image takes a while to come, and the commands after it wait their turn behind it, but those of the calls and the
  // joins: a hang-up waits for no image. The wait for commands goes on meanwhile.
  private take(c: ServerCommand): void {
    const { added } = this;
    if (this.o.store.commandIdByKey(serverCommandKey(added, c.id))) {
      this.after = Math.max(this.after, c.id);
      return;
    }
    if (CALL_LANE.includes(c.type as CommandType) || (c.type !== "sendimage" && !this.behindImages)) return this.queue(c, added);
    this.behindImages++;
    this.images = this.images
      .then(async () => {
        if (c.type === "sendimage") await this.fetchImage(c);
        if (!this.signal?.aborted) this.queue(c, added);
      })
      .catch((e: unknown) => log.warn("server", `command ${c.id}: ${errorText(e)}`))
      .finally(() => this.behindImages--);
    this.after = Math.max(this.after, c.id);
  }

  // Where a restart goes on: a little before the last command of the current series queued here, from relay.db
  private lastQueued(): number {
    return Math.max(0, this.series().reduce((last, c) => Math.max(last, c.id), 0) - ASKED_AGAIN);
  }

  // The image of a sendimage, here before its command
  private async fetchImage(c: ServerCommand) {
    const { file } = parseArgs(ImageArgs, c.arg2);
    if (!MEDIA_NAME.test(file) || fs.existsSync(path.join(this.o.uploadsDir, file))) return;
    try {
      const data = Buffer.from(await (await this.call("GET", `/api/relay/uploads/${file}`, { timeout: 120_000 })).arrayBuffer());
      fs.mkdirSync(this.o.uploadsDir, { recursive: true });
      fs.writeFileSync(path.join(this.o.uploadsDir, file), data);
    } catch (e) {
      // the command fails on its missing upload, and the app says so
      log.warn("server", `image of command ${c.id}: ${errorText(e)}`);
    }
  }

  // A command of the app, queued here with the time the app queued it, by the clock of this computer: one that waited
  // too long fails like any other. The files of a sendfile come once its turn comes (src/agent/light/files.ts).
  private queue(c: ServerCommand, added: number) {
    // the sound of that call goes to the app: the bridge takes the microphone Teams asks for next
    if ((c.type === "answer" || c.type === "call") && parseArgs(WithAudio, c.arg2).audio) this.o.onCallAudio?.();
    this.o.store.enqueue(c.type as CommandType, c.arg1, c.arg2, serverCommandKey(added, c.id), c.ts - (this.offset ?? 0));
    if (added === this.added) this.after = Math.max(this.after, c.id);
  }

  // The link of a meeting the app asked this account to join, held by the server once and for a minute at most: null when
  // it holds none any more. It is written nowhere here either.
  async meetingLink(input: string): Promise<string | null> {
    try {
      const r = await this.call("POST", "/api/relay/join-link", { json: { input }, timeout: 5_000 });
      const { link } = (await r.json()) as { link?: unknown };
      return typeof link === "string" ? link : null;
    } catch (e) {
      log.warn("server", `link of a meeting: ${errorText(e)}`);
      return null;
    }
  }

  // A notification, sent by the server to the devices of the owner, after the ones before it: devices it went to, 0
  // when it could not go. A server slow to answer holds up only the notifications after it, never the caller that does
  // not wait (ServerNotifier.message).
  push(b: PushBody): Promise<number> {
    const queued = (this.o.clock ?? Date.now)();
    const turn = this.pushes.then(() => this.sendPush(b, queued));
    this.pushes = turn;
    return turn;
  }

  private async sendPush(b: PushBody, queued: number): Promise<number> {
    if (this.signal?.aborted) return 0;
    if ((this.o.clock ?? Date.now)() - queued > PUSH_STALE_MS) {
      log.warn("push", "dropped: over two minutes old by its turn", { op: b.op });
      return 0;
    }
    try {
      const r = await this.call("POST", "/api/relay/push", { json: b, timeout: PUSH_TIMEOUT_MS });
      return Number(((await r.json()) as { sent?: unknown }).sent) || 0;
    } catch (e) {
      log.warn("push", `through the server: ${errorText(e)}`, { op: b.op });
      return 0;
    }
  }
}

// The notifications of a joined relay: through the server, with its keys, to the devices of the owner of the account
export class ServerNotifier implements Notify {
  constructor(
    private readonly link: ServerLink,
    private readonly store: SlotStore,
  ) {}

  // The server keeps the history the app shows; the relay keeps the time of its last message, for its health. Not
  // waited for: the agent goes on reading Teams while the server takes it.
  async message(title: string, body: string, chat = "") {
    this.store.addNotification(title, body);
    void this.link.push({ op: "message", title, body: body || "", chat });
  }

  alert(title: string, body: string, urgency: webpush.Urgency = "high"): Promise<number> {
    return this.link.push({ op: "alert", title, body, urgency });
  }

  notice(title: string, body: string, urgency: webpush.Urgency = "high"): Promise<number> {
    return this.link.push({ op: "notice", title, body, urgency });
  }

  call(caller: string, state: "ringing" | "again" | "ended", since: number, seconds = 0): Promise<number> {
    return this.link.push({ op: "call", caller, state, since, seconds });
  }

  missedCall(caller: string, time: string): Promise<number> {
    return this.link.push({ op: "missedCall", caller, time });
  }

  deviceCount(): number {
    return this.link.devices;
  }
}
