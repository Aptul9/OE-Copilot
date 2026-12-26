import fs from "node:fs";
import { describe, expect, it } from "vitest";
import { endOf, joinArgs, LIMITS, Roster, Session } from "../../scripts/calling-meeting.mjs";
import { MEETING_END_WORDS } from "@/shared/slot-db/state";

// The cases of the Rust worker (webapp-rs/src/calling/meeting/roster.json) on the session of the Node one.
/* eslint-disable @typescript-eslint/no-explicit-any */
type Step = { n: number; t?: number; op: string; body?: any; snapshot?: any; expect: Record<string, any> };
const file = JSON.parse(fs.readFileSync(new URL("../../webapp-rs/src/calling/meeting/roster.json", import.meta.url), "utf8")) as { meta: { own_mri: string }; cases: { id: string; steps: Step[] }[] };
const OWN = file.meta.own_mri;
const stepsOf = (id: string) => file.cases.find((c) => c.id.startsWith(`${id}-`))!.steps;
const people = (list: { name: string; muted: boolean; lobby: boolean }[]) => list.map((p) => `${p.name}|${p.muted}|${p.lobby}`).sort();
// the answer of an acceptance and its keepalive are the calling stack's, not the session's
const OF_THE_STACK = ["answer_held", "answer_replaced", "keepalive_period_s"];

function checkView(view: any, want: Record<string, any>, at: string) {
  for (const [k, v] of Object.entries(want)) {
    if (k === "people") expect(people(view.people), `${at} people`).toEqual(people(v));
    else expect(view[k], `${at} ${k}`).toEqual(v);
  }
}

// Plays the case up to step `last`; every key it expects is read, or the case fails
function play(id: string, last = Infinity) {
  let s = new Session(OWN, 0);
  for (const step of stepsOf(id).filter((x) => x.n <= last)) {
    const at = `${id} step ${step.n}`;
    const now = (step.t ?? 0) * 1000;
    const wasIn = s.phase === "in";
    let out: unknown;
    switch (step.op) {
      case "command_join": s = new Session(OWN, now); break;
      case "roster_update": out = s.roster(step.body); break;
      case "join_post_ok": s.joined(now); break;
      case "join_post_ok_with_snapshot": s.snapshot(step.snapshot); s.joined(now); break;
      case "acceptance": out = s.accepted(step.body.callAcceptance.controllerName === "lobby", !!step.body.callAcceptance.mediaContent?.blob, now); break;
      case "tick": out = s.tick(now); break;
      case "remote_end": out = s.remoteEnd(step.body.callEnd.code, step.body.callEnd.subCode); break;
      case "take_server_mute": out = s.takeMute(); break;
      default: throw new Error(`${at}: op ${step.op}`);
    }
    if (last !== Infinity) continue;
    const view = s.view();
    for (const [layer, want] of Object.entries(step.expect)) {
      if (layer === "ui") checkView(view, want.meeting ?? {}, at);
      else if (layer === "session_view") checkView(view, want, at);
      else if (layer === "phone_event") expect(s.end, at).toBe(want.end);
      else if (layer === "roster") {
        const { own_lobby, changed, ...rest } = want;
        checkView(view, rest, at);
        if (own_lobby !== undefined) expect(s.phase === "lobby", `${at} own_lobby`).toBe(own_lobby);
        if (changed !== undefined) expect(out, `${at} changed`).toBe(changed);
      } else if (layer === "session") {
        for (const [k, v] of Object.entries(want).filter(([k]) => !OF_THE_STACK.includes(k))) {
          const here = `${at} ${k}`;
          if (k === "phase" || k === "answered" || k === "ended" || k === "end") expect(s[k], here).toBe(v);
          else if (k === "wanted_muted") expect(s.muted, here).toBe(v);
          else if (k === "effective_muted") expect(s.silent, here).toBe(v);
          else if (k === "admitted") expect(!wasIn && s.phase === "in", here).toBe(v);
          else if (k === "update_changed") expect(out, here).toBe(v);
          else if (k === "accept") expect(out, here).toBe(v === "apply");
          else if (k === "tick" || k === "returned") expect(out, here).toBe(false);
          else if (k === "value") expect(out, here).toBe(v);
          else if (k === "server_mute_due") {
            const due = s.takeMute();
            expect(due !== null, here).toBe(v);
            // as it was: nobody was told
            s = play(id, step.n);
          } else if (k === "acceptance_deadline_t") {
            const again = play(id, step.n);
            if (v === null) expect(again.tick(100_000_000), here).toBe(false);
            else expect([again.tick((v as number) * 1000 - 1), again.tick((v as number) * 1000), again.end], here).toEqual([false, true, "timeout"]);
          } else throw new Error(`${here} is not read`);
        }
      } else throw new Error(`${at}: layer ${layer}`);
    }
  }
  return s;
}

