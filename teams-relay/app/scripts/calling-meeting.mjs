// The meeting of a call by the rules of the Rust worker (webapp-rs/src/calling, meeting/mod.rs and join.rs): the target of a
// join, the people, the phases, the words an end is reported with and what the mute is. Pure: no IO, and the caller passes
// the time (ms). Both workers are held to the cases of meeting/roster.json.

// Every bound of a join, in ms
export const LIMITS = { start: 60_000, accept: 45_000, lobby: 30 * 60_000, muteRetry: 2000, teardown: 11_000 };
const MUTE_RETRIES = 3;
const PEOPLE_MAX = 30;
const NAME_MAX = 60;

const GUID = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
const MEETING = /^19:meeting_[A-Za-z0-9_-]+@thread\.(?:v2|skype)$/;
// the post of a channel its meeting hangs from
const POST = /^(19:(?!meeting_)[A-Za-z0-9_-]+@thread\.(?:tacv2|skype));messageid=([0-9]{1,20})$/;

const object = (v) => (v && typeof v === "object" && !Array.isArray(v) ? v : null);
const text = (v) => (typeof v === "string" ? v : undefined);
const integer = (v) => (Number.isInteger(v) ? v : undefined);

// What a join aims at: a code to look up, or the ids of a meeting; null for one that is not valid
function targetOf(v) {
  const t = object(v);
  if (!t) return null;
  if (text(t.code) !== undefined) {
    const passcode = t.passcode ?? null;
    const valid = /^[0-9]{9,20}$/.test(t.code) && (passcode === null || (text(passcode) !== undefined && /^[A-Za-z0-9]{1,32}$/.test(passcode)));
    return valid ? { data: { meetingCode: t.code, ...(passcode !== null && { passcode }) } } : null;
  }
  const [thread, tenant, organizer] = [t.thread, t.tenant, t.organizer].map((x) => text(x) ?? "");
  const post = POST.exec(thread);
  if ((!MEETING.test(thread) && !post) || !GUID.test(tenant) || !GUID.test(organizer)) return null;
  return { threadId: post ? post[1] : thread, messageId: post ? post[2] : "0", meetingInfo: { organizerId: organizer, tenantId: tenant }, data: object(t.data) };
}

// The arguments of the command join {via, target, expect, name}, null when they are not valid
export function joinArgs(m) {
  const [expect, name, target] = [text(m.expect), text(m.name), targetOf(m.target)];
  const shaped = (m.via === "chat" && expect !== undefined) || (m.via === "link" && expect === undefined);
  if (!target || !shaped || (expect !== undefined && !MEETING.test(expect)) || (name !== undefined && [...name].length > 200)) return null;
  return { target, expect, name: name ?? "Teams meeting" };
}

// The end Teams sent, in words
export function endOf(code, subCode, inLobby) {
  const removal = code === 0 && [5000, 5300].includes(subCode);
  if ([4097, 5030].includes(subCode)) return "ended";
  if (removal) return inLobby ? "denied" : "removed";
  if (code === 0) return "ended";
  if ((code === 603 || subCode === 10603) && inLobby) return "denied";
  if (code === 410) return "media";
  return code === 487 ? "ended" : "error";
}

const serverMuted = (endpoint) => Array.isArray(endpoint.call.mediaStreams) && endpoint.call.mediaStreams.some((s) => s?.type === "audio" && s.serverMuted === true);

function memberOf(p, version, known) {
  const endpoints = Object.values(object(p.endpoints) ?? {}).filter(object);
  const calls = endpoints.filter((e) => object(e.call));
  return {
    // an update can come without the name an earlier one gave
    name: text(p.details?.displayName) || known || "Unknown",
    muted: calls.length > 0 && calls.every((e) => e.endpointState?.state?.isMuted === true || serverMuted(e)),
    serverMuted: calls.some(serverMuted),
    call: calls.length > 0,
    lobby: !calls.length && endpoints.some((e) => object(e.lobby)),
    version,
  };
}

// The people of a meeting, from a snapshot and its deltas: by MRI in the order they were first seen. The version decides
// which update wins, and who left is remembered by it, so that an older update does not bring them back.
export class Roster {
  #members = new Map();
  #gone = new Map();
  #floor = null;
  #lobby = 0;

