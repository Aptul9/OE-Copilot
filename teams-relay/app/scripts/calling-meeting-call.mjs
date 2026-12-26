// A meeting joined by the calling worker: the calling stack of Teams web makes the requests and carries the sound, the
// session (calling-meeting.mjs) says what the call is, from what Teams sends and answers. Joined muted and with audio
// only. Nothing here logs a link, an id, a code, a passcode or a name.
import { randomUUID } from "node:crypto";
import { gunzipSync } from "node:zlib";
import { joinArgs, LIMITS, Session } from "./calling-meeting.mjs";

// the states of a call of the stack this file reads; it takes a mute in the first four: connected, held here or there, and
// the lobby, where it can still see itself when Teams has let it in
const TALKING = [3, 4, 5, 10];
const DISCONNECTING = 6;
const DISCONNECTED = 7;
// Joined muted (the first bit of muteFlags), with audio only: the stack declines the lines of the two pictures, which it
// would offer to receive
const mediaStates = [["main-audio", false], ["main-video", true], ["applicationsharing-video", true]].map(([label, isDisabled], mediaType) => ({ mediaType, isDisabled, label }));
const OPTIONS = { muteFlags: 1, withVideo: false, sendMediaModalities: { mediaStates } };
// a request on its way when the meeting ends may still open what is to be left (ms)
const POST_WAIT = 6000;
// Teams answers a mute within this (ms)
const MUTE_WAIT = 10_000;

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const within = (promise, ms) => Promise.race([promise, wait(ms)]);

function json(v) {
  if (typeof v !== "string") return v ?? null;
  try {
    return JSON.parse(v);
  } catch {
    return null;
  }
}

// The body of a message of Teams: base64 of gzip when its header says so (webapp-rs, calling/trouter.rs). Trouter gives
// such a one as rawBody only, and the stack unzips it for itself.
function bodyOf({ headers, body, rawBody }) {
  const encoding = Object.entries(headers ?? {}).find(([k]) => k.toLowerCase() === "x-microsoft-skype-content-encoding")?.[1];
  if (typeof rawBody !== "string" || String(encoding).toLowerCase() !== "gzip") return json(body);
  try {
    return json(gunzipSync(Buffer.from(rawBody, "base64"), { maxOutputLength: 4 << 20 }).toString("utf8"));
  } catch {
    return null;
  }
}

// What a refused request of the join ends the meeting with
function refusal({ stage, status, byCode }) {
  // a wrong passcode, or none, is answered like a code no meeting has
  if (status === 404 || (status === 400 && byCode && stage === "subscribe")) return "not-found";
  return [401, 403].includes(status) ? "refused" : "error";
}

// host: registry of the stack, `service` the address of the conversation service, `own` the MRI of the account, open() and
// close() of the sound of a call, emit() to the parent, say() a line of the log
export class Meetings {
  #host;
  #meeting = null;

  constructor(host) {
    this.#host = host;
  }

  // A meeting is on, or still being left
  get on() {
    return !!this.#meeting;
  }

  // Nothing of the microphone may go out
  get silent() {
    return !!this.#meeting && this.#meeting.session.silent;
  }

  // A command of the app that a meeting takes; false for one that is the host's. `busy`: another call is on
  async command(m, busy) {
    if (m.op === "join") {
      if (busy || this.#meeting) throw new Error("call already active");
      const args = joinArgs(m);
      if (!args) throw new Error("bad target");
      await this.#start(args);
      return true;
    }
    const meeting = this.#meeting;
    if (!meeting) return false;
    if (m.op === "call") throw new Error("call already active");
    if (m.op === "answer") throw new Error("not an incoming call");
    if (!["hangup", "mute"].includes(m.op)) throw new Error("unknown command");
    if (meeting.reported) throw new Error("no current call");
    if (m.op === "hangup") meeting.session.leave();
    else {
      if (typeof m.on !== "boolean") throw new Error("mute: on");
      if (meeting.session.ended) throw new Error("call ended");
      // Teams hears of it once this account is in: in the lobby it is only the wish for then
      meeting.session.setMuted(m.on);
      this.#mute(meeting);
    }
    return true;
  }

  async #start({ target, expect, name }) {
    const { registry, own } = this.#host;
    const [callId, participant] = [randomUUID(), randomUUID()];
    const meeting = { target, expect, name, participant, since: Date.now(), session: new Session(own, performance.now()), agent: null, posts: new Set(), early: false, failed: null, told: null, muting: null, step: "", reported: false };
    this.#meeting = meeting;
    try {
      const { threadId, messageId, meetingInfo, data } = target;
      const what = threadId ? { type: "ThreadId", threadId, messageId } : { type: "MeetingData", meetingData: data };
      meeting.call = await registry.createCallAsync({ ...what, callId, localParticipantId: participant, causeId: randomUUID() });
      if (threadId) meeting.call.init({ threadId, messageId, meetingInfo, endpointMetadata: "{}" });
    } catch {
      this.#meeting = null;
      throw new Error("meeting not started");
    }
    this.#note(meeting);
    void this.#join(meeting);
  }