describe("the session of a meeting, by the cases of the Rust worker", () => {
  it.each(["S1", "S2", "S3", "S4", "S5", "S6"])("%s", (id) => {
    play(id);
  });

  it.each(["R1", "R2", "R3", "R4", "R5"])("%s", (id) => {
    const roster = new Roster();
    for (const step of stepsOf(id)) {
      const at = `${id} step ${step.n}`;
      const changed = roster.apply(step.body ?? step.snapshot, step.op === "apply_snapshot");
      const { own_lobby, changed: wantChanged, ...rest } = step.expect.roster;
      checkView(roster.view(OWN), rest, at);
      if (own_lobby !== undefined) expect(roster.inLobby(OWN), `${at} own_lobby`).toBe(own_lobby);
      if (wantChanged !== undefined) expect(changed, `${at} changed`).toBe(wantChanged);
    }
  });
});

const own = (version: number, serverMuted: boolean) => ({ sequenceNumber: version, participants: { [OWN]: { version, state: "active", endpoints: { ep1: { call: { mediaStreams: [{ type: "audio", serverMuted }] }, endpointState: { state: { isMuted: false } } } } } } });

describe("the mute of a meeting", () => {
  it("opens the microphone once this account is in, Teams took the unmute and the sound is up", () => {
    const s = new Session(OWN, 0);
    s.setMuted(false);
    expect([s.muted, s.silent, s.takeMute()]).toEqual([false, true, null]);
    s.accepted(true, true, 0);
    s.mediaUp();
    expect([s.phase, s.silent, s.takeMute()]).toEqual(["lobby", true, null]);
    s.roster(own(1, false));
    expect([s.phase, s.silent]).toEqual(["in", true]);
    expect([s.takeMute(), s.takeMute(), s.silent]).toEqual([false, null, true]);
    s.muteDone(false, true);
    expect(s.silent).toBe(false);
    s.setMuted(true);
    expect([s.silent, s.takeMute()]).toEqual([true, true]);
  });

  it("tries a refused unmute three times more and then stays muted", () => {
    const s = new Session(OWN, 0);
    s.setMuted(false);
    s.accepted(false, true, 0);
    s.mediaUp();
    const tries = [1, 2, 3, 4].map(() => [s.takeMute(), s.muteDone(false, false)]);
    expect(tries).toEqual([[false, LIMITS.muteRetry], [false, LIMITS.muteRetry], [false, LIMITS.muteRetry], [false, null]]);
    expect([s.muted, s.silent, s.takeMute()]).toEqual([true, true, null]);
    s.setMuted(false);
    expect(s.takeMute()).toBe(false);
  });

  it("follows a mute of the organizer once each time", () => {
    const s = new Session(OWN, 0);
    s.setMuted(false);
    s.accepted(false, true, 0);
    s.mediaUp();
    s.takeMute();
    s.muteDone(false, true);
    s.roster(own(3, true));
    expect([s.muted, s.silent, s.takeMute()]).toEqual([true, true, null]);
    s.setMuted(false);
    expect(s.takeMute()).toBe(false);
    s.muteDone(false, true);
    s.roster(own(4, true));
    expect(s.silent).toBe(false);
    s.roster(own(5, false));
    s.roster(own(6, true));
    expect(s.silent).toBe(true);
  });
});

