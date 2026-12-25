// What the page does with the meeting side of the event stream and of the web app: one toast for a meeting that ended, the
// poll of the meeting chat on screen with its bounded follow-ups after a cold open, and the banner of a join on its way.
import { afterEach, describe, expect, it, vi } from "vitest";
import { joinChat, type JoinEffects } from "@/lib/join-flow";
import { CallEndToasts, MeetingPoller, placingAfter, placingSet, type PollTarget } from "@/lib/meeting-feed";
import { MEETING_POLL_MS, type MeetingNote } from "@/lib/meeting";
import type { MeetingEnd } from "@/shared/slot-db/state";

afterEach(() => vi.useRealTimers());

const end = (acc: number, since: number, word: MeetingEnd) => ({ acc, caller: "Weekly sync", since, end: word });

describe("the toasts of a meeting that ended", () => {
  it("raises one for each meeting, however many events repeat it, and none for the ends the user made", () => {
    const shown: { title: string; description: string; end: string }[] = [];
    const toasts = new CallEndToasts((notice, word) => shown.push({ ...notice, end: word }));
    toasts.update([end(2, 100, "denied")]);
    expect(shown).toEqual([{ title: "Not let in", description: "The organizer did not admit you.", end: "denied" }]);
    // the event stream sends the list again while the meeting is younger than 10 s, alone or with another
    toasts.update([end(2, 100, "denied")]);
    toasts.update([end(2, 100, "denied"), end(3, 100, "removed")]);
    expect(shown.map((s) => s.end)).toEqual(["denied", "removed"]);
    toasts.update([end(2, 100, "denied"), end(3, 100, "removed"), end(2, 200, "timeout")]);
    expect(shown.map((s) => s.end)).toEqual(["denied", "removed", "timeout"]);
    // the user's own leave and cancel tell nothing, and are not raised later either
    toasts.update([end(2, 300, "left"), end(2, 301, "cancelled")]);
    toasts.update([end(2, 300, "left"), end(2, 301, "cancelled")]);
    expect(shown).toHaveLength(3);
    // what is not an entry, or has a word of no list, is ignored
    toasts.update(null);
    toasts.update("denied");
    toasts.update([{ acc: 2, since: 400, end: "ghost" }, { acc: "2", since: 401, end: "denied" }, null]);
    expect(shown).toHaveLength(3);
  });
});

const note = (obs: string, ts = 1_790_000_000): MeetingNote => ({ live: true, ok: obs !== "", ts, obs });
const meeting: PollTarget = { acc: 2, chat: "Weekly sync", kind: "meeting", visible: true, available: true };

// a web app that answers each read with the next of `replies`, then with `last`, and keeps who asked
function app(replies: MeetingNote[], last: MeetingNote) {
  const asked: [string, number][] = [];
  const read = async (chat: string, acc: number) => {
    asked.push([chat, acc]);
    return replies.shift() ?? last;
  };
  return { asked, read };
}

describe("the poll of a meeting chat", () => {
  it("runs every 30 s while a meeting chat is open on a visible page, and stops on a switch of account or chat", async () => {
    vi.useFakeTimers();
    expect(MEETING_POLL_MS).toBe(30_000);
    const { asked, read } = app([], note("0123456789abcdef"));
    const notes: (MeetingNote | null)[] = [];
    const poller = new MeetingPoller({ read, onNote: (n) => notes.push(n) });
    // nothing to poll: another kind of chat, a page that is hidden, no account, an account that cannot join
    const idles: Partial<PollTarget>[] = [{ kind: "group" }, { kind: "one" }, { visible: false }, { acc: 0 }, { available: false }];
    for (const idle of idles) {
      poller.watch({ ...meeting, ...idle });
      await vi.advanceTimersByTimeAsync(120_000);
    }
    poller.watch(null);
    expect(asked).toHaveLength(0);

    poller.watch(meeting);
    expect(asked).toEqual([["Weekly sync", 2]]);
    await vi.advanceTimersByTimeAsync(29_999);
    expect(asked).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(asked).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(asked).toHaveLength(3);
    // told again the same, it goes on as it was
    poller.watch({ ...meeting });
    await vi.advanceTimersByTimeAsync(0);
    expect(asked).toHaveLength(3);

    // hidden: stopped, and its note dropped
    poller.watch({ ...meeting, visible: false });
    expect(notes.at(-1)).toBeNull();
    expect(poller.latest()).toBeNull();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(asked).toHaveLength(3);
    poller.watch(meeting);
    expect(asked).toHaveLength(4);

    // another account: the poll of the first is gone, the new one starts at once
    poller.watch({ ...meeting, acc: 3 });
    expect(asked).toHaveLength(5);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(asked.slice(4).map((a) => a[1])).toEqual([3, 3, 3]);
    // another chat
    poller.watch({ ...meeting, acc: 3, chat: "Other meeting" });
    expect(asked.at(-1)).toEqual(["Other meeting", 3]);
    const before = asked.length;
    await vi.advanceTimersByTimeAsync(30_000);
    expect(asked.slice(before)).toEqual([["Other meeting", 3]]);
    // a chat that is no meeting, then nothing
    poller.watch({ ...meeting, acc: 3, chat: "Anna Rossi", kind: "one" });
    const stopped = asked.length;
    await vi.advanceTimersByTimeAsync(120_000);
    expect(asked).toHaveLength(stopped);

    // a reply that comes after the poll stopped lands nowhere
    let late: (n: MeetingNote) => void = () => undefined;
    const slow = new MeetingPoller({ read: () => new Promise<MeetingNote>((resolve) => (late = resolve)), onNote: (n) => notes.push(n) });
    const seen = notes.length;
    slow.watch(meeting);
    slow.watch(null);
    late(note("ffffffffffffffff"));
    await vi.advanceTimersByTimeAsync(0);
    expect(slow.latest()).toBeNull();
    expect(notes).toHaveLength(seen);
  });
});

