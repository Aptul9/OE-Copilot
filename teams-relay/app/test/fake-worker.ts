// A calling worker for the tests, in the place of scripts/calling-live-host.mjs: it speaks the channel of fork and does what
// the test says over a socket of 127.0.0.1. It reports its call again and again as the real one, answers the commands, and
// ends its call when it is asked to end.
import fs from "node:fs";
import net, { type AddressInfo } from "node:net";
import path from "node:path";
import { createInterface } from "node:readline";

export type FakeCall = { caller: string; since: number; ringing: boolean; active: boolean; ended: boolean; answered: boolean; muted: boolean; meeting?: Record<string, unknown> };
type Up = { env: Record<string, string>; argv: string[]; pid: number };
type Told = { up?: Up; got?: Record<string, unknown>; ending?: { why: string; call: FakeCall | null }; audio?: string };

const SCRIPT = `
const net = require("node:net"), fs = require("node:fs"), path = require("node:path"), { createInterface } = require("node:readline");
const { HOST_STATE, WRTC_DIR, CALL_AUDIO_URL, CALL_AUDIO_TOKEN_FILE } = process.env;
const WS = require("node:module").createRequire(path.join(WRTC_DIR, "package.json"))("ws");
const send = (m) => process.connected && process.send(m, () => undefined);
const test = net.connect(Number(fs.readFileSync(path.join(HOST_STATE, "fake-port"), "utf8")), "127.0.0.1");
const tell = (m) => test.write(JSON.stringify(m) + "\\n");
let call = null, timer = null, deaf = false, refuse = "", audio = null;
const report = () => {
  if (!call) return;
  send({ call: { ...call, seen: Date.now() } });
  if (call.ended) { call = null; hush(); }
};
const over = (end) => { call = { ...call, ringing: false, active: false, ended: true, ...(call.meeting && { meeting: { count: 0, people: [], phase: "ended", waiting: 0, end } }) }; report(); };
const hush = () => { if (audio) audio.close(); audio = null; };
// the sound of a call: what the app sends is told, one frame goes down
const listen = () => {
  if (!CALL_AUDIO_URL || audio) return;
  audio = new WS(CALL_AUDIO_URL, { headers: { Authorization: "Bearer " + fs.readFileSync(CALL_AUDIO_TOKEN_FILE, "utf8").trim() } });
  audio.on("open", () => { tell({ audio: "open" }); audio.send("CHANNELS 1"); audio.send("CAPTURE_DEMAND microphone 1"); audio.send(Buffer.from([7, 7, 7])); });
  audio.on("message", (d, binary) => binary && tell({ audio: "mic " + d.toString("hex") }));
  audio.on("unexpected-response", (_, r) => tell({ audio: "refused " + r.statusCode }));
  audio.on("error", () => undefined);
};
const OPS = {
  call: (m) => { call = { caller: m.name, since: Date.now(), ringing: false, active: true, ended: false, answered: false, muted: false }; listen(); },
  join: (m) => { call = { caller: m.name || "Teams meeting", since: Date.now(), ringing: false, active: true, ended: false, answered: false, muted: true, meeting: { count: 0, people: [], phase: "joining", waiting: 0 } }; listen(); },
  answer: (m) => { if (!call || call.since !== m.since) return "stale call"; Object.assign(call, { ringing: false, active: true, answered: true }); listen(); },
  mute: (m) => { if (!call) return "no current call"; call.muted = m.on; },
  hangup: () => { if (!call) return "no current call"; over(call.meeting && call.meeting.phase === "in" ? "left" : "cancelled"); },
};
const receive = (m) => {
  tell({ got: m });
  if (!m.op || deaf) return;
  const starts = m.op === "call" || m.op === "join";
  const error = refuse || (starts && call ? "call already active" : OPS[m.op] ? OPS[m.op](m) : "unknown command");
  refuse = "";
  send(error ? { command: m.id, ok: false, error } : { command: m.id, ok: true });
  report();
};
const end = (why) => {
  tell({ ending: { why, call } });
  if (deaf) return;
  clearInterval(timer);
  hush();
  // the real one leaves the call and removes its registration first
  setTimeout(() => process.exit(0), 200);
};
process.on("message", receive);
process.on("disconnect", () => end("disconnect"));
process.on("SIGTERM", () => end("SIGTERM"));
timer = setInterval(report, 200);
tell({ up: { env: process.env, argv: process.argv.slice(2), pid: process.pid } });
createInterface({ input: test }).on("line", (l) => {
  const o = JSON.parse(l);
  if (o.say) send(o.say);
  if (o.stderr) console.error(o.stderr);
  if (o.set) { call = o.set.meeting ? { ...call, ...o.set, meeting: { ...(call && call.meeting), ...o.set.meeting } } : { ...call, ...o.set }; report(); }
  if (o.over) over(o.over);
  if (o.deaf) deaf = true;
  if (o.refuse) refuse = o.refuse;
  if ("exit" in o) process.exit(o.exit);
  if (o.crash) process.kill(process.pid, "SIGKILL");
});
`;

// One worker that started
export class FakeWorker {
  up!: Up;
  readonly got: Record<string, unknown>[] = [];
  readonly audio: string[] = [];
  ending: Told["ending"];
  gone = false;
  constructor(private readonly socket: net.Socket) {}
  // say: a message on its channel; set: its call; over: its meeting ends so; exit, crash, deaf: as they say
  tell(o: { say?: object; stderr?: string; set?: Partial<FakeCall>; over?: string; refuse?: string; deaf?: true; exit?: number; crash?: true }) {
    this.socket.write(`${JSON.stringify(o)}\n`);
  }
  ready(caps: string[] = ["join"]) {
    this.tell({ say: { stage: "worker-ready", caps } });
  }
  ops() {
    return this.got.filter((m) => m.op).map((m) => m.op);
  }
}

// The script as `file`, for an account whose state is in `state`; the workers it started, the last one last
export async function fakeWorkers(file: string, state: string) {
  const workers: FakeWorker[] = [];
  const server = net.createServer((socket) => {
    const w = new FakeWorker(socket);
    socket.on("error", () => undefined);
    socket.on("close", () => (w.gone = true));
    createInterface({ input: socket }).on("line", (l) => {
      const m = JSON.parse(l) as Told;
      if (m.up) {
        w.up = m.up;
        workers.push(w);
      }
      if (m.got) w.got.push(m.got);
      if (m.ending) w.ending = m.ending;
      if (m.audio) w.audio.push(m.audio);
    });
  });
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  fs.mkdirSync(state, { recursive: true });
  fs.writeFileSync(path.join(state, "fake-port"), String((server.address() as AddressInfo).port));
  fs.mkdirSync(path.dirname(file), { recursive: true });
  // CommonJS whatever its name: the relay starts a .mjs
  fs.writeFileSync(file, `import { createRequire } from "node:module";\nconst require = createRequire(import.meta.url);\n${SCRIPT}`);
  return { workers, close: () => server.close() };
}
