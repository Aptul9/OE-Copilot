// What the page does with the meeting side of the event stream and of the web app: the toast of a meeting that ended, the
// poll of the chat on screen, and the join placing banner.

import { endNotice, MEETING_POLL_MS, type MeetingNote, type Placing } from "@/lib/meeting";
import { CallEnd, type MeetingEnd, type RingingCall } from "@/shared/slot-db/state";

// One toast for each meeting that ended, however many events of the stream list it (the callend event repeats an end for
// 10 s); nothing for the ends the user made
export class CallEndToasts {
  private readonly told = new Set<string>();

  constructor(private readonly show: (notice: { title: string; description: string }, end: MeetingEnd) => void) {}

  update(ends: unknown) {
    if (!Array.isArray(ends)) return;
    for (const raw of ends) {
      const e = CallEnd.safeParse(raw);
      if (!e.success) continue;
      const key = `${e.data.acc}:${e.data.since}`;
      if (this.told.has(key)) continue;
      this.told.add(key);
      const notice = endNotice(e.data.end);
      if (notice) this.show(notice, e.data.end);
    }
  }
}

// After a cold open (no handle yet) the chat is read again this long after the first read, three times at most
const COLD_OPEN_MS = [1_500, 3_000, 6_000];

// What the poll looks at: the account and chat on screen, whether the page is visible and whether the account can join
export type PollTarget = { acc: number; chat: string; kind: string; visible: boolean; available: boolean };

// The note of the meeting chat on screen, read from the web app while it is open on a visible page, every MEETING_POLL_MS.
// A cold open has no handle yet: three more reads follow it at COLD_OPEN_MS, and no further ones. An account switch, another
// chat, a hidden page or an account that cannot join stop it and drop the note; a reply of a stopped poll lands nowhere.
export class MeetingPoller {
  private target: PollTarget | null = null;
  private note: MeetingNote | null = null;
  private run = 0;
  private cold = 0;
  private timer: unknown;
  private readonly later: (fn: () => void, ms: number) => unknown;
  private readonly cancel: (timer: unknown) => void;

  constructor(
    private readonly o: {
      read: (chat: string, acc: number) => Promise<MeetingNote>;
      onNote: (note: MeetingNote | null) => void;
      later?: (fn: () => void, ms: number) => unknown;
      cancel?: (timer: unknown) => void;
    },
  ) {
    this.later = o.later ?? ((fn, ms) => setTimeout(fn, ms));
    this.cancel = o.cancel ?? ((t) => clearTimeout(t as ReturnType<typeof setTimeout>));
  }

  watch(t: PollTarget | null) {
    const on = t && t.acc > 0 && t.kind === "meeting" && t.visible && t.available ? t : null;
    if (on && this.target?.acc === on.acc && this.target.chat === on.chat) return;
    if (!on && !this.target) return;
    this.stop();
    if (on) {
      this.target = on;
      this.poll(this.run);
    }
  }

  // the last reply, whose handle a tap joins with
  latest(): MeetingNote | null {
    return this.note;
  }

  private stop() {
    this.run++;
    this.cancel(this.timer);
    this.timer = undefined;
    this.target = null;
    this.cold = 0;
    if (this.note) {
      this.note = null;
      this.o.onNote(null);
    }
  }

  private poll(run: number) {
    if (!this.target) return;
    const { chat, acc } = this.target;
    const done = (note: MeetingNote | null) => {
      if (run !== this.run) return;
      this.note = note;
      this.o.onNote(note);
      this.timer = this.later(() => this.poll(run), this.delay(note));
    };
    void this.o.read(chat, acc).then(done, () => done(null));
  }

  // the wait after a reply: the next follow-up while the first replies have no handle, else the cadence
  private delay(note: MeetingNote | null): number {
    if (note?.obs) this.cold = COLD_OPEN_MS.length;
    if (this.cold >= COLD_OPEN_MS.length) return MEETING_POLL_MS;
    const wait = COLD_OPEN_MS[this.cold] - (COLD_OPEN_MS[this.cold - 1] ?? 0);
    this.cold++;
    return wait;
  }
}

// The banner after a set: `next` replaces it, but with `from` given only while the banner is still that join, so that a
// clear of a join never takes down the banner of a call or of another join
export function placingSet(p: Placing | null, next: Placing | null, from?: Placing): Placing | null {
  return !from || (p && p.acc === from.acc && p.name === from.name && p.join === from.join) ? next : p;
}

// The banner of a join or a call on its way goes once the account shows a call in progress
export function placingAfter(p: Placing | null, calls: readonly RingingCall[]): Placing | null {
  return p && calls.some((c) => c.acc === p.acc && c.active) ? null : p;
}
