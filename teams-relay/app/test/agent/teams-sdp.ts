// The SDP dialect of Teams calling (application/sdp-ngc-1.0) as the far end of a test speaks it, to and from the standard
// SDP of a peer connection: the other side of webapp-rs/src/calling/sdp.rs. Audio only, every other stream is declined.
const EXTENSIONS = ["http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time", "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"];
const DIRECTION = /^a=(sendrecv|sendonly|recvonly|inactive)$/;

export function sections(sdp: string): string[][] {
  const out: string[][] = [[]];
  for (const line of sdp.split(/\r?\n/).filter(Boolean)) {
    if (line.startsWith("m=")) out.push([]);
    out.at(-1)!.push(line);
  }
  return out;
}

const values = (lines: string[], name: string) => lines.filter((l) => l.startsWith(`a=${name}:`)).map((l) => l.slice(name.length + 3));
const text = (lines: (string | undefined)[]) => `${lines.filter((l) => l !== undefined).join("\r\n")}\r\n`;
const live = (section: string[]) => /^m=audio (?!0 )/.test(section[0]);

function candidate(value: string) {
  const f = value.split(/\s+/);
  const [transport, type] = ({ "tcp-act": ["tcp", " tcptype active"], "tcp-pass": ["tcp", " tcptype passive"] } as Record<string, string[]>)[f[2].toLowerCase()] ?? [f[2].toLowerCase(), ""];
  const at = f.indexOf("raddr");
  return `${f[0]} ${f[1]} ${transport} ${f[3]} ${f[4]} ${f[5]} typ ${f[7]}${at > 0 ? ` raddr ${f[at + 1]} rport ${f[at + 3]}` : ""}${type}`;
}

// The audio of the dialect as standard SDP. `setup`: the DTLS role when it names none; `version` grows with each offer
export function standard(ngc: string, setup: string, version = 1): string {
  const [session, ...media] = sections(ngc);
  const audio = media.find(live);
  if (!audio) throw new Error("no audio in the SDP");
  const one = (name: string) => values(audio, name)[0] ?? values(session, name)[0];
  const [, port, , ...types] = audio[0].split(" ");
  const ssrc = one("x-ssrc-range")?.split("-")[0];
  const direction = [...audio, ...session].find((l) => DIRECTION.test(l)) ?? "a=sendrecv";
  return text([
    "v=0", `o=- 1 ${version} IN IP4 127.0.0.1`, "s=-", "t=0 0", "a=group:BUNDLE 0", "a=msid-semantic: WMS *",
    `m=audio ${port} UDP/TLS/RTP/SAVPF ${types.join(" ")}`,
    [...audio, ...session].find((l) => l.startsWith("c=")),
    `a=ice-ufrag:${one("ice-ufrag")}`, `a=ice-pwd:${one("ice-pwd")}`, `a=fingerprint:${one("fingerprint")}`, `a=setup:${one("setup") ?? setup}`,
    "a=mid:0", direction, "a=rtcp-mux",
    ...values(audio, "rtpmap").map((v) => `a=rtpmap:${v}`),
    ...values(audio, "fmtp").map((v) => `a=fmtp:${v}`),
    ...values(audio, "extmap").map((v) => `a=extmap:${v.replaceAll("\\", "/")}`),
    ...values(audio, "candidate").map((v) => `a=candidate:${candidate(v)}`),
    "a=end-of-candidates",
    ssrc && `a=ssrc:${ssrc} cname:far-${ssrc}`,
  ].map((l) => l || undefined));
}

// A standard description of the far end in the dialect: with `offer`, the answer to it, which has its streams in its order
export function dialect(description: string, offer?: string): string {
  const [session, ...media] = sections(description);
  const audio = media.find((m) => m[0].startsWith("m=audio "))!;
  const one = (name: string) => values(audio, name)[0] ?? values(session, name)[0];
  const candidates = values(audio, "candidate").filter((c) => / udp /i.test(c));
  const at = candidates.map((c) => c.split(" ")).find((f) => /^\d+\.\d+\.\d+\.\d+$/.test(f[4]));
  if (!at) throw new Error("no address in the SDP");
  const ssrc = one("ssrc")?.split(" ")[0] ?? "1000";
  const others = offer ? sections(offer).slice(1) : [];
  const mid = others.filter(live).map((m) => values(m, "mid")[0])[0] ?? "0";
  const ours = [
    `m=audio ${at[5]} RTP/SAVP ${audio[0].split(" ").slice(3).join(" ")}`, `c=IN IP4 ${at[4]}`, `a=rtcp:${at[5]}`,
    `a=setup:${one("setup")}`, `a=ice-ufrag:${one("ice-ufrag")}`, `a=ice-pwd:${one("ice-pwd")}`, "a=rtcp-mux",
    ...candidates.map((c) => `a=candidate:${c}`), "a=label:main-audio", `a=mid:${mid}`, audio.find((l) => DIRECTION.test(l)) ?? "a=sendrecv",
    ...values(audio, "rtpmap").map((v) => `a=rtpmap:${v}`),
    ...values(audio, "fmtp").map((v) => `a=fmtp:${v}`),
    `a=fingerprint:${one("fingerprint")}`,
    ...values(audio, "extmap").map((v) => `a=extmap:${EXTENSIONS.includes(v.split(" ")[1]) ? v.replaceAll("/", "\\") : v}`),
    `a=x-ssrc-range:${ssrc}-${ssrc}`,
  ];
  const declined = (m: string[]) => [m[0].replace(/^(m=\S+) \d+/, "$1 0"), ...m.filter((l) => /^a=(mid|label):/.test(l))];
  const streams = offer ? others.flatMap((m) => (live(m) ? ours : declined(m))) : [...ours, "m=video 0 RTP/SAVP 39 40", "a=label:main-video"];
  return text(["v=0", "o=- 1 0 IN IP4 127.0.0.1", "s=session", `c=IN IP4 ${at[4]}`, "b=CT:10000000", "t=0 0", ...streams]);
}
