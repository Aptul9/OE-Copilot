import { randomBytes } from "node:crypto";
import { chatTarget, meetingTarget, type MeetingTarget } from "@/lib/meeting";
import { JoinArgs, parseArgs, type JoinReason, type JoinResult } from "@/shared/slot-db/commands";
import { cmdResultKey, meetingKey } from "@/shared/slot-db/state";
import type { Outcome } from "../commands";
import { CALL_MAX_AGE } from "../commands/call";
import { nowSeconds } from "../context";
import { conversationProperties } from "../teams/chatsvc";
import type { Handler } from "./commands";
import type { Light } from "./context";

// Meetings joined by the calling worker of a relay, by the rules of the light host (webapp-rs, src/agent/commands.rs,
// hold.rs and src/calling/meeting): from a pasted link, or from a meeting chat, whose conversation says that a meeting is
// on and with which ids. A link and the ids go to the worker only: neither a row nor a log line has them.

// An observation is good for a join this long (ms)
const OBSERVED_MS = 120_000;
const DEPTH = 6;

// An object, or a string holding one
function objectOf(v: unknown): Record<string, unknown> | null {
  let o = v;
  if (typeof v === "string") {
    try {
      o = JSON.parse(v);
    } catch {
      return null;
    }
  }
  return o && typeof o === "object" && !Array.isArray(o) ? (o as Record<string, unknown>) : null;
}

function liveStates(v: unknown, depth = 0): Record<string, unknown>[] {
  if (!v || typeof v !== "object" || Array.isArray(v)) return [];
  return Object.entries(v).flatMap(([k, x]) => {
    if (!k.startsWith("awareness_conversationLiveState")) return depth < DEPTH ? liveStates(x, depth + 1) : [];
    const state = objectOf(x);
    return state ? [state] : [];
  });
}

// No expiration is live, one that cannot be read is not; seconds or, from 1e12, milliseconds
function unexpired(v: unknown, now: number): boolean {
  if (v === undefined || v === null) return true;
  const n = typeof v === "number" ? v : typeof v === "string" && v.trim() ? Number(v) : NaN;
  return Number.isFinite(n) && (n >= 1e12 ? n / 1000 : n) > now;
}

export const meetingLive = (properties: unknown, now: number): boolean => liveStates(properties).some((s) => s.status === "Active" && unexpired(s.expiration, now));

// The target of a meeting that is on, from the ids Teams keeps with its thread; null without them
export function liveTarget(thread: string, properties: Record<string, unknown>, now: number): MeetingTarget | null {
  if (!meetingLive(properties, now)) return null;
  const sources = [properties.meetingInfo, properties.meeting].map(objectOf);
  const field = (k: string) => sources.map((s) => s?.[k]).find((v): v is string => typeof v === "string" && !!v) ?? "";
  const target = chatTarget(thread, field("tenantId"), field("organizerId"));
  const data = Object.fromEntries(["meetingCode", "passcode"].flatMap((k) => (field(k) ? [[k, field(k)]] : [])));
  return target && Object.keys(data).length ? { ...target, data } : target;
}

function refused(l: Light, id: number, reason: JoinReason): Outcome {
  l.store.setState(cmdResultKey(id), JSON.stringify({ reason } satisfies JoinResult));
  return "failed";
}

// Asked too long ago: this computer may have slept, and the app gave up
export const late = (ts = 0) => ts > 0 && nowSeconds() - ts >= CALL_MAX_AGE;

const read = async (l: Light, thread: string) => conversationProperties(await l.api.auth(l.me), thread);

// `noTarget`: what a target the worker does not take means
async function join(l: Light, id: number, args: { via: "chat" | "link"; target: MeetingTarget; name?: string; expect?: string }, noTarget: JoinReason): Promise<Outcome> {
  if (!l.calls?.joins) return refused(l, id, "unsupported");
  const refusal = await l.calls.ask("join", args);
  if (refusal === null) return "done";
  return refusal === "call already active" ? refused(l, id, "busy") : refusal === "bad target" ? refused(l, id, noTarget) : "failed";
}

export function meetingHandlers(): Record<"join" | "joinlink" | "meeting", Handler> {
  // by chat: the handle the app joins with and the thread it stands for, in memory only
  const observed = new Map<string, { obs: string; thread: string; until: number }>();
  const held = (chat: string, thread?: string) => {
    const o = observed.get(chat);
    return o && Date.now() < o.until && (!thread || o.thread === thread) ? o : undefined;
  };

  return {
    // The link the server holds for this join, once
    joinlink: async (l, { id, ts, arg2 }) => {
      if (late(ts)) return refused(l, id, "expired");
      if (!l.calls?.joins || !l.meetingLink) return refused(l, id, "unsupported");
      const link = await l.meetingLink(parseArgs(JoinArgs, arg2).input);
      if (link === null) return refused(l, id, "expired");
      const target = meetingTarget(link);
      return target ? join(l, id, { via: "link", target }, "bad-link") : refused(l, id, "bad-link");
    },

    // The meeting of a chat as it was observed, read again: still on, and still the chat of that name
    join: async (l, { id, ts, arg1: chat, arg2 }) => {
      if (late(ts)) return refused(l, id, "expired");
      if (!l.calls?.joins) return refused(l, id, "unsupported");
      const { obs } = parseArgs(JoinArgs, arg2);
      const o = held(chat);
      if (!obs || o?.obs !== obs) return refused(l, id, "expired");
      const properties = l.list.ids.get(chat) === o.thread ? await read(l, o.thread) : null;
      if (l.list.ids.get(chat) !== o.thread) return refused(l, id, "stale-chat");
      const now = nowSeconds();
      const target = properties && liveTarget(o.thread, properties, now);
      if (!target) return refused(l, id, properties && meetingLive(properties, now) ? "no-target" : "not-live");
      return join(l, id, { via: "chat", target, name: chat, expect: o.thread }, "no-target");
    },

    // Whether the meeting of a chat is on and can be joined, for the app that shows the chat (meeting:<chat>). A
    // conversation that cannot be read leaves the row as it is.
    meeting: async (l, { id, arg1: chat }) => {
      if (l.store.chats().find((c) => c.name === chat)?.kind !== "meeting") return "failed";
      const write = (live: boolean, ok: boolean, obs: string) => l.store.setState(meetingKey(chat), JSON.stringify({ ts: nowSeconds(), live, ok, obs }));
      const clear = () => {
        observed.delete(chat);
        write(false, false, "");
      };
      if (!l.calls?.joins) {
        clear();
        return refused(l, id, "unsupported");
      }
      const thread = l.list.ids.get(chat);
      const properties = thread ? await read(l, thread) : null;
      if (!thread || !l.calls?.joins || l.list.ids.get(chat) !== thread) {
        clear();
        return "failed";
      }
      if (!properties) return "failed";
      const now = nowSeconds();
      const ok = !!liveTarget(thread, properties, now);
      const obs = ok ? (held(chat, thread)?.obs ?? randomBytes(8).toString("hex")) : "";
      if (ok) observed.set(chat, { obs, thread, until: Date.now() + OBSERVED_MS });
      else observed.delete(chat);
      write(meetingLive(properties, now), ok, obs);
      return "done";
    },
  };
}
