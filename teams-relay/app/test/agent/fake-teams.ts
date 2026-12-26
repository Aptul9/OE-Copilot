// The Teams services a calling worker speaks to, on 127.0.0.1: Trouter and its registrar, the settings of the relay, the
// conversation service, the call controller with a far end that sounds and listens, and the audio hub of the app. The
// answers are those of the service of webapp-rs/src/calling/meeting/testing.rs; every id is invented.
import { fork, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import OpusScript from "opusscript";
import { WebSocketServer, type WebSocket } from "ws";
import { dominantNotes } from "../../scripts/calling-host-helpers.mjs";
import { dialect, standard } from "./teams-sdp";

type Json = Record<string, any>; // eslint-disable-line @typescript-eslint/no-explicit-any
export type Seen = { method: string; host: string; path: string; body: Json | null };

// loaded with the first far end only
const wrtc = () => createRequire(import.meta.url)("@roamhq/wrtc") as typeof import("@roamhq/wrtc");
const APP = fileURLToPath(new URL("../..", import.meta.url));
const SERVICE = "https://api.flightproxy.teams.microsoft.com";
export const THREAD = "19:meeting_ZmljdGl0aW91cw@thread.v2";
export const TENANT = "00000000-0000-4000-8000-000000000001";
export const ORGANIZER = "00000000-0000-4000-8000-000000000002";
export const OWN_OID = "00000000-0000-4000-8000-000000000003";
export const OWN = `8:orgid:${OWN_OID}`;
export const CODE = "123456789012";
export const PASSCODE = "abc123";
export const ORGANIZER_NAME = "Olga Example";
// what the far end plays, what the app says into its microphone (Hz)
export const FAR_TONE = 880;
export const APP_TONE = 440;
export const NEXT_TONE = 659;
const TONES = [APP_TONE, NEXT_TONE, FAR_TONE];

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

export async function until<T>(what: string, look: () => T | null | undefined | false, ms = 10_000): Promise<T> {
  for (const end = Date.now() + ms; ; await wait(20)) {
    const found = look();
    if (found) return found;
    if (Date.now() > end) throw new Error(`timed out: ${what}`);
  }
}

function tone(hz: number, frames: number) {
  let n = 0;
  return () => Int16Array.from({ length: frames }, () => Math.round(9000 * Math.sin((2 * Math.PI * hz * n++) / 48000)));
}

// The last half second of a sound: the tones in it, in hundredths
export class Heard {
  private samples: number[] = [];
  add(pcm: Int16Array) {
    this.samples.push(...pcm);
    if (this.samples.length > 24_000) this.samples.splice(0, this.samples.length - 24_000);
  }
  clear() {
    this.samples = [];
  }
  peak() {
    return this.samples.reduce((p, v) => Math.max(p, Math.abs(v)), 0);
  }
  plays(hz: number) {
    return this.samples.length === 24_000 && dominantNotes(this.samples, 48000, TONES).filter((n) => n === hz).length >= 4;
  }
}

// One peer of the call controller
export class FarEnd {
  readonly pc = new (wrtc().RTCPeerConnection)();
  readonly heard = new Heard();
  private version = 1;
  // the streams of the session, once one was offered
  private shape: string | undefined;
  private readonly source = new (wrtc().nonstandard.RTCAudioSource)();
  private readonly timer: NodeJS.Timeout;
  private sink: { stop(): void } | null = null;
  constructor(hz: number) {
    const track = this.source.createTrack();
    this.pc.addTrack(track, new (wrtc().MediaStream)([track]));
    const next = tone(hz, 480);
    this.timer = setInterval(() => this.source.onData({ samples: next(), sampleRate: 48000, bitsPerSample: 16, channelCount: 1, numberOfFrames: 480 }), 10);
    this.pc.ontrack = (e: RTCTrackEvent) => {
      const sink = new (wrtc().nonstandard.RTCAudioSink)(e.track);
      (sink as unknown as { ondata: (f: { samples: Int16Array }) => void }).ondata = (f) => this.heard.add(f.samples);
      // the track comes again after a hold
      this.sink?.stop();
      this.sink = sink;
    };
  }
  private async gathered() {
    await until("the far end gathers", () => this.pc.iceGatheringState === "complete");
    return this.pc.localDescription!.sdp;
  }
  async answer(offer: string) {
    await this.pc.setRemoteDescription({ type: "offer", sdp: standard(offer, "actpass", this.version++) });
    await this.pc.setLocalDescription(await this.pc.createAnswer());
    this.shape = offer;
    return dialect(await this.gathered(), offer);
  }
  async offer(direction: RTCRtpTransceiverDirection = "sendrecv") {
    this.pc.getTransceivers()[0].direction = direction;
    await this.pc.setLocalDescription(await this.pc.createOffer());
    return (this.shape = dialect(await this.gathered(), this.shape));
  }
  async take(answer: string) {
    await this.pc.setRemoteDescription({ type: "answer", sdp: standard(answer, "active", this.version++) });
  }
  close() {
    clearInterval(this.timer);
    this.sink?.stop();
    this.pc.close();
  }
}

export const member = (name: string, version: number, muted = false, serverMuted = false, endpoint = "ep1") => ({
  version, state: "active", details: { displayName: name },
  endpoints: { [endpoint]: { call: { mediaStreams: [{ type: "audio", sourceId: 1, direction: "sendrecv", serverMuted }] }, endpointState: { state: { isMuted: muted } } } },
});
export const waiting = (name: string, version: number) => ({ version, state: "active", details: { displayName: name }, endpoints: { ep1: { lobby: { mediaStreams: [] } } } });

export class FakeTeams {
  readonly seen: Seen[] = [];
  readonly peers: FarEnd[] = [];
  // the sound of the call at the app
  readonly speaker = new Heard();
  // answers other than 200, by the last part of the path
  readonly status: Record<string, number> = {};
  // answered only once released, by the last part of the path
  private readonly held = new Map<string, Promise<void>>();
  thread: string | null = THREAD;
  // more of the answers to the subscribe and to the join
  subscribed: Json = {};
  joined: Json = {};
  hub = true;
  connections = 0;
  errors: string[] = [];
  private trouter: WebSocket | null = null;
  private readonly replies = new Map<number, (r: Json) => void>();
  private readonly server = http.createServer((q, s) => void this.serve(q, s).catch((e) => (this.errors.push(String(e)), s.destroy())));
  private readonly timers = new Set<NodeJS.Timeout>();
  private sequence = 0;
  // above every version a test gives by hand
  private version = 100;

  static async start() {
    const f = new FakeTeams();
    const sockets = new WebSocketServer({ noServer: true });
    f.server.on("upgrade", (q, socket, head) => {
      const hub = q.url!.startsWith("/api/call/audio/socket");
      if (hub && !f.hub) return void socket.destroy();
      sockets.handleUpgrade(q, socket, head, (ws) => (hub ? f.app(ws) : f.connected(ws)));
    });
    await new Promise<void>((r) => f.server.listen(0, "127.0.0.1", r));
    return f;
  }

  get port() {
    return (this.server.address() as AddressInfo).port;
  }

  hold(name: string) {
    let release!: () => void;
    this.held.set(name, new Promise((r) => (release = r)));
    return () => (this.held.delete(name), release());
  }

  posts(name: string) {
    return this.seen.filter((s) => s.path.endsWith(`/${name}`));
  }

  // --- Trouter
  private connected(ws: WebSocket) {
    this.trouter = ws;
    const n = ++this.connections;
    ws.on("message", (d) => {
      const frame = String(d);
      if (frame.includes('"user.authenticate"')) {
        const args = [{ surl: `https://pub-ent-xxxx-01-t.trouter.teams.microsoft.com:3443/v4/f/conn${n}/`, connectparams: { se: `${Date.now() + 86_400_000}` }, ttl: 3600, id: `connection-${n}`, ccid: `client-${n}`, reconnectUrl: "wss://go.trouter.teams.microsoft.com/v4/c" }];
        ws.send(`5:1::${JSON.stringify({ name: "trouter.connected", args })}`);
      }
      const ping = /^5:(\d+)\+::.*"ping"/.exec(frame);
      if (ping) ws.send(`6:::${ping[1]}+["pong"]`);
      const reply = /^3:::(.*)$/s.exec(frame);
      if (!reply) return;
      const r = JSON.parse(reply[1]) as Json;
      this.replies.get(r.id)?.(r);
    });
    ws.send("1::");
  }

  // the connection breaks: the worker makes another one, with another address
  drop() {
    this.trouter?.terminate();
  }

  // the bodies go out as base64 of gzip, with the header that says so
  zipped = false;

  // Teams calls a link this worker gave
  async push(link: string, body: Json) {
    const id = ++this.sequence;
    const reply = new Promise<Json>((r) => this.replies.set(id, r));
    const text = JSON.stringify(body);
    const sent = this.zipped ? { headers: { "MS-CV": "a.1", "X-Microsoft-Skype-Content-Encoding": "gzip" }, body: gzipSync(text).toString("base64") } : { headers: { "MS-CV": "a.1" }, body: text };
    this.trouter!.send(`3:::${JSON.stringify({ id, method: "POST", url: new URL(link).pathname, ...sent })}`);
    return Promise.race([reply, wait(5000).then(() => { throw new Error(`no reply to ${new URL(link).pathname.split("/").at(-2)}`); })]);
  }

  // --- HTTP
  private async serve(q: http.IncomingMessage, s: http.ServerResponse) {
    const chunks: Buffer[] = [];
    for await (const c of q) chunks.push(c as Buffer);
    const raw = Buffer.concat(chunks).toString("utf8");
    const url = new URL(q.url!, "http://127.0.0.1");
    const host = String(q.headers["x-fake-host"] ?? "");
    this.seen.push({ method: q.method!, host, path: url.pathname, body: raw ? (JSON.parse(raw) as Json) : null });
    const name = url.pathname.split("/").filter(Boolean).at(-1) ?? "";
    if (name === "mediaRenegotiation") void this.renegotiated(this.seen.at(-1)!.body!.mediaNegotiation).catch((e) => this.errors.push(String(e)));
    await this.held.get(name);
    const [status, body] = this.status[name] ? [this.status[name], {}] : [200, this.answer(host, name)];
    // the stack takes the id of its call from the answer
    const chain = q.headers["x-microsoft-skype-chain-id"];
    s.writeHead(status, { "Content-Type": "application/json", ...(chain && { "X-Microsoft-Skype-Chain-ID": chain }) }).end(JSON.stringify(body));
  }

  private links() {
    const names = ["leave", "notificationLinks", "updateEndpointState", "unmute", "mute", "addParticipant", "removeParticipant"];
    return Object.fromEntries(names.map((n) => [n, `${SERVICE}/conv/${n}`]));
  }

  private answer(host: string, name: string): Json {
    const conversation = { conversationController: `${SERVICE}/conv/controller`, links: this.links(), sequenceNumber: this.version };
    const meeting = { ...(this.thread && { activeModalities: { groupChat: { threadId: this.thread, messageId: "0" } }, groupChat: { threadId: this.thread, messageId: "0" } }), meetingInfo: { tenantId: TENANT, organizerId: ORGANIZER } };
    if (host.startsWith("config.")) return { MDN_TRAP: { Service: { tokenUrl: "https://teams.microsoft.com/trap/tokens" }, Relay: { Turn: { fqdns: ["relay.teams.microsoft.com"], addresses: ["127.0.0.1"], udpPort: 3478, tcpPort: 443, tlsPort: 443, realm: "\"rtcmedia\"" } } } };
    if (name === "tokens") return { expires: 3600, tokens: [{ username: "u", password: "p", realm: "\"rtcmedia\"" }] };
    if (name === "epconv") return { ...conversation, ...meeting, ...this.subscribed };
    if (name === "controller") return { ...conversation, ...meeting, sequenceNumber: ++this.version, ...this.joined };
    if (name === "attach") {
      const from = { id: `8:orgid:${ORGANIZER}`, displayName: ORGANIZER_NAME, endpointId: "far", participantId: "far" };
      const links = Object.fromEntries(["mediaAnswer", "acceptance", "callLeg", "redirection", "progress", "newOffer"].map((n) => [n, `${SERVICE}/call/${n}`]));
      return { participants: { from }, callInvitation: { callModalities: ["Audio"], links, mediaContent: { blob: this.offered, contentType: "application/sdp-ngc-1.0", mediaLegId: "LEG" } }, additionalActionResponses: [{ output: conversation }] };
    }
    if (name === "acceptance") return { callAcceptanceAcknowledgement: { links: { callLeg: `${SERVICE}/call/callLeg`, mediaRenegotiation: `${SERVICE}/call/mediaRenegotiation` } } };
    if (name === "unmute") return { participants: {}, sequenceNumber: ++this.version };
    return {};
  }

  // --- the call controller
  // the request that carries the offer of the worker: a join, or a call it places
  get join() {
    return this.seen.find((s) => s.body?.callInvitation && s.body.conversationRequest)?.body ?? null;
  }

  private link(kind: string) {
    const j = this.join!;
    const { conversationRequest: c, callInvitation: i } = j;
    return ({ rosterUpdate: c.roster.rosterUpdate, ...c.links, ...i.links } as Record<string, string>)[kind];
  }

  private offered = "";

  // the links the worker gave with its reply to the acceptance
  private given: Record<string, string> = {};

  roster(entries: Record<string, unknown>, lobbyParticipants = 0, link = this.link("rosterUpdate")) {
    return this.push(link, named({ type: "Delta", sequenceNumber: ++this.version, participants: entries, participantCounts: { totalParticipants: 2, lobbyParticipants } }));
  }

  // the conversation as the subscribe is answered, to be sent again as an update
  update() {
    return this.answer("", "epconv");
  }

  // this worker in the meeting, by the endpoint it joined with
  own(muted = false, serverMuted = false) {
    const { endpointId, participantId } = this.join!.participants.from;
    const entry: Json = member("Sam Self", ++this.version, muted, serverMuted, endpointId);
    Object.assign(entry.endpoints[endpointId], { participantId });
    entry.endpoints[endpointId].call.serverMuteVersion = this.version;
    return { [OWN]: entry };
  }

  // a roster update as it is given
  rosterBody(body: Json) {
    return this.push(this.link("rosterUpdate"), named(body));
  }

  async accept(lobby: boolean) {
    const far = new FarEnd(FAR_TONE);
    this.peers.push(far);
    const blob = await far.answer(this.join!.callInvitation.mediaContent.blob);
    const reply = await this.push(this.link("acceptance"), {
      callAcceptance: {
        acceptedBy: { id: "28:mixer", endpointId: "mixer", participantId: "mixer" }, acceptedCallModalities: ["Audio"], ...(lobby && { controllerName: "lobby" }), callKeepAliveInterval: 2700,
        links: Object.fromEntries(["acknowledgement", "callLeg", "mediaRenegotiation", "applyChannelParameters"].map((n) => [n, `${SERVICE}/call/${n}`])),
        mediaContent: { blob, contentType: "application/sdp-ngc-1.0", mediaLegId: "LEG" },
      },
    });
    this.given = JSON.parse(reply.body).callAcceptanceAcknowledgement.links;
    return far;
  }

  // An offer of the call controller, and the answer of the worker applied; `next`: on a peer of its own, as Teams moves who
  // it lets in to the mixer of the meeting: acknowledged, and no retargetCompletion after it
  async reoffer(far: FarEnd, direction: RTCRtpTransceiverDirection = "sendrecv", next = false) {
    const before = this.posts("mediaAnswer").length;
    await this.push(this.given.mediaRenegotiation, {
      mediaNegotiation: {
        callModalities: ["Audio"], sender: { id: "28:mixer", endpointId: "mixer", participantId: "mixer" },
        links: { mediaAnswer: `${SERVICE}/call/mediaAnswer`, rejection: `${SERVICE}/call/rejection`, callLeg: `${SERVICE}/call/callLeg` },
        mediaContent: { blob: await far.offer(direction), contentType: "application/sdp-ngc-1.0", mediaLegId: "LEG", newOffer: next, escalationOccurring: false },
      },
    });
    const { mediaAnswer: answer } = (await until("the worker answers the offer", () => this.posts("mediaAnswer")[before])).body!;
    await far.take(answer.mediaContent.blob);
    if (next) await until("the next peer is connected", () => far.pc.connectionState === "connected");
    await this.push(answer.links.mediaAcknowledgement, { mediaAcknowledgement: {}, links: { callLeg: `${SERVICE}/call/callLeg` } });
    return answer.mediaContent.blob as string;
  }

  // an offer of the worker, answered by the peer the call is on
  private async renegotiated(offer: Json) {
    const blob = await this.peers.at(-1)!.answer(offer.mediaContent.blob);
    await this.push(offer.links.mediaAnswer, { mediaAnswer: { callModalities: ["Audio"], links: { mediaAcknowledgement: `${SERVICE}/call/mediaAcknowledgement` }, mediaContent: { blob, contentType: "application/sdp-ngc-1.0", mediaLegId: "LEG" } } });
  }

  async admit() {
    const far = new FarEnd(NEXT_TONE);
    this.peers.push(far);
    await this.reoffer(far, "sendrecv", true);
    await this.roster(this.own(true));
    return far;
  }

  // Someone calls the account
  async ring() {
    const far = new FarEnd(FAR_TONE);
    this.peers.push(far);
    this.offered = await far.offer();
    const callNotification = { from: { id: `8:orgid:${ORGANIZER}`, displayName: ORGANIZER_NAME }, to: { id: OWN, participantId: "to" }, links: { attach: `${SERVICE}/call/attach` } };
    const gp = Buffer.from(JSON.stringify({ callNotification, conversationInvitation: { conversationController: `${SERVICE}/conv/controller` }, debugContent: { callId: "another-call" } })).toString("base64");
    await this.push(`https://x/v4/f/conn${this.connections}/`, { evt: 107, gp });
    return far;
  }

  end(code: number, subCode: number) {
    return this.push(this.link("end"), { callEnd: { code, subCode, phrase: "synthetic" } });
  }

  // --- the app: its microphone plays a tone, its speaker is listened to
  private app(ws: WebSocket) {
    const codec = new OpusScript(48000, 1, OpusScript.Application.VOIP);
    const next = tone(APP_TONE, 960);
    const timer = setInterval(() => ws.send(Buffer.concat([Buffer.from([2]), codec.encode(Buffer.from(next().buffer), 960)])), 20);
    this.timers.add(timer);
    ws.on("message", (d, binary) => {
      if (!binary) return;
      const pcm = codec.decode(d as Buffer);
      this.speaker.add(new Int16Array(pcm.buffer.slice(pcm.byteOffset, pcm.byteOffset + pcm.length)));
    });
    ws.on("close", () => clearInterval(timer));
  }

  close() {
    for (const t of this.timers) clearInterval(t);
    for (const p of this.peers) p.close();
    this.trouter?.terminate();
    this.server.closeAllConnections();
    this.server.close();
  }
}

// a participant names itself in its details too
export const named = (body: Json): Json => ({ ...body, participants: Object.fromEntries(Object.entries((body.participants ?? {}) as Json).map(([id, p]) => [id, p && { ...p, details: { id, ...p.details } }])) });

const jwt = (claims: object) => [{ alg: "none" }, claims, { s: "synthetic signature, long enough for a token of the calls" }].map((p) => Buffer.from(JSON.stringify(p)).toString("base64url")).join(".");
export const TOKEN = jwt({ tid: TENANT, oid: OWN_OID, skypeid: `orgid:${OWN_OID}` });

type Report = { caller: string; active: boolean; ended: boolean; answered: boolean; muted: boolean; ringing: boolean; since: number; meeting?: { phase: string; end?: string; count: number; waiting: number; people: Json[] } };

// The real worker, as its parent forks it
export class Worker {
  readonly said: Json[] = [];
  readonly calls: Report[] = [];
  stderr = "";
  exit: string | null = null;
  private sequence = 0;
  private constructor(readonly child: ChildProcess, readonly state: string) {
    child.on("message", (m) => {
      this.said.push(m as Json);
      if ((m as Json).call) this.calls.push((m as Json).call as Report);
    });
    child.stderr!.on("data", (d) => (this.stderr += String(d)));
    child.once("exit", (code, signal) => (this.exit = signal ?? String(code)));
  }

  static async start(teams: FakeTeams, state: string, bundles: string, oid = OWN_OID, more: Record<string, string> = {}) {
    const gtms = { calling_trouterUrl: "https://go.trouter.teams.microsoft.com/v4/a", calling_registrarUrl: "https://teams.microsoft.com/registrar/prod/v2/registrations", calling_conversationServiceUrl: `${SERVICE}/api/v2/epconv` };
    fs.writeFileSync(path.join(state, "discovery.json"), JSON.stringify({ tokens: { skypeToken: TOKEN, expiresIn: 3600 }, region: "emea", partition: "emea01", regionGtms: gtms }));
    fs.writeFileSync(path.join(state, "calling-audio-token"), "hub-token");
    const env = {
      HOST_STATE: state, HOST_BUNDLES: bundles, WRTC_DIR: APP, CALLING_OID: oid, CALLING_NAME: "Sam Self", FAKE_TEAMS_PORT: String(teams.port),
      CALL_AUDIO_URL: `ws://127.0.0.1:${teams.port}/api/call/audio/socket?a=1`, CALL_AUDIO_TOKEN_FILE: path.join(state, "calling-audio-token"), ...more,
    };
    const child = fork(path.join(APP, "scripts/calling-live-host.mjs"), ["--mode=serve"], { env: env as unknown as NodeJS.ProcessEnv, execArgv: ["--import", new URL("./calling-preload.mjs", import.meta.url).href], stdio: ["ignore", "ignore", "pipe", "ipc"] });
    const worker = new Worker(child, state);
    await until("the worker is ready", () => {
      if (worker.exit) throw new Error(`the worker ended: ${worker.exit} ${worker.stderr} ${JSON.stringify(worker.said.slice(-3))}`);
      return worker.said.some((m) => m.stage === "worker-ready");
    }, 25_000);
    return worker;
  }

  // null once done, else why not
  async command(op: string, args: Json = {}): Promise<string | null> {
    const id = ++this.sequence;
    this.child.send({ id, op, ...args });
    const answer = await until(`the answer to ${op}`, () => this.said.find((m) => m.command === id));
    return answer.ok ? null : answer.error;
  }

  get call() {
    return this.calls.at(-1)!;
  }

  phase(phase: string, ms?: number) {
    return until(`the meeting is ${phase}, it is ${this.calls.at(-1)?.meeting?.phase} ${this.calls.at(-1)?.meeting?.end ?? ""}`, () => (this.calls.at(-1)?.meeting?.phase === phase ? this.call : null), ms);
  }

  async stop() {
    this.child.kill("SIGTERM");
    await until("the worker is gone", () => this.exit, 20_000);
  }
}
