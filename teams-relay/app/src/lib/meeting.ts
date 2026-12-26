// A meeting join as the phone words and checks it: the link grammar, the texts of the card and of the notices, and when
// Join is offered.

import type { Account, Chat, RingingCall } from "@/lib/client";
import type { MeetingEnd, MeetingView } from "@/shared/slot-db/state";

// What the web app knows of a meeting chat (POST /api/meeting): live, a join target found (ok), when it read it (Unix
// seconds) and the handle of what it saw (obs, empty when nothing is observed)
export type MeetingNote = { live: boolean; ok: boolean; ts: number; obs: string };
export const MEETING_POLL_MS = 30_000;
// A note received longer ago than this is no longer a reason to offer Join (the web app drops its own after as long)
export const NOTE_FRESH_MS = 120_000;

// A join on its way, from the tap until the account shows the call in progress: the banner says Joining or Calling
export type Placing = { acc: number; name: string; join?: boolean };

// What both entries need to offer Join: the selected account (0: none) and its summary, whether the account list is
// fresh (false from the loss of the stream until the next list), the calls on screen and whether a call or join is
// being placed
export type JoinOptions = { acc: number; account: Account | undefined; streamUp: boolean; calls: readonly RingingCall[]; placing: boolean };
// Entry A also needs the chat on screen, the last note of it, when this phone received it and the time now (both ms on the
// phone's own clock: the ts of the note is the web app's clock and is never compared with it)
export type ChatJoinOptions = JoinOptions & { chat: Pick<Chat, "kind"> | undefined; note: MeetingNote | null; receivedAt: number; now: number };

const isSpace = (c: number) => c === 0x20 || c === 0x09 || c === 0x0a || c === 0x0c || c === 0x0d;
const ASCII_ALNUM = /^[A-Za-z0-9]+$/;
const GUID = /^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$/;
const MEETING_THREAD = /^19:meeting_[A-Za-z0-9_-]+@thread\.(v2|skype)$/;
const CHANNEL_THREAD = /^19:(?!meeting_)[A-Za-z0-9_-]+@thread\.(tacv2|skype)$/;
const HEX = /^[0-9A-Fa-f]{2}$/;
const HOSTS = ["teams.microsoft.com", "teams.cloud.microsoft"];

// Strict %XX: a malformed escape or a result that is not ASCII is refused
function percentDecode(s: string): string | null {
  let out = "";
  for (let i = 0; i < s.length; i++) {
    if (s[i] !== "%") {
      out += s[i];
      continue;
    }
    const hex = s.slice(i + 1, i + 3);
    if (!HEX.test(hex)) return null;
    const code = parseInt(hex, 16);
    if (code > 0x7f) return null;
    out += String.fromCharCode(code);
    i += 2;
  }
  return out;
}

// name[=value] pairs of a query, split on &, empty pairs skipped, nothing decoded
function pairs(query: string): [string, string | null][] {
  return query
    .split("&")
    .filter((p) => p !== "")
    .map((p): [string, string | null] => {
      const i = p.indexOf("=");
      return i < 0 ? [p, null] : [p.slice(0, i), p.slice(i + 1)];
    });
}

// What a link aims at, as the calling worker takes it (webapp-rs, target_of): the ids of a meeting, its thread followed by
// the post it hangs from in a channel, or its code. data: the code and the passcode a meeting chat knows.
export type MeetingTarget = { thread: string; tenant: string; organizer: string; data?: Record<string, string> } | { code: string; passcode?: string };

function codeLink(code: string, query: string): MeetingTarget | null {
  if (code.length < 9 || code.length > 20 || !/^[0-9]+$/.test(code)) return null;
  let passcode: string | undefined;
  for (const [name, value] of pairs(query)) {
    if (name !== "p") continue;
    if (passcode !== undefined || value === null || value.length > 32 || !ASCII_ALNUM.test(value)) return null;
    passcode = value;
  }
  return passcode === undefined ? { code } : { code, passcode };
}

