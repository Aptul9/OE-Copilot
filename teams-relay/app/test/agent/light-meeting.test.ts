// Meetings and calls of an account without a Teams page: the commands of the app against a worker that answers as told,
// by the rules of the light host in Rust (webapp-rs, src/agent/commands.rs).
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { lightHandlers, runLightCommands } from "@/agent/light/commands";
import type { Light } from "@/agent/light/context";
import { liveTarget, meetingLive } from "@/agent/light/meeting";
import { SlotStore } from "@/agent/store/slot-store";
import { cmdResultKey, meetingKey } from "@/shared/slot-db/state";
import type { CommandType } from "@/shared/slot-db/commands";
import { tempDir } from "../helpers";

const THREAD = "19:meeting_ZmljdGl0aW91cw@thread.v2";
const TENANT = "00000000-0000-4000-8000-000000000001";
const ORGANIZER = "00000000-0000-4000-8000-000000000002";
const LINK = "https://teams.microsoft.com/meet/123456789012?p=LeakMarker77Zq";
const NOW = 1_800_000_000;
const live = (more: object = {}) => ({ awareness_conversationLiveState: JSON.stringify({ status: "Active", expiration: null }), meetingInfo: JSON.stringify({ tenantId: TENANT, organizerId: ORGANIZER }), ...more });

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function setup() {
  const store = SlotStore.open(path.join(tempDir(), "messages.db"));
  store.saveChats([
    { name: "Weekly sync", preview: "", time: "", unread: false, mention: false, muted: false, av: "", kind: "meeting" },
    { name: "Anna Rossi", preview: "", time: "", unread: false, mention: false, muted: false, av: "", kind: "one" },
  ]);
  const calls = { joins: true, ask: vi.fn<(op: string, args: object) => Promise<string | null>>(async () => null), command: vi.fn(async () => true) };
  const l = {
    store,
    calls,
    config: { uploadsDir: "/nowhere" },
    me: { oid: "me", name: "Me" },
    api: { auth: async () => ({ token: "t", region: "emea" }) },
    list: { ids: new Map([["Weekly sync", THREAD], ["Anna Rossi", "19:anna"], ["Team", "19:team"]]), names: new Map(), members: new Map([["19:anna", ["8:orgid:me", "8:orgid:anna"]], ["19:team", ["8:orgid:a", "8:orgid:b"]]]) },
    meetingLink: vi.fn<(input: string) => Promise<string | null>>(async () => LINK),
    signedOut: false,
  };
  let properties: object | null = live();
  const fetched = vi.fn(async (url: string) => (void url, properties ? Response.json({ properties: {}, threadProperties: properties }) : new Response("", { status: 500 })));
  vi.stubGlobal("fetch", fetched);
  vi.spyOn(console, "log").mockImplementation(() => undefined);
  vi.spyOn(console, "error").mockImplementation(() => undefined);
  const handlers = lightHandlers({ list: async () => true, activity: async () => true });
  const run = async (type: CommandType, arg1 = "", args: object = {}, age = 0) => {
    const id = store.enqueue(type, arg1, JSON.stringify(args), null, Math.floor(Date.now() / 1000) - age);
    await runLightCommands(l as unknown as Light, handlers, "all");
    return { status: store.commandStatus(id), reason: (JSON.parse(store.getState(cmdResultKey(id)) || "{}") as { reason?: string }).reason };
  };
  const note = () => JSON.parse(store.getState(meetingKey("Weekly sync")) || "{}") as { live: boolean; ok: boolean; obs: string };
  return { l, store, calls, run, note, fetched, teams: (p: object | null) => (properties = p) };
}

describe("a pasted link", () => {
  it("is fetched once by its input and goes to the worker in its parts, to no row and no log line", async () => {
    const { run, calls, l, store } = setup();
    expect(await run("joinlink", "", { input: "a".repeat(32), audio: true })).toEqual({ status: "done", reason: undefined });
    expect(l.meetingLink).toHaveBeenCalledWith("a".repeat(32));
    expect(calls.ask).toHaveBeenCalledWith("join", { via: "link", target: { code: "123456789012", passcode: "LeakMarker77Zq" } });
    for (const spy of [console.log, console.error]) expect(JSON.stringify(vi.mocked(spy).mock.calls)).not.toMatch(/LeakMarker|123456789012/);
    store.close();
  });

  it("says why it was not joined, as the light host does", async () => {
    const { run, calls, l } = setup();
    l.meetingLink.mockResolvedValueOnce(null);
    expect(await run("joinlink")).toEqual({ status: "failed", reason: "expired" });
    l.meetingLink.mockResolvedValueOnce("https://evil.example/meet/123456789012");
    expect(await run("joinlink")).toEqual({ status: "failed", reason: "bad-link" });
    expect(calls.ask).not.toHaveBeenCalled();
    for (const [refusal, reason] of [["call already active", "busy"], ["bad target", "bad-link"], ["", undefined], ["error", undefined]] as const) {
      calls.ask.mockResolvedValueOnce(refusal);
      expect(await run("joinlink"), refusal).toEqual({ status: "failed", reason });
    }
    calls.joins = false;
    expect(await run("joinlink")).toEqual({ status: "failed", reason: "unsupported" });
  });

  it("is not joined when asked too long ago: its link is not even fetched", async () => {
    const { run, l, calls } = setup();
    expect(await run("joinlink", "", { input: "x" }, 26)).toEqual({ status: "failed", reason: "expired" });
    expect(l.meetingLink).not.toHaveBeenCalled();
    expect(calls.ask).not.toHaveBeenCalled();
    expect(await run("joinlink", "", { input: "x" }, 20)).toMatchObject({ status: "done" });
  });
});

