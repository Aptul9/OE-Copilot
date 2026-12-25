// What the phone says of a meeting: the line and the title of its card, the notice of an end, and when Join is offered
// on a chat and on a pasted link. The cards and the notices are checked against roster.json, which the Rust side reads.
import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import type { Account, RingingCall } from "@/lib/client";
import { callTitle, chatJoinable, endNotice, linkJoinable, phaseLine, type ChatJoinOptions, type MeetingNote } from "@/lib/meeting";
import { MEETING_END_WORDS, MeetingView, type MeetingEnd } from "@/shared/slot-db/state";

type Ui = { card_title?: string; phase_line?: string; meeting?: unknown };
type PhoneEvent = { end: string; notice: { title: string; body: string } };
type Step = { expect?: { ui?: Ui | null; phone_event?: PhoneEvent | null } };
const roster = JSON.parse(fs.readFileSync(path.join(__dirname, "../webapp-rs/src/calling/meeting/roster.json"), "utf8")) as { cases: { steps: Step[] }[] };
const steps = roster.cases.flatMap((c) => c.steps);
const cards = steps.map((s) => s.expect?.ui).filter((u): u is Ui => !!u && !!u.meeting);
const events = steps.map((s) => s.expect?.phone_event).filter((e): e is PhoneEvent => !!e);

const view = (phase: MeetingView["phase"], count = 0, waiting = 0): MeetingView => ({ phase, count, waiting, people: [] });

describe("the card of a meeting", () => {
  it("says where the meeting is and how many people are in it", () => {
    expect(phaseLine(view("joining"))).toBe("Joining the meeting");
    expect(phaseLine(view("lobby"))).toBe("Waiting to be let in");
    expect(phaseLine(view("in", 0))).toBe("In the meeting");
    expect(phaseLine(view("in", 1))).toBe("1 person");
    expect(phaseLine(view("in", 7))).toBe("7 people");
    expect(phaseLine(view("in", 7, 3))).toBe("7 people, 3 waiting");
    expect(phaseLine(view("in", 1, 1))).toBe("1 person, 1 waiting");
    expect(phaseLine(view("in", 0, 2))).toBe("In the meeting, 2 waiting");
    // before the meeting the line carries no count, whoever waits
    expect(phaseLine(view("lobby", 4, 5))).toBe("Waiting to be let in");
    expect(phaseLine(view("joining", 4, 5))).toBe("Joining the meeting");
    // a view that carries no count or no waiting number reads as zero
    expect(phaseLine({ phase: "in", people: [] } as unknown as MeetingView)).toBe("In the meeting");
    expect(phaseLine({ phase: "in", count: 2, people: [] } as unknown as MeetingView)).toBe("2 people");
    expect(cards.filter((u) => u.phase_line).length).toBeGreaterThanOrEqual(7);
    for (const u of cards) if (u.phase_line) expect(phaseLine(MeetingView.parse(u.meeting))).toBe(u.phase_line);
  });

  it("titles the card with the phase and the name of the chat, or Teams meeting for a link", () => {
    expect(callTitle("Weekly sync", view("joining"))).toBe("Joining Weekly sync");
    expect(callTitle("Weekly sync", view("lobby"))).toBe("Waiting in the lobby of Weekly sync");
    expect(callTitle("Weekly sync", view("in", 3))).toBe("In meeting Weekly sync");
    expect(callTitle("Teams meeting", view("joining"))).toBe("Joining Teams meeting");
    expect(callTitle("", view("lobby"))).toBe("Waiting in the lobby of Teams meeting");
    expect(cards.filter((u) => u.card_title).length).toBeGreaterThanOrEqual(5);
    for (const u of cards) if (u.card_title) expect(callTitle("Weekly sync", MeetingView.parse(u.meeting))).toBe(`${u.card_title} Weekly sync`);
  });

  it("gives a notice for every end but the ones the user made", () => {
    const notices: Record<string, [string, string]> = {
      ended: ["The meeting ended", "The meeting is over."],
      removed: ["Removed from the meeting", "The organizer removed you."],
      denied: ["Not let in", "The organizer did not admit you."],
      "not-found": ["Meeting not found", "Teams has no meeting for this link, or its passcode is wrong."],
      mismatch: ["Meeting not joined", "Teams answered with another meeting than the one shown."],
      refused: ["Meeting not joined", "Teams refused the join."],
      media: ["Meeting audio lost", "The sound of the meeting could not be set up."],
      timeout: ["Meeting not joined", "Teams did not answer in time."],
      error: ["Meeting not joined", "Something went wrong: try again."],
    };
    expect(MEETING_END_WORDS).toHaveLength(11);
    for (const end of MEETING_END_WORDS) {
      const want = notices[end];
      expect(endNotice(end), end).toEqual(want ? { title: want[0], description: want[1] } : null);
    }
    expect(endNotice("left")).toBeNull();
    expect(endNotice("cancelled")).toBeNull();
    expect(events.length).toBeGreaterThanOrEqual(2);
    for (const e of events) expect(endNotice(e.end as MeetingEnd), e.end).toEqual({ title: e.notice.title, description: e.notice.body });
  });
});