  // A delta, or the snapshot of an answer, which also drops whom it does not list; true when it changed the people
  apply(body, snapshot = false) {
    const before = this.#shown();
    const seq = integer(body?.sequenceNumber);
    this.#lobby = integer(body?.participantCounts?.lobbyParticipants) ?? this.#lobby;
    const listed = object(body?.participants) ?? {};
    for (const [mri, p] of Object.entries(listed)) this.#update(mri, p, seq, snapshot);
    if (snapshot && seq !== undefined) {
      for (const [mri, m] of this.#members) if (!Object.hasOwn(listed, mri) && m.version <= seq) this.#members.delete(mri);
      this.#floor = Math.max(this.#floor ?? seq, seq);
      for (const [mri, v] of this.#gone) if (v <= this.#floor) this.#gone.delete(mri);
    }
    return this.#shown() !== before;
  }

  #shown() {
    return JSON.stringify([this.#lobby, [...this.#members].map(([mri, m]) => [mri, m.name, m.muted, m.call, m.lobby])]);
  }

  #update(mri, p, seq, snapshot) {
    if (p !== null && (!object(p) || text(p.state) === undefined)) return;
    const version = integer(p?.version) ?? seq ?? 0;
    const known = this.#members.get(mri);
    if (p === null || p.state === "inactive") {
      if (known && version < known.version) return;
      this.#members.delete(mri);
      this.#gone.set(mri, Math.max(this.#gone.get(mri) ?? version, version));
      return;
    }
    if (p.state !== "active") return void this.#members.delete(mri);
    if (version <= (this.#gone.get(mri) ?? -Infinity)) return;
    if (known ? version < known.version : !snapshot && this.#floor !== null && version <= this.#floor) return;
    this.#members.set(mri, memberOf(p, version, known?.name));
  }

  // Whether `own` waits in the lobby, null while it is in neither the lobby nor the meeting
  inLobby(own) {
    const m = this.#members.get(own);
    return m && (m.call || m.lobby) ? m.lobby : null;
  }

  mutedByMeeting(own) {
    return !!this.#members.get(own)?.serverMuted;
  }

  // What the app shows: everyone but this account and the bots, those in the meeting first; count has this account in it
  view(own) {
    const all = [...this.#members].filter(([mri]) => !mri.startsWith("28:"));
    const others = all.filter(([mri]) => mri !== own).map(([, m]) => ({ name: [...m.name].slice(0, NAME_MAX).join(""), muted: m.muted, lobby: m.lobby }));
    return {
      count: all.filter(([mri, m]) => !m.lobby && (mri !== own || m.call)).length,
      waiting: Math.max(this.#lobby, all.filter(([, m]) => m.lobby).length),
      people: [...others.filter((p) => !p.lobby), ...others.filter((p) => p.lobby)].slice(0, PEOPLE_MAX),
    };
  }
}

// One join: joining, lobby, in, ended
export class Session {
  phase = "joining";
  end = null;
  // was in the meeting, whatever came after
  answered = false;
  // the mute the user wants
  muted = true;
  #own;
  #created;
  #roster = new Roster();
  #joinedAt = null;
  #accepted = false;
  #lobbySince = null;
  // Teams was told, and whether a try is on its way
  #posted = null;
  #posting = null;
  #failures = 0;
  #gaveUp = false;
  #mutedByMeeting = false;
  // the sound of the call is up
  #media = false;

  constructor(own, now) {
    this.#own = own;
    this.#created = now;
  }

  get ended() {
    return this.phase === "ended";
  }

  // The microphone stays closed until this account is in, Teams knows the wish and the sound is up
  get silent() {
    return this.muted || this.phase !== "in" || this.#posted !== this.muted || !this.#media;
  }

  mediaUp() {
    this.#media = !this.ended;
  }

  // Ends once: the first word stays
  finish(end) {
    if (this.ended) return false;
    this.phase = "ended";
    this.end = end;
    this.#posting = null;
    return true;
  }

  #admit() {
    if (this.ended || this.phase === "in") return;
    this.phase = "in";
    this.answered = true;
  }

  #follow() {
    const lobby = this.#roster.inLobby(this.#own);
    if (lobby === false) this.#admit();
    else if (lobby && this.phase === "joining") this.phase = "lobby";
  }

  // The answer to the join: the clock of the acceptance starts
  joined(now) {
    if (!this.ended) this.#joinedAt = now;
  }

  // An acceptance: only the first one with an answer counts
  accepted(lobby, usable, now) {
    if (this.ended || this.#accepted || !usable) return false;
    this.#accepted = true;
    if (!lobby) this.#admit();
    else if (this.phase === "joining") this.phase = "lobby";
    if (this.phase === "lobby") this.#lobbySince = now;
    return true;
  }

  snapshot(body) {
    if (this.ended) return;
    this.#roster.apply(body, true);
    this.#follow();
  }

  // True when the people changed. A mute by the organizer mutes this account too, once each time, until the user unmutes.
  roster(body) {
    if (this.ended) return false;
    const changed = this.#roster.apply(body);
    const on = this.#roster.mutedByMeeting(this.#own);
    if (on && !this.#mutedByMeeting && !this.muted) this.muted = this.#posted = true;
    this.#mutedByMeeting = on;
    this.#follow();
    return changed;
  }

  remoteEnd(code, subCode) {
    return this.finish(endOf(code, subCode, this.phase === "lobby"));
  }

  leave() {
    return this.finish(this.phase === "in" ? "left" : "cancelled");
  }

  // The clocks: the start until the join is answered, then the acceptance, then the lobby
  tick(now) {
    if (this.ended) return false;
    const due = this.#joinedAt === null ? now - this.#created >= LIMITS.start : !this.#accepted && now - this.#joinedAt >= LIMITS.accept;
    const forgotten = this.phase === "lobby" && this.#lobbySince !== null && now - this.#lobbySince >= LIMITS.lobby;
    return (due || forgotten) && this.finish("timeout");
  }

  // The wish, in every phase: Teams is told with `takeMute`
  setMuted(on) {
    if (this.ended) return;
    this.muted = on;
    this.#failures = 0;
    this.#gaveUp = false;
  }

  // The mute Teams is to be told now, null when there is none: at the admission, and after each change
  takeMute() {
    if (this.phase !== "in" || this.#posting !== null || this.#gaveUp || this.#posted === this.muted) return null;
    return (this.#posting = this.muted);
  }

  // What came of it: ms to wait before the next try, else null. An unmute Teams refuses four times ends muted.
  muteDone(on, ok) {
    if (this.ended) return null;
    this.#posting = null;
    if (ok) {
      this.#posted = on;
      this.#failures = 0;
      return null;
    }
    if (on !== this.muted || this.#gaveUp) return null;
    if (++this.#failures <= MUTE_RETRIES) return LIMITS.muteRetry;
    this.#gaveUp = true;
    this.muted = true;
    return null;
  }

  // The `meeting` of the call as it is reported
  view() {
    if (this.ended) return { count: 0, people: [], phase: "ended", waiting: 0, end: this.end };
    return { ...this.#roster.view(this.#own), phase: this.phase };
  }
}
