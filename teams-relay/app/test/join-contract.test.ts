// What the phone and the web app agree on to join a meeting: the lists, the replies of the three routes, the meeting of a
// call in progress and the callend event. The Rust side reads the same meeting-replies.json and roster.json.
import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import { post, type Account } from "@/lib/client";
import { joinChat, joinLink, type JoinEffects } from "@/lib/join-flow";
import { chatJoinable, type MeetingNote } from "@/lib/meeting";
import { JOIN_REASONS } from "@/shared/slot-db/commands";
import { CallEnd, MEETING_END_WORDS, MEETING_PHASES, MeetingEnd, MeetingPerson, MeetingView, type RingingCall } from "@/shared/slot-db/state";

const read = (file: string) => JSON.parse(fs.readFileSync(path.join(__dirname, "../webapp-rs/src", file), "utf8")) as unknown;

type Row = { status: number; text?: string; body: { detail?: string; id?: number } };
type Route = { success: Row[]; refusals: Row[] };
type Lists = {
  end_words: string[];
  phases_rust: string[];
  phases_typescript_const: string[];
  meeting_keys: string[];
  people_keys: string[];
  command_reasons: string[];
  reasons_by_entry: Record<string, string[]>;
};
type Replies = { routes: Record<string, Route>; reference_lists: Lists };
const replies = read("routes/meeting-replies.json") as Replies;
const lists = replies.reference_lists;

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

type Step = { expect?: { ui?: { meeting?: unknown } | null } };
const roster = read("calling/meeting/roster.json") as { cases: { steps: Step[] }[] };
const meetings = roster.cases.flatMap((c) => c.steps).map((s) => s.expect?.ui?.meeting).filter((m) => m !== undefined);

describe("the lists", () => {
  it("are the end words, the three card phases, the reasons and the keys the web app sends", () => {
    expect([...MEETING_END_WORDS]).toEqual(lists.end_words);
    expect(MEETING_END_WORDS).toHaveLength(11);
    // the card phases are the session phases of the worker without ended
    expect([...MEETING_PHASES]).toEqual(lists.phases_typescript_const);
    expect([...MEETING_PHASES]).toEqual(lists.phases_rust.filter((p) => p !== "ended"));
    expect(lists.phases_rust).toContain("ended");
    expect([...JOIN_REASONS]).toEqual(lists.command_reasons);
    for (const reasons of Object.values(lists.reasons_by_entry)) for (const r of reasons) expect(JOIN_REASONS).toContain(r);
    expect(Object.keys(MeetingView.shape)).toEqual(lists.meeting_keys);
    expect(Object.keys(MeetingPerson.shape)).toEqual(lists.people_keys);
    for (const word of MEETING_END_WORDS) expect(MeetingEnd.safeParse(word).success, word).toBe(true);
    expect(MeetingEnd.safeParse("ended-ish").success).toBe(false);
  });
});