describe("the ends of a meeting", () => {
  it.each([
    [0, 4097, false, "ended"], [0, 5030, true, "ended"], [0, 5000, false, "removed"], [0, 5300, false, "removed"], [0, 5000, true, "denied"], [0, 5300, true, "denied"],
    [0, 0, false, "ended"], [603, 0, true, "denied"], [500, 10603, true, "denied"], [603, 0, false, "error"], [410, 0, false, "media"], [487, 0, false, "ended"], [500, 0, false, "error"],
  ])("code %d %d, in the lobby %s: %s", (code, sub, lobby, end) => {
    expect(endOf(code, sub, lobby)).toBe(end);
    expect(MEETING_END_WORDS as readonly string[]).toContain(end);
  });

  it("ends by its clocks: the start, the acceptance and the lobby", () => {
    const start = new Session(OWN, 0);
    expect([start.tick(59_999), start.tick(60_000), start.end]).toEqual([false, true, "timeout"]);
    const accept = new Session(OWN, 0);
    accept.joined(59_000);
    expect([accept.tick(103_999), accept.tick(104_000)]).toEqual([false, true]);
    const lobby = new Session(OWN, 0);
    lobby.accepted(true, true, 5000);
    lobby.joined(6000);
    expect([lobby.tick(1_804_999), lobby.tick(1_805_000), lobby.answered]).toEqual([false, true, false]);
    const inside = new Session(OWN, 0);
    inside.accepted(false, true, 0);
    inside.joined(0);
    expect(inside.tick(36_000_000)).toBe(false);
  });

  it("leaves as cancelled before the meeting and as left in it, and ends once", () => {
    const s = new Session(OWN, 0);
    expect([s.leave(), s.leave(), s.end, s.remoteEnd(0, 0), s.end]).toEqual([true, false, "cancelled", false, "cancelled"]);
    const inside = new Session(OWN, 0);
    inside.accepted(false, true, 0);
    inside.leave();
    expect(inside.view()).toEqual({ count: 0, people: [], phase: "ended", waiting: 0, end: "left" });
    expect(inside.answered).toBe(true);
  });
});

describe("the arguments of a join", () => {
  const ids = { thread: "19:meeting_ZmljdGl0aW91cw@thread.v2", tenant: "00000000-0000-4000-8000-000000000001", organizer: "00000000-0000-4000-8000-000000000002" };
  const code = { code: "123456789012", passcode: "abc123" };

  it("takes a code from a link and the ids from a chat", () => {
    expect(joinArgs({ via: "link", target: code })).toEqual({ target: { data: { meetingCode: code.code, passcode: code.passcode } }, expect: undefined, name: "Teams meeting" });
    expect(joinArgs({ via: "link", target: { code: code.code, passcode: null } })?.target).toEqual({ data: { meetingCode: code.code } });
    expect(joinArgs({ via: "chat", expect: ids.thread, name: "Weekly", target: ids })).toEqual({
      target: { threadId: ids.thread, messageId: "0", meetingInfo: { organizerId: ids.organizer, tenantId: ids.tenant }, data: null }, expect: ids.thread, name: "Weekly",
    });
    expect(joinArgs({ via: "link", target: { ...ids, thread: "19:abc@thread.tacv2;messageid=1700000000000" } })?.target).toMatchObject({ threadId: "19:abc@thread.tacv2", messageId: "1700000000000" });
  });

  // the refusals of the_join_command_refuses_what_it_cannot_start_and_starts_nothing (webapp-rs/src/calling/serve.rs)
  it.each([
    ["a code too short", { via: "link", target: { code: "12" } }],
    ["a passcode that is no text", { via: "link", target: { code: code.code, passcode: 5 } }],
    ["no target", { via: "link", target: null }],
    ["a name over 200 characters", { via: "link", target: code, name: "n".repeat(201) }],
    ["an expect that is no meeting thread", { via: "chat", target: ids, expect: "19:aaaaaaaaaaaaaaaa@thread.v2" }],
    ["chat without expect", { via: "chat", target: ids }],
    ["link with expect", { via: "link", target: code, expect: ids.thread }],
    ["a way in that does not exist", { via: "mail", target: ids, expect: ids.thread }],
    ["a tenant that is no id", { via: "chat", target: { ...ids, tenant: "x" }, expect: ids.thread }],
  ])("refuses %s", (_, m) => {
    expect(joinArgs(m)).toBeNull();
  });

  it("takes a name of 200 characters", () => {
    expect(joinArgs({ via: "link", target: code, name: "n".repeat(200) })?.name).toHaveLength(200);
  });
});