  async #join(meeting) {
    const { call, session, target, expect } = meeting;
    const { service, open, say } = this.#host;
    const byCode = !target.threadId;
    try {
      // without the sound of the app the meeting is still joined, and silent
      await open().catch(() => say("calling: audio hub unavailable"));
      if (session.ended) return;
      const at = { conversationUrl: service };
      if (byCode) await call.subscribeWithMeetingData(randomUUID(), at, { shouldResurrect: "resurrect" });
      else await call.joinCallWithoutCallModality(at, {}, randomUUID());
      if (session.ended) return;
      // no thread is a meeting with a lobby in front, not another meeting
      if (expect && call.threadId && call.threadId !== expect) return void session.finish("mismatch");
      if (this.#asks(meeting)) return;
      if (target.data) call.setMeetingData(target.data);
      // no address: the one the subscription gave
      if (byCode) await call.joinWithMeetingData(randomUUID(), {}, { ...OPTIONS, shouldResurrect: "resurrect" });
      else await call.join({}, { ...OPTIONS }, randomUUID());
      session.mediaUp();
    } catch {
      if (!session.ended) session.finish(meeting.failed ? refusal({ ...meeting.failed, byCode }) : "media");
    } finally {
      this.#follow(meeting);
    }
  }

  // A meeting that wants its recording accepted, or a puzzle solved, before it lets anybody in wants a person: neither is
  // done for the owner. Asked in the meeting, it gets no answer and the meeting goes on.
  #asks(meeting) {
    const { call, session } = meeting;
    if (session.ended || session.answered || !(call.enforceConsentToJoin || call.enableCaptcha)) return false;
    this.#host.say("calling: meeting asks for something only a person can answer");
    return session.finish("refused");
  }

  // The stack is about to send a request: what to call with its answer, null when there is none
  sending(init) {
    const meeting = this.#meeting;
    const body = meeting && json(init?.body);
    const from = body?.participants?.from ?? body?.from;
    if (!meeting || from?.participantId !== meeting.participant) return undefined;
    const muted = body.endpointState?.state?.isMuted;
    if (!body.conversationRequest) return typeof muted === "boolean" ? (r) => meeting.told?.(muted, !!r?.ok) : undefined;
    const stage = body.callInvitation ? "join" : "subscribe";
    // the callbacks of this meeting come on links that name its agent, and can come before the answer
    meeting.agent = /\/callAgent\/([^/]+)\//.exec(body.conversationRequest.links?.conversationEnd ?? "")?.[1] ?? null;
    let over;
    const post = new Promise((resolve) => (over = resolve));
    meeting.posts.add(post);
    return async (r) => {
      const answer = r?.ok ? json(await r.clone().text().catch(() => "")) : null;
      if (r?.ok) {
        meeting.failed = null;
        if (stage === "join") {
          if (answer?.roster) meeting.session.snapshot(answer.roster);
          meeting.session.joined(performance.now());
        } else if (!answer?.conversationController) meeting.failed = { stage, status: 404 };
      } else meeting.failed = { stage, status: r?.status ?? 0 };
      this.#follow(meeting);
      // the stack reads the answer first
      setImmediate(() => {
        meeting.posts.delete(post);
        over();
      });
    };
  }

  // A message of Teams, before the stack has it
  heard(message) {
    const meeting = this.#meeting;
    const path = /\/callAgent\/([^/]+)\/[^/]+\/(?:[^/]+\/)?([a-z]+\/[A-Za-z]+)\/?(?:\?.*)?$/.exec(String(message.url ?? message.path ?? ""));
    if (!meeting || meeting.session.ended || !path || path[1] !== meeting.agent) return;
    const { session } = meeting;
    const body = bodyOf(message);
    switch (path[2]) {
      case "conversation/rosterUpdate":
        session.roster(body);
        break;
      case "call/mediaAnswer":
        meeting.early ||= !!body?.mediaAnswer?.mediaContent?.blob;
        break;
      case "call/acceptance": {
        const a = body?.callAcceptance;
        session.accepted(a?.controllerName === "lobby", !!a?.mediaContent?.blob || meeting.early, performance.now());
        break;
      }
      case "call/end":
      case "conversation/conversationEnd": {
        const number = (v) => (Number.isInteger(v) ? v : 0);
        session.remoteEnd(number(body?.callEnd?.code), number(body?.callEnd?.subCode));
        break;
      }
      default:
        return;
    }
    // after the stack: what follows asks it for the new state
    setImmediate(() => this.#follow(meeting));
  }

  // Twice a second, from the loop of the host
  tick() {
    const meeting = this.#meeting;
    if (!meeting || meeting.reported) return;
    meeting.session.tick(performance.now());
    this.#asks(meeting);
    this.#follow(meeting);
    this.#report(meeting);
  }

  #follow(meeting) {
    const { call, session } = meeting;
    // the stack gave the call up by itself
    if (call.state === DISCONNECTED && !session.ended) {
      const why = call.callEndDiagnosticsInfo ?? {};
      session.remoteEnd(why.callControllerCode ?? 410, why.callControllerSubCode ?? 0);
    }
    this.#note(meeting);
    this.#mute(meeting);
  }

  #note(meeting) {
    const { phase, end } = meeting.session;
    const step = end ?? phase;
    if (step === meeting.step) return;
    meeting.step = step;
    this.#host.say(`calling: meeting ${step}`);
  }

  // Tells Teams the mute it is to know, one at a time
  #mute(meeting) {
    const { call, session } = meeting;
    if (meeting.muting || !TALKING.includes(call.state)) return;
    const on = session.takeMute();
    if (on === null) return;
    meeting.muting = this.#tell(meeting, on)
      .then((ok) => {
        const again = session.muteDone(on, ok);
        if (!ok && !on && session.muted) this.#host.say("calling: meeting unmute refused");
        return again === null ? undefined : wait(again);
      })
      .then(() => {
        meeting.muting = null;
        if (!session.ended) this.#mute(meeting);
      });
  }

  // Whether Teams took it. The stack waits for the answer to the end of a mute by the organizer only: any other is read as
  // it comes (sending)
  async #tell(meeting, on) {
    const { call } = meeting;
    if (on && call.isMuted) return true;
    const byMeeting = !on && call.isServerMuted;
    const told = new Promise((resolve) => (meeting.told = (muted, ok) => muted === on && resolve(ok)));
    let ok = false;
    try {
      ok = (await within((on ? call.mute() : call.unmute()).then(() => true), MUTE_WAIT)) === true;
      if (ok && !byMeeting) ok = (await within(told, MUTE_WAIT)) === true;
    } catch {
      ok = false;
    }
    meeting.told = null;
    // the stack takes a refused unmute for done, and would send no other
    if (!ok && !on && !call.isMuted) await within(call.mute(), MUTE_WAIT).catch(() => undefined);
    return ok;
  }

  #report(meeting) {
    const { session, name, since } = meeting;
    this.#host.emit({ call: { caller: name, since, seen: Date.now(), ringing: false, active: !session.ended, ended: session.ended, answered: session.answered, muted: session.muted, meeting: session.view() } });
    if (!session.ended) return;
    meeting.reported = true;
    this.#host.close();
    meeting.left = this.#leave(meeting);
  }

  // Leaves what the join opened, within the bound of a teardown; the next call can come after it
  async #leave(meeting) {
    const { call } = meeting;
    let late = false;
    const left = async () => {
      await within(Promise.all(meeting.posts), POST_WAIT);
      if (![DISCONNECTING, DISCONNECTED].includes(call.state)) await call.stop(false);
      while (call.state !== DISCONNECTED && !late) await wait(50);
    };
    await within(left().catch(() => undefined), LIMITS.teardown);
    late = true;
    try {
      if (call.state !== DISCONNECTED) {
        this.#host.say("calling: meeting not left in time");
        call.dispose();
      }
      this.#host.registry.deleteCall(call);
    } catch {}
    this.#meeting = null;
  }

  // The worker ends: the meeting with it
  async stop() {
    const meeting = this.#meeting;
    if (!meeting) return;
    meeting.session.leave();
    if (!meeting.reported) this.#report(meeting);
    await meeting.left;
  }

  // What names the meeting that is on: its chat, its code and passcode, its people
  get words() {
    const m = this.#meeting;
    if (!m) return [];
    return [m.name, ...Object.values(m.target.data ?? {}), ...m.session.view().people.map((p) => p.name)].filter((s) => typeof s === "string" && s);
  }
}

// A text of the stack without `words` and without what names a person, a meeting or a place
export function hide(text, words = []) {
  return words
    .reduce((t, s) => t.replaceAll(s, "<hidden>"), String(text))
    .replace(/\b(?:https?|wss?|turns?|stuns?):[^\s"']+/gi, "<url>")
    .replace(/\b\d{1,2}:[^\s"',]+/g, "<id>")
    .replace(/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}/gi, "<uuid>")
    .replace(/\d[\d -]{7,}\d/g, "<number>");
}