describe("a meeting chat", () => {
  it("is observed and joined by its handle, read again before the join", async () => {
    const { run, note, calls, fetched, teams } = setup();
    expect(await run("meeting", "Weekly sync")).toMatchObject({ status: "done" });
    const { obs } = note();
    expect(note()).toMatchObject({ live: true, ok: true, obs: expect.stringMatching(/^[0-9a-f]{16}$/) });
    expect(fetched.mock.calls[0][0]).toBe(`https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/${encodeURIComponent(THREAD)}?view=msnp24Equivalent`);
    // the same meeting keeps its handle
    await run("meeting", "Weekly sync");
    expect(note().obs).toBe(obs);
    teams(live({ meetingInfo: { tenantId: TENANT, organizerId: ORGANIZER, meetingCode: "123456789012", passcode: "abc123" } }));
    expect(await run("join", "Weekly sync", { obs })).toMatchObject({ status: "done" });
    expect(calls.ask).toHaveBeenCalledWith("join", {
      via: "chat",
      target: { thread: THREAD, tenant: TENANT, organizer: ORGANIZER, data: { meetingCode: "123456789012", passcode: "abc123" } },
      name: "Weekly sync",
      expect: THREAD,
    });
  });

  it("is not joined once it is over, without its ids, by another handle, too late, or when the chat is another one", async () => {
    const { run, note, calls, teams, l } = setup();
    await run("meeting", "Weekly sync");
    const args = { obs: note().obs };
    expect(await run("join", "Weekly sync", { obs: "0123456789abcdef" })).toEqual({ status: "failed", reason: "expired" });
    expect(await run("join", "Weekly sync", {})).toEqual({ status: "failed", reason: "expired" });
    expect(await run("join", "Weekly sync", args, 30)).toEqual({ status: "failed", reason: "expired" });
    teams({});
    expect(await run("join", "Weekly sync", args)).toEqual({ status: "failed", reason: "not-live" });
    teams(null);
    expect(await run("join", "Weekly sync", args)).toEqual({ status: "failed", reason: "not-live" });
    teams(live({ meetingInfo: {} }));
    expect(await run("join", "Weekly sync", args)).toEqual({ status: "failed", reason: "no-target" });
    l.list.ids.set("Weekly sync", "19:meeting_other@thread.v2");
    expect(await run("join", "Weekly sync", args)).toEqual({ status: "failed", reason: "stale-chat" });
    calls.joins = false;
    expect(await run("join", "Weekly sync", args)).toEqual({ status: "failed", reason: "unsupported" });
    expect(calls.ask).not.toHaveBeenCalled();
  });

  it("an observation says what it saw, keeps it when Teams cannot be read, and is cleared where nothing joins", async () => {
    const { run, note, calls, teams, l } = setup();
    await run("meeting", "Weekly sync");
    teams(null);
    expect(await run("meeting", "Weekly sync")).toMatchObject({ status: "failed" });
    expect(note().ok).toBe(true);
    teams(live({ meetingInfo: {} }));
    await run("meeting", "Weekly sync");
    expect(note()).toMatchObject({ live: true, ok: false, obs: "" });
    teams({});
    await run("meeting", "Weekly sync");
    expect(note()).toMatchObject({ live: false, ok: false, obs: "" });
    teams(live());
    await run("meeting", "Weekly sync");
    // the chat became another one while Teams was read
    vi.stubGlobal("fetch", vi.fn(async () => (l.list.ids.set("Weekly sync", "19:other"), Response.json({ threadProperties: live() }))));
    expect(await run("meeting", "Weekly sync")).toMatchObject({ status: "failed" });
    expect(note()).toMatchObject({ live: false, ok: false, obs: "" });
    calls.joins = false;
    expect(await run("meeting", "Weekly sync")).toEqual({ status: "failed", reason: "unsupported" });
    expect(await run("meeting", "Anna Rossi")).toMatchObject({ status: "failed", reason: undefined });
  });
});

