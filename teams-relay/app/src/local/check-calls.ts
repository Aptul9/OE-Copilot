import dgram from "node:dgram";
import dns from "node:dns/promises";
import fs from "node:fs";
import { createRequire } from "node:module";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { randomBytes } from "node:crypto";
import { setTimeout as wait } from "node:timers/promises";
import { fetchCalling } from "../../scripts/fetch-calling.mjs";
import { goertzelFraction } from "../../scripts/calling-host-helpers.mjs";
import type { CallingWorker } from "./config";

// node dist/relay.cjs --check-calls: whether this computer can carry the calls of a relay, with no account, no state and
// nothing of a relay that runs beside it. One line of JSON, and nothing in it of the computer, its user or its network.

// The address the Teams Network Assessment Tool of Microsoft asks first, and the ports of the media of Teams (Microsoft 365
// URLs and IP address ranges, 11 and 12). The relay behind it may answer on the first port only.
const RELAY = "worldaz.tr.teams.microsoft.com";
const UDP = [3478, 3479, 3480, 3481];
const TCP = [443];

const TONE_HZ = 440;
const RATE = 48_000;
const FRAME = 480;

// A word for what failed: a code, or one of our own texts, never a path or an address
const word = (e: unknown): string => {
  const { code, cause, message, name } = e as { code?: unknown; cause?: { code?: unknown }; message?: string; name?: string };
  const known = code ?? cause?.code;
  if (typeof known === "string") return known;
  return /^(calling artifact|no tone)/.test(message ?? "") ? message! : (name ?? "Error");
};

const within = <T>(ms: number, p: Promise<T>, none: T) => Promise.race([p, wait(ms, none, { ref: false })]);

/* eslint-disable @typescript-eslint/no-explicit-any -- the library has no types for its sources and sinks */
// A tone from one peer to another of this process, through the sound library as the worker uses it: ms until it was heard
export async function loopTone(wrtc: any): Promise<number> {
  const { RTCAudioSource, RTCAudioSink } = wrtc.nonstandard;
  const [a, b] = [new wrtc.RTCPeerConnection(), new wrtc.RTCPeerConnection()];
  const from = Date.now();
  const source = new RTCAudioSource();
  const track = source.createTrack();
  let sink: any = null;
  let feed: NodeJS.Timeout | undefined;
  try {
    const heard = new Promise<number>((resolve) => {
      let last: number[] = [];
      b.ontrack = (e: any) => {
        sink = new RTCAudioSink(e.track);
        sink.ondata = (f: any) => {
          for (let i = 0; i < f.numberOfFrames; i++) last.push(f.samples[i * f.channelCount]);
          if (last.length < f.sampleRate / 5) return;
          if (goertzelFraction(last, f.sampleRate, TONE_HZ) > 0.5) resolve(Date.now() - from);
          last = [];
        };
      };
    });
    a.onicecandidate = (e: any) => e.candidate && void b.addIceCandidate(e.candidate).catch(() => undefined);
    b.onicecandidate = (e: any) => e.candidate && void a.addIceCandidate(e.candidate).catch(() => undefined);
    a.addTrack(track, new wrtc.MediaStream([track]));
    await a.setLocalDescription(await a.createOffer());
    await b.setRemoteDescription(a.localDescription);
    await b.setLocalDescription(await b.createAnswer());
    await a.setRemoteDescription(b.localDescription);
    let n = 0;
    feed = setInterval(() => {
      for (const due = ((Date.now() - from) * RATE) / 1000 / FRAME; n < due; n++) {
        const samples = Int16Array.from({ length: FRAME }, (_, i) => 9_000 * Math.sin((2 * Math.PI * TONE_HZ * (n * FRAME + i)) / RATE));
        source.onData({ samples, sampleRate: RATE, bitsPerSample: 16, channelCount: 1, numberOfFrames: FRAME });
      }
    }, 10);
    const ms = await within(15_000, heard, -1);
    if (ms < 0) throw new Error("no tone heard");
    return ms;
  } finally {
    clearInterval(feed);
    sink?.stop();
    track.stop();
    a.close();
    b.close();
  }
}

// ms until the port answered a STUN binding request, null when it did not
export async function stun(address: string, port: number, tries = 3): Promise<number | null> {
  const socket = dgram.createSocket(net.isIPv6(address) ? "udp6" : "udp4");
  const id = randomBytes(12);
  const from = Date.now();
  try {
    const answered = new Promise<number | null>((resolve) => {
      socket.on("error", () => resolve(null));
      socket.on("message", (m) => m.length >= 20 && m.subarray(8, 20).equals(id) && resolve(Date.now() - from));
    });
    // Binding, no attributes, the magic cookie
    const request = Buffer.concat([Buffer.from([0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]), id]);
    for (let i = 0; i < tries; i++) {
      socket.send(request, port, address, () => undefined);
      const ms = await within(1_000, answered, -1);
      if (ms !== -1) return ms;
    }
    return null;
  } finally {
    socket.close();
  }
}

// ms until the port took a connection, null when it did not
export function connects(address: string, port: number): Promise<number | null> {
  const from = Date.now();
  return new Promise((resolve) => {
    const socket = net.connect({ host: address, port, timeout: 5_000 });
    const end = (ms: number | null) => (socket.destroy(), resolve(ms));
    socket.once("connect", () => end(Date.now() - from)).once("error", () => end(null)).once("timeout", () => end(null));
  });
}

type Check = { ok: true; ms?: number } | { ok: false; error: string };
const check = (p: Promise<number | void>): Promise<Check> => p.then((ms) => ({ ok: true, ...(typeof ms === "number" && { ms }) }) as Check, (e: unknown) => ({ ok: false, error: word(e) }));

export async function checkCalls(worker: CallingWorker, o: { relay?: string; udp?: number[]; tcp?: number[]; fetchFiles?: typeof fetchCalling } = {}) {
  const { relay = RELAY, udp = UDP, tcp = TCP, fetchFiles = fetchCalling } = o;
  let wrtc: unknown;
  const library: Check = worker.missing
    ? { ok: false, error: `not there: ${path.basename(worker.missing)}` }
    : await check((async () => {
        const load = createRequire(path.join(worker.library, "package.json"));
        load("opusscript");
        wrtc = load("@roamhq/wrtc");
      })());
  const tone: Check = wrtc ? await check(loopTone(wrtc)) : { ok: false, error: "no library" };
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), "teamsrelay-check-"));
  const files = await check(fetchFiles(folder)).finally(() => fs.promises.rm(folder, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }).catch(() => undefined));
  const address = await dns.lookup(relay).then((x) => x.address, () => "");
  const reach = async (ports: number[], ask: (address: string, port: number) => Promise<number | null>) =>
    Object.fromEntries(await Promise.all(ports.map(async (p) => [p, address ? await ask(address, p) : null] as const)));
  const media = { name: !!address, udp: await reach(udp, stun), tcp: await reach(tcp, connects) };
  const reached = Object.values({ ...media.udp, ...media.tcp }).some((ms) => ms !== null);
  return { v: 1, ok: library.ok && tone.ok && files.ok && reached, system: `${process.platform}-${process.arch}`, node: process.version, library, tone, files, media };
}