function idsLink(path: string, query: string): MeetingTarget | null {
  const segments = path.split("/");
  if (segments.length !== 2 || !segments[0] || !segments[1]) return null;
  const thread = percentDecode(segments[0]);
  if (thread === null) return null;
  // the meeting of a channel hangs from a post, whose id is the second segment
  const inChat = MEETING_THREAD.test(thread);
  if (!inChat && !(CHANNEL_THREAD.test(thread) && /^[0-9]{1,20}$/.test(segments[1]))) return null;
  const context = pairs(query).filter(([name]) => name === "context");
  if (context.length !== 1) return null;
  const raw = context[0][1];
  const json = raw === null ? null : percentDecode(raw);
  if (json === null) return null;
  let ids: unknown;
  try {
    ids = JSON.parse(json);
  } catch {
    return null;
  }
  if (typeof ids !== "object" || ids === null || Array.isArray(ids)) return null;
  const o = ids as Record<string, unknown>;
  const [tenant, organizer] = ["Tid", "Oid"].map((k) => (Object.hasOwn(o, k) && typeof o[k] === "string" && GUID.test(o[k]) ? o[k].toLowerCase() : null));
  return tenant && organizer ? { thread: inChat ? thread : `${thread};messageid=${segments[1]}`, tenant, organizer } : null;
}

// The target a meeting chat gives: the ids of its thread, null when one of them is none
export function chatTarget(thread: string, tenant: string, organizer: string): MeetingTarget | null {
  return MEETING_THREAD.test(thread) && GUID.test(tenant) && GUID.test(organizer) ? { thread, tenant, organizer } : null;
}

// The kind of link a text is, or null for a text the web app would refuse. It returns the kind and never any part of the
// text.
export function parseMeetingLink(text: string): "code" | "ids" | null {
  const target = meetingTarget(text);
  return target && ("code" in target ? "code" : "ids");
}

// The target of a link, or null for a text the web app would refuse: the grammar of the web app, walked by the same rules
// (links.json is the contract of both), with no URL parser and nothing Unicode aware
export function meetingTarget(text: string): MeetingTarget | null {
  let from = 0;
  let to = text.length;
  while (from < to && isSpace(text.charCodeAt(from))) from++;
  while (to > from && isSpace(text.charCodeAt(to - 1))) to--;
  const t = text.slice(from, to);
  if (!t || t.length > 2048 || t.includes("#")) return null;
  for (let i = 0; i < t.length; i++) {
    const c = t.charCodeAt(i);
    if (c < 0x21 || c > 0x7e) return null;
  }
  if (t.slice(0, 8).toLowerCase() !== "https://") return null;
  const rest = t.slice(8);
  const end = rest.search(/[/?]/);
  const host = end < 0 ? rest : rest.slice(0, end);
  if (!HOSTS.includes(host.toLowerCase())) return null;
  const tail = end < 0 ? "" : rest.slice(end);
  const q = tail.indexOf("?");
  const path = q < 0 ? tail : tail.slice(0, q);
  const query = q < 0 ? "" : tail.slice(q + 1);
  if (path.startsWith("/meet/")) return codeLink(path.slice(6), query);
  if (path.startsWith("/l/meetup-join/")) return idsLink(path.slice(15), query);
  return null;
}

// The link a link hides: the target of Outlook's Safe Links, of the page that opens the Teams app, and the address behind
// a # of Teams web. Null when it hides none.
function hiddenLink(link: string): string | null {
  let u: URL;
  try {
    u = new URL(link);
  } catch {
    return null;
  }
  const inside = /\/(?:l\/meetup-join|meet)\/.*/.exec(u.hash)?.[0];
  if (inside) return `https://${HOSTS[0]}${inside}`;
  const wrapped = u.hostname.endsWith(".safelinks.protection.outlook.com") || HOSTS.includes(u.hostname) ? u.searchParams.get("url") : null;
  if (!wrapped) return null;
  return wrapped.startsWith("/") ? `https://${HOSTS[0]}${wrapped}` : wrapped;
}