describe("whether a meeting is on", () => {
  it.each<[string, object, boolean]>([
    ["nothing", {}, false],
    ["active without an end", { awareness_conversationLiveState: { status: "Active" } }, true],
    ["another state", { awareness_conversationLiveState: { status: "Inactive" } }, false],
    ["until later, in seconds", { "awareness_conversationLiveState:x": { status: "Active", expiration: NOW + 60 } }, true],
    ["until later, in ms as text", { awareness_conversationLiveState: { status: "Active", expiration: String((NOW + 60) * 1000) } }, true],
    ["until before", { awareness_conversationLiveState: { status: "Active", expiration: NOW - 1 } }, false],
    ["until something else", { awareness_conversationLiveState: { status: "Active", expiration: "soon" } }, false],
    ["further down", { a: { b: { awareness_conversationLiveState: '{"status":"Active"}' } } }, true],
    ["a broken text", { awareness_conversationLiveState: "{" }, false],
  ])("%s", (_, p, on) => expect(meetingLive(p, NOW)).toBe(on));

  it("its target is that of a meeting thread with a tenant and an organizer, from either place", () => {
    const ids = { tenantId: TENANT, organizerId: ORGANIZER };
    const on = { awareness_conversationLiveState: { status: "Active" } };
    expect(liveTarget(THREAD, { ...on, meeting: JSON.stringify(ids) }, NOW)).toEqual({ thread: THREAD, tenant: TENANT, organizer: ORGANIZER });
    expect(liveTarget(THREAD, { ...on, meetingInfo: { tenantId: TENANT }, meeting: { organizerId: ORGANIZER } }, NOW)).toMatchObject({ organizer: ORGANIZER });
    expect(liveTarget(THREAD, { meeting: ids }, NOW)).toBeNull();
    expect(liveTarget("19:team@thread.v2", { ...on, meeting: ids }, NOW)).toBeNull();
    expect(liveTarget(THREAD, { ...on, meeting: { ...ids, tenantId: "contoso" } }, NOW)).toBeNull();
  });
});

describe("a call", () => {
  it("goes to the other person of a 1:1 chat, and says why it was not placed", async () => {
    const { run, calls, l } = setup();
    expect(await run("call", "Anna Rossi", { audio: true })).toMatchObject({ status: "done" });
    expect(calls.ask).toHaveBeenCalledWith("call", { thread: "19:anna", peer: "8:orgid:anna", name: "Anna Rossi" });
    expect(await run("call", "Anna Rossi", {}, 25)).toEqual({ status: "failed", reason: "late" });
    expect(await run("call", "Nobody")).toEqual({ status: "failed", reason: "not-listed" });
    expect(await run("call", "Team")).toEqual({ status: "failed", reason: "not-one" });
    calls.ask.mockResolvedValueOnce("call already active").mockResolvedValueOnce("");
    expect(await run("call", "Anna Rossi")).toEqual({ status: "failed", reason: "busy" });
    expect(await run("call", "Anna Rossi")).toEqual({ status: "failed", reason: "no-call" });
    Object.assign(l, { calls: undefined });
    expect(await run("call", "Anna Rossi")).toEqual({ status: "failed", reason: "no-call" });
  });

  it("an answer asked too long ago is not given", async () => {
    const { run, calls } = setup();
    expect(await run("answer", "Anna Rossi", { since: 5, audio: true }, 40)).toMatchObject({ status: "failed" });
    expect(calls.command).not.toHaveBeenCalled();
    expect(await run("answer", "Anna Rossi", { since: 5, audio: true })).toMatchObject({ status: "done" });
    expect(calls.command).toHaveBeenCalledWith("answer", { since: 5, audio: true });
  });

  it("the calls and the joins have a lane of their own, beside the messages", async () => {
    const { l, store, calls } = setup();
    const seen: string[] = [];
    const handler = (name: string) => async () => (seen.push(name), "done" as const);
    const types: CommandType[] = ["send", "call", "answer", "mute", "hangup", "join", "joinlink", "meeting"];
    for (const t of types) store.enqueue(t);
    const handlers = Object.fromEntries(types.map((t) => [t, handler(t)]));
    await runLightCommands(l as unknown as Light, handlers, "calls");
    expect(seen).toEqual(["call", "answer", "mute", "hangup", "join", "joinlink"]);
    await runLightCommands(l as unknown as Light, handlers, "other");
    expect(seen.slice(6)).toEqual(["send", "meeting"]);
    expect(calls.ask).not.toHaveBeenCalled();
  });
});