describe("a cold open and a join on its way", () => {
  it("polls again at 1.5 s, 3 s and 6 s while the reply has no handle, then every 30 s; a tap takes the handle of the latest reply", async () => {
    vi.useFakeTimers();
    const at = (ms: number) => vi.advanceTimersByTimeAsync(ms);
    // the web app has nothing to say yet: three bounded follow-ups, no more
    const cold = app([], note(""));
    const bare = new MeetingPoller({ read: cold.read, onNote: () => undefined });
    bare.watch(meeting);
    expect(cold.asked).toHaveLength(1);
    await at(1_499);
    expect(cold.asked).toHaveLength(1);
    await at(1);
    expect(cold.asked).toHaveLength(2);
    await at(1_500);
    expect(cold.asked).toHaveLength(3);
    await at(3_000);
    expect(cold.asked).toHaveLength(4);
    await at(29_999);
    expect(cold.asked).toHaveLength(4);
    await at(1);
    expect(cold.asked).toHaveLength(5);
    await at(30_000);
    expect(cold.asked).toHaveLength(6);
    bare.watch(null);

    // another chat starts its own series: its first follow-up comes 1.5 s after its first read, not after the 30 s
    // cadence the series of the first one had reached
    const moved = app([], note(""));
    const sw = new MeetingPoller({ read: moved.read, onNote: () => undefined });
    sw.watch(meeting);
    await at(3_000);
    expect(moved.asked).toHaveLength(3);
    sw.watch({ ...meeting, chat: "Other meeting" });
    expect(moved.asked).toHaveLength(4);
    await at(1_499);
    expect(moved.asked).toHaveLength(4);
    await at(1);
    expect(moved.asked).toHaveLength(5);
    expect(moved.asked.at(-1)).toEqual(["Other meeting", 2]);
    sw.watch(null);

    // the handle comes with the second reply: the cadence is 30 s from there, and the tap takes the newest handle
    const warm = app([note(""), note("aaaaaaaaaaaaaaaa"), note("bbbbbbbbbbbbbbbb"), note("")], note(""));
    const poller = new MeetingPoller({ read: warm.read, onNote: () => undefined });
    poller.watch(meeting);
    await at(0);
    expect(poller.latest()?.obs).toBe("");
    await at(1_500);
    expect(warm.asked).toHaveLength(2);
    expect(poller.latest()?.obs).toBe("aaaaaaaaaaaaaaaa");
    await at(29_999);
    expect(warm.asked).toHaveLength(2);
    await at(1);
    expect(warm.asked).toHaveLength(3);
    expect(poller.latest()?.obs).toBe("bbbbbbbbbbbbbbbb");
    // a later reply without a handle is no cold open: the next poll is the 30 s one
    await at(30_000);
    expect(warm.asked).toHaveLength(4);
    expect(poller.latest()?.obs).toBe("");
    await at(29_999);
    expect(warm.asked).toHaveLength(4);
    poller.watch(null);

    // the banner of a join goes when the account shows the call in progress, and when the request fails
    const mine = { acc: 2, name: "Weekly sync", join: true };
    expect(placingAfter(mine, [])).toEqual(mine);
    expect(placingAfter(mine, [{ acc: 2, caller: "Weekly sync", since: 1 }])).toEqual(mine);
    expect(placingAfter(mine, [{ acc: 3, caller: "Anna Rossi", since: 1, active: true }])).toEqual(mine);
    expect(placingAfter(mine, [{ acc: 2, caller: "Weekly sync", since: 1, active: true }])).toBeNull();
    expect(placingAfter(null, [{ acc: 2, caller: "Weekly sync", since: 1, active: true }])).toBeNull();
    // a clear that names its join applies only while the banner is still that join
    const call = { acc: 2, name: "Weekly sync" };
    const other = { acc: 2, name: "Other meeting", join: true };
    expect(placingSet(mine, null, mine)).toBeNull();
    expect(placingSet(call, null, mine)).toEqual(call);
    expect(placingSet(other, null, mine)).toEqual(other);
    expect(placingSet(null, null, mine)).toBeNull();
    expect(placingSet({ ...mine, acc: 3 }, null, mine)).toEqual({ ...mine, acc: 3 });
    expect(placingSet(mine, other)).toEqual(other);
    expect(placingSet(null, mine)).toEqual(mine);
    const placing: unknown[][] = [];
    const toasts: unknown[][] = [];
    const fx: JoinEffects = {
      startSound: () => true,
      stopSound: () => undefined,
      post: async () => Promise.reject(new Error("HTTP 409")),
      follow: async () => ({ status: "done", result: null }),
      toast: (...a) => void toasts.push(a),
      setPlacing: (...a) => void placing.push(a),
    };
    expect(await joinChat(fx, 2, "Weekly sync", "0123456789abcdef")).toBe(false);
    expect(placing).toEqual([[mine], [null, mine]]);
    expect(toasts).toHaveLength(1);
  });
});