describe("the replies of the routes", () => {
  // the three bodies the phone reads: the note of a meeting chat, the command a join queued, and a refusal
  const Note = z.object({ live: z.boolean(), ok: z.boolean(), ts: z.number().int(), obs: z.string() });
  const Queued = z.object({ ok: z.literal(true), id: z.number().int(), desktop: z.null() });
  const Refusal = z.object({ detail: z.string().min(1) });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  // a web app that answers every request with this row
  function serve(row: Row) {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify(row.body), { status: row.status })));
  }

  // a join of the phone against it
  async function joined(row: Row, join: (fx: JoinEffects) => Promise<boolean>) {
    serve(row);
    const followed: number[] = [];
    const toasts: unknown[][] = [];
    const fx: JoinEffects = {
      startSound: () => true,
      stopSound: () => undefined,
      post: (path, body, acc) => post<{ id: number }>(path, body, acc),
      follow: async (id) => {
        followed.push(id);
        return { status: "done", result: null };
      },
      toast: (...a) => void toasts.push(a),
      setPlacing: () => undefined,
    };
    return { done: await join(fx), followed, toasts };
  }

  it("parse with the schemas of the phone, the 8 success rows and the 36 refusal rows, and drive the phone as the web app answers", async () => {
    const routes = Object.entries(replies.routes);
    expect(routes.map(([k]) => k).sort()).toEqual(["POST /api/call/join", "POST /api/call/join-link", "POST /api/meeting"]);
    const rows = routes.flatMap(([route, r]) => [...r.success.map((row) => ({ route, row, ok: true })), ...r.refusals.map((row) => ({ route, row, ok: false }))]);
    expect(rows.filter((r) => r.ok)).toHaveLength(8);
    expect(rows.filter((r) => !r.ok)).toHaveLength(36);
    for (const { route, row, ok } of rows) {
      const parsed = !ok ? Refusal.safeParse(row.body) : route === "POST /api/meeting" ? Note.safeParse(row.body) : Queued.safeParse(row.body);
      expect(parsed.success, `${route} ${row.status} ${JSON.stringify(row.body)}`).toBe(true);
      if (ok) expect(row.status).toBe(200);
      else {
        expect([400, 409, 500, 503]).toContain(row.status);
        // the phone shows the detail as it is
        expect(row.body.detail).toBe(row.text);
      }
      if (route === "POST /api/meeting") {
        serve(row);
        if (!ok) {
          await expect(post("/api/meeting", { name: "Weekly sync" }, 2)).rejects.toThrow(row.text);
          continue;
        }
        // the note of the chat decides whether Join is offered: live, a target and a handle
        const note = await post<MeetingNote>("/api/meeting", { name: "Weekly sync" }, 2);
        const offered = chatJoinable({ acc: 2, account, streamUp: true, calls: [], placing: false, chat: { kind: "meeting" }, note, receivedAt: 1_000, now: 6_000 });
        expect(offered, JSON.stringify(row.body)).toBe(note.live && note.ok && note.obs !== "");
        continue;
      }
      const run = await joined(row, (fx) =>
        route === "POST /api/call/join" ? joinChat(fx, 2, "Weekly sync", "0123456789abcdef") : joinLink(fx, 2, "https://teams.microsoft.com/meet/123456789012"),
      );
      if (ok) {
        // the command the web app queued is the one the phone follows
        expect(run.done, route).toBe(true);
        expect(run.followed, route).toEqual([row.body.id]);
      } else {
        expect(run.done, row.text).toBe(false);
        expect(run.followed, row.text).toEqual([]);
        expect(run.toasts, row.text).toEqual([["error", "Meeting not joined", row.text]]);
      }
    }
  });

  it("parse the calls entry with its meeting and the callend entry with their schemas", () => {
    expect(meetings.length).toBeGreaterThanOrEqual(7);
    for (const m of meetings) {
      const parsed = MeetingView.safeParse(m);
      expect(parsed.success, JSON.stringify(m)).toBe(true);
      if (!parsed.success) continue;
      const entry: RingingCall = { acc: 2, caller: "Weekly sync", since: 1_790_000_000_000, active: true, meeting: parsed.data };
      expect(entry.meeting?.phase).toBe((m as { phase: string }).phase);
    }
    // as the web app sends them (state.rs)
    const sent = JSON.parse('{"acc":4,"caller":"Anna","since":1799999990000,"active":true,"meeting":{"phase":"lobby","count":0,"waiting":0,"people":[]}}') as { meeting: unknown };
    expect(MeetingView.safeParse(sent.meeting).success).toBe(true);
    const person = { name: "Anna", muted: true, lobby: false };
    expect(MeetingView.safeParse({ phase: "in", count: 2, waiting: 1, people: [person] }).success).toBe(true);
    // a phase of the card only: the meeting that ended is a callend, never a calls entry
    expect(MeetingView.safeParse({ phase: "ended", end: "left", count: 0, waiting: 0, people: [] }).success).toBe(false);
    expect(MeetingView.safeParse({ phase: "in", count: "2", waiting: 0, people: [] }).success).toBe(false);
    expect(MeetingView.safeParse({ phase: "in", count: 2, waiting: 0, people: [{ name: "Anna" }] }).success).toBe(false);
    for (const end of MEETING_END_WORDS) expect(CallEnd.safeParse({ acc: 4, caller: "Weekly sync", since: 1_799_999_990_000, end }).success, end).toBe(true);
    expect(CallEnd.safeParse({ acc: 4, caller: "Weekly sync", since: 1_799_999_990_000, end: "ghost" }).success).toBe(false);
    expect(CallEnd.safeParse({ acc: 4, caller: "Weekly sync", end: "left" }).success).toBe(false);
  });
});