// The meeting link in what was pasted: a link as it is, one inside a text such as an invitation, one wrapped by another
// service, or the ID and passcode of a meeting. Always a link `parseMeetingLink` accepts, or null.
export function meetingLinkIn(text: string): string | null {
  if (parseMeetingLink(text)) return text;
  const found = text.match(/(?:https?:\/\/|msteams:\/{0,2})[^\s<>"']+|\bteams\.(?:microsoft\.com|cloud\.microsoft)\/[^\s<>"']+/gi) ?? [];
  for (const raw of found) {
    let link: string | null = raw.replace(/[).,;\]]+$/, "").replace(/^msteams:\/{0,2}(?:teams\.microsoft\.com)?\/?/i, `https://${HOSTS[0]}/`);
    link = /^https?:/i.test(link) ? link.replace(/^http:/i, "https:") : `https://${link}`;
    for (let depth = 0; link && depth < 4; depth++) {
      if (parseMeetingLink(link)) return link;
      link = hiddenLink(link);
    }
  }
  if (found.length) return null;
  const id = /(?<!\d)\d(?:[ \u00a0-]?\d){8,19}(?!\d)/.exec(text);
  if (!id) return null;
  const rest = text.slice(id.index + id[0].length);
  const passcode = (/:\s*([A-Za-z0-9]{4,32})(?![A-Za-z0-9])/.exec(rest) ?? /^\s+([A-Za-z0-9]{4,32})\s*$/.exec(rest))?.[1];
  const link = `https://${HOSTS[0]}/meet/${id[0].replace(/\D/g, "")}${passcode ? `?p=${passcode}` : ""}`;
  return parseMeetingLink(link) ? link : null;
}

// A meeting another page asks to join, in the fragment of the address: `#meeting=<link>&account=<email>`. The browser keeps
// a fragment to itself, so the link reaches no server and no log. The account is optional; null when no meeting is asked.
export type AskedMeeting = { link: string; email: string };
export function askedMeeting(hash: string): AskedMeeting | null {
  const q = new URLSearchParams(hash.replace(/^#/, ""));
  const link = meetingLinkIn(q.get("meeting") ?? "");
  return link ? { link, email: (q.get("account") ?? "").trim().toLowerCase() } : null;
}

// Why a text gives no meeting link, for the field it was pasted in
export function noLinkText(text: string): string {
  if (/teams\.live\.com/i.test(text)) return "This is a meeting of the personal Teams (teams.live.com): a work account cannot join it here.";
  return "No Teams meeting in this text: paste the link, or the meeting ID and passcode.";
}

// The line under the title of the card of a meeting
export function phaseLine(m: MeetingView): string {
  if (m.phase === "joining") return "Joining the meeting";
  if (m.phase === "lobby") return "Waiting to be let in";
  const count = m.count ?? 0;
  const waiting = m.waiting ?? 0;
  const people = count === 0 ? "In the meeting" : count === 1 ? "1 person" : `${count} people`;
  return waiting > 0 ? `${people}, ${waiting} waiting` : people;
}

// The title of the card: the chat of the meeting, or Teams meeting for a join from a link (the web app names the call)
export function callTitle(caller: string, m: MeetingView): string {
  const name = caller || "Teams meeting";
  return m.phase === "joining" ? `Joining ${name}` : m.phase === "lobby" ? `Waiting in the lobby of ${name}` : `In meeting ${name}`;
}

const NOTICES: Record<MeetingEnd, [string, string] | null> = {
  left: null,
  cancelled: null,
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

// What to tell of a meeting that ended; nothing for the ends the user made (left, cancelled)
export function endNotice(end: MeetingEnd): { title: string; description: string } | null {
  const n = Object.hasOwn(NOTICES, end) ? NOTICES[end] : null;
  return n ? { title: n[0], description: n[1] } : null;
}

// An account of the selected slot that the web app confirmed can join: a light one, or one on another computer whose relay
// joins. No call on it and none being placed. A callJoin that is absent or false hides Join, whatever the account does with
// the sound of a call.
function accountCanJoin(o: JoinOptions): boolean {
  const a = o.account;
  return (
    o.streamUp &&
    o.acc > 0 &&
    !!a &&
    a.slot === o.acc &&
    (a.light || a.relay) &&
    a.callJoin === true &&
    !a.stopped &&
    !a.refreshing &&
    !a.checking &&
    !a.checkEvery &&
    !a.shared &&
    !o.placing &&
    !o.calls.some((c) => c.acc === o.acc)
  );
}

// Join on the chat on screen: the account can join, the chat is a meeting, and the web app saw it live with a target a
// moment ago
export function chatJoinable(o: ChatJoinOptions): boolean {
  const n = o.note;
  return accountCanJoin(o) && o.chat?.kind === "meeting" && !!n && n.live && n.ok && n.obs !== "" && o.now - o.receivedAt <= NOTE_FRESH_MS;
}

// Join with a pasted link: the same account, no chat and no note
export function linkJoinable(o: JoinOptions): boolean {
  return accountCanJoin(o);
}