const account: Account = {
  slot: 2,
  name: "Test User",
  email: "test.user@contoso.example",
  tenant: "Contoso Srl",
  av: "",
  presence: "",
  teams: "ok",
  overall: "green",
  stopped: false,
  unread: 0,
  unreadActivity: [],
  missedCalls: [],
  activityIds: [],
  added: 1790000000,
  desktop: "",
  checkEvery: 0,
  checked: 0,
  checkResult: "",
  nextCheck: 0,
  checking: false,
  relay: false,
  host: "",
  relaySeen: 0,
  callAudio: true,
  light: true,
  refreshing: false,
  callJoin: true,
};
const now = 1_790_000_100_000;
const note: MeetingNote = { live: true, ok: true, ts: now / 1000 - 5, obs: "0123456789abcdef" };
const MIN10 = 600;
const call = (acc: number, active = true): RingingCall => ({ acc, caller: "Anna Rossi", since: 1, active });
const chatBase: ChatJoinOptions = { acc: 2, account, streamUp: true, calls: [], placing: false, chat: { kind: "meeting" }, note, receivedAt: now - 5_000, now };
const linkBase = { acc: 2, account, streamUp: true, calls: [] as RingingCall[], placing: false };

// the account rules both entries share: what each breaks, with the reason in the message
const accountBreaks: [string, Partial<typeof linkBase>][] = [
  ["no account selected", { acc: 0 }],
  ["another account than the one selected", { acc: 3 }],
  ["no summary of the account", { account: undefined }],
  ["callJoin false, whatever the call sound", { account: { ...account, callJoin: false, callAudio: true } }],
  ["callJoin missing, whatever the call sound", { account: { ...account, callJoin: undefined, callAudio: true } }],
  ["a browser account of the server", { account: { ...account, light: false } }],
  ["a stopped account", { account: { ...account, stopped: true } }],
  ["an account checked every N hours", { account: { ...account, checkEvery: 3600 } }],
  ["a check running", { account: { ...account, checking: true } }],
  ["its browser refreshing", { account: { ...account, refreshing: true } }],
  ["an account on another computer whose relay does not join", { account: { ...account, light: false, relay: true, callJoin: false } }],
  ["a shared Microsoft account", { account: { ...account, shared: "oe" } }],
  ["the stream unavailable", { streamUp: false }],
  ["a call in progress on the account", { calls: [call(2)] }],
  ["a call ringing on the account", { calls: [call(2, false)] }],
  ["a call or a join being placed", { placing: true }],
];

describe("Join on a chat", () => {
  it("is offered for an account that can join, a meeting chat and a fresh live note with a handle", () => {
    expect(chatJoinable(chatBase)).toBe(true);
    // a call on another account does not matter
    expect(chatJoinable({ ...chatBase, calls: [call(3)] })).toBe(true);
    // a note is fresh for 120 s from when the phone received it, whatever the clock of the web app says
    expect(chatJoinable({ ...chatBase, receivedAt: now - 120_000 })).toBe(true);
    expect(chatJoinable({ ...chatBase, receivedAt: now - 121_000 })).toBe(false);
    expect(chatJoinable({ ...chatBase, note: { ...note, ts: now / 1000 + MIN10 } })).toBe(true);
    expect(chatJoinable({ ...chatBase, note: { ...note, ts: now / 1000 - MIN10 } })).toBe(true);
    expect(chatJoinable({ ...chatBase, receivedAt: now - 121_000, note: { ...note, ts: now / 1000 + MIN10 } })).toBe(false);
    for (const [why, o] of accountBreaks) expect(chatJoinable({ ...chatBase, ...o }), why).toBe(false);
    const chatBreaks: [string, Partial<ChatJoinOptions>][] = [
      ["a group chat", { chat: { kind: "group" } }],
      ["a 1:1 chat", { chat: { kind: "one" } }],
      ["no chat", { chat: undefined }],
      ["no note", { note: null }],
      ["a meeting not live", { note: { ...note, live: false } }],
      ["no target to join from", { note: { ...note, ok: false } }],
      ["no handle", { note: { ...note, obs: "" } }],
      ["a note received 121 s ago", { receivedAt: now - 121_000 }],
    ];
    for (const [why, o] of chatBreaks) expect(chatJoinable({ ...chatBase, ...o }), why).toBe(false);
  });
});

describe("Join on a pasted link", () => {
  it("follows the same account rules and needs no chat and no note", () => {
    expect(linkJoinable(linkBase)).toBe(true);
    expect(linkJoinable({ ...linkBase, calls: [call(3)] })).toBe(true);
    // an account on another computer, once its relay says it joins
    expect(linkJoinable({ ...linkBase, account: { ...account, light: false, relay: true } })).toBe(true);
    for (const [why, o] of accountBreaks) expect(linkJoinable({ ...linkBase, ...o }), why).toBe(false);
  });
});
