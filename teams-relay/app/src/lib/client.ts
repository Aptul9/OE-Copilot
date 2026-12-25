// Browser-side helpers of the PWA: API calls, command follow-up, formatting.

import type { CallReason, JoinReason, OpenReason } from "@/shared/slot-db/commands";
import { hasTeamsId, IMAGE_TYPES, MAX_UPLOAD, type ActivityItem } from "@/shared/slot-db/rows";
import { timeLabel } from "./message-times";

// An account as GET /api/accounts gives it
import type { AccountSummary as Account } from "./accounts";
export type { Account };
export type { ActivityItem, CallLogEntry, Chat, Message } from "@/shared/slot-db/rows";
export type { OpenReason, OpenStatus } from "@/shared/slot-db/commands";
export { CHECK_INTERVALS } from "@/shared/checks";
export type { RingingCall, SlotHealth as Health } from "@/shared/slot-db/state";
// detail: why the web app refused the command, when it did. progress (0 to 100) and waiting (for the file before it):
// a command of a file not over yet
type CommandResult = { status: string; result: { f?: string; error?: string } | null; detail?: string; progress?: number; waiting?: boolean };

class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
  }
}

// Full page load on purpose: drops the event stream and whatever the signed-out user had in memory
export function toLogin() {
  // eslint-disable-next-line @next/next/no-location-assign-relative-destination
  window.location.href = "/login";
}

// Every per-account call names its account (a=N) explicitly.
export async function call<T>(path: string, init: RequestInit | undefined, acc: number): Promise<T> {
  const url = acc ? `${path}${path.includes("?") ? "&" : "?"}a=${acc}` : path;
  const r = await fetch(url, { credentials: "same-origin", ...init });
  if (r.status === 401) {
    toLogin();
    throw new ApiError(401, "Not signed in");
  }
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new ApiError(r.status, (j as { detail?: string }).detail || `HTTP ${r.status}`);
  return j as T;
}

const send = <T>(method: string, path: string, body: unknown, acc: number) =>
  call<T>(path, { method, headers: { "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) }, acc);

export const post = <T>(path: string, body: unknown, acc: number) => send<T>("POST", path, body, acc);
export const patch = <T>(path: string, body: unknown, acc: number) => send<T>("PATCH", path, body, acc);

// What to tell of a call that threw: the reason the server gave, or `fallback` when it never answered
export const errorText = (e: unknown, fallback: string) => (e instanceof ApiError ? e.message : fallback);

export const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// A copy of `o` without `key`
export const omit = <V>(o: Record<string, V>, key: string | number): Record<string, V> => Object.fromEntries(Object.entries(o).filter(([k]) => k !== String(key)));

// useSyncExternalStore of a value that never changes
export const noSubscribe = () => () => {};

// The commands of a call (answer, hang-up, mute): the agent takes them within a look of its call watch and Teams shows
// them within a second, so their outcome is read every CALL_CMD_EVERY ms, for about ten seconds
export const CALL_CMD_EVERY = 150;
export const CALL_CMD_TRIES = 70;
// A call placed from the app waits for a round of the loop, which opens the chat first: followed for 45 s, longer than
// the agent may still place it (CALL_MAX_AGE, src/agent/commands/call.ts), so a call never starts after a failure shown
export const CALL_START_TRIES = 300;

// Why a chat asked from the app did not open, a call was not placed or a meeting not joined, as the agent tells it
// (OpenResult, CallResult); one failed without a reason waited too long for the agent, or was cut by its restart
const REASONS: Record<OpenReason | CallReason | Exclude<JoinReason, "expired">, string> = {
  late: "Teams got to it too late: try again.",
  busy: "A call rings or is on in this account.",
  "signed-out": "Teams is signed out: sign in again, then try again.",
  "not-listed": "Teams has no chat with this name in its list.",
  "not-shown": "Teams did not show the chat.",
  unreadable: "Teams showed it, but its messages could not be read.",
  "no-access": "Teams lets only its members read it: a meeting of another organization keeps you in its chat only while you are in the meeting.",
  "not-one": "Only a 1:1 chat can be called.",
  "no-call": "Teams did not start the call: try again, or call from the remote Teams.",
  "not-live": "The meeting is not live now.",
  "no-target": "Teams gave no meeting to join from this chat. Paste its link instead.",
  "stale-chat": "The chat changed: open it again.",
  "bad-link": "This is not a Teams meeting link.",
  rebound: "The account changed: select it again.",
  unsupported: "This account cannot join meetings.",
};

// A join that lost its observation or its link says what to do again, by the entry it used
const EXPIRED = { chat: "The meeting check expired: open the chat again.", link: "The link was not used in time: paste it again." };

export function reasonText(result: unknown, entry: keyof typeof EXPIRED = "chat"): string {
  const reason = (result as { reason?: unknown } | null)?.reason;
  if (reason === "expired") return EXPIRED[entry];
  return typeof reason === "string" && Object.hasOwn(REASONS, reason) ? REASONS[reason as CallReason] : "Teams did not get to it in time.";
}

// Waits until the agent confirms the change on Teams (done) or gives up (failed), polling `tries` times `every` ms apart.
// The tries count again from the start when the progress moves, and while the command waits for its turn
// (a relay counts it in hundredths: one of a hundred of a large file takes minutes)
export async function followCmd(id: number, acc: number, tries = 45, every = 700, onProgress?: (percent: number) => void): Promise<CommandResult> {
  let progress: number | undefined;
  for (let i = 0; i < tries; i++) {
    await sleep(every);
    try {
      const r = await call<CommandResult>(`/api/cmd/${id}`, undefined, acc);
      if (r.status === "done" || r.status === "failed") return r;
      if (r.waiting) i = -1;
      if (r.progress !== undefined && r.progress !== progress) {
        progress = r.progress;
        onProgress?.(Math.floor(progress));
        i = -1;
      }
    } catch {
      // keep trying until the deadline
    }
  }
  return { status: "failed", result: null };
}

export async function runCmd(path: string, body: unknown, acc: number, tries?: number, every?: number, onProgress?: (percent: number) => void): Promise<CommandResult> {
  try {
    const { id } = await post<{ id: number }>(path, body, acc);
    return await followCmd(id, acc, tries, every, onProgress);
  } catch (e) {
    return { status: "failed", result: null, detail: e instanceof ApiError && e.status < 500 ? e.message : undefined };
  }
}

// Images the app sends, as /api/sendimage takes them (it checks the content again)
export const IMAGE_ACCEPT = Object.values(IMAGE_TYPES).join(",");

export function imageProblem(f: File): string | null {
  if (!IMAGE_ACCEPT.split(",").includes(f.type)) return "Only PNG, JPEG, GIF or WebP images can be sent inline: send other files as files";
  if (!f.size) return "Empty image";
  if (f.size > MAX_UPLOAD) return "Image larger than 10 MB";
  return null;
}

// Image with its caption to a chat: the agent pastes it in Teams, waits for the upload and confirms it (up to ~50 s)
export async function sendImage(chat: string, image: File, text: string, acc: number): Promise<CommandResult> {
  const form = new FormData();
  form.set("name", chat);
  form.set("text", text);
  form.set("file", image);
  try {
    const { id } = await call<{ id: number }>("/api/sendimage", { method: "POST", body: form }, acc);
    return await followCmd(id, acc, 70);
  } catch (e) {
    return { status: "failed", result: null, detail: e instanceof ApiError ? e.message : undefined };
  }
}

// Any other file goes through /api/sendfile, which checks its name and size again; only these four types are images
export const isImageFile = (f: File) => IMAGE_ACCEPT.split(",").includes(f.type);

// A name that is only a name, as the agent takes it: something in it, 255 UTF-16 units at most, no path, no control character
const plainName = (n: string) => !["", ".", ".."].includes(n.trim()) && n.length <= 255 && !/[\\/\p{Cc}]/u.test(n);

export function fileProblem(f: File): string | null {
  if (!plainName(f.name)) return "The file name cannot be used: rename the file";
  if (!f.size) return "Empty file";
  return null;
}

// 1 B, 1.5 kB, 2.5 MB, 4.4 GB
export function sizeLabel(bytes: number): string {
  if (bytes < 1000) return `${bytes} B`;
  const kB = Math.round(bytes / 100) / 10;
  if (kB < 1000) return `${kB} kB`;
  const MB = Math.round(bytes / 1e5) / 10;
  return MB < 1000 ? `${MB} MB` : `${Math.round(bytes / 1e8) / 10} GB`;
}

// Tries for a command that moves a file: 105 s without a sign of life
export const FILE_CMD_TRIES = 150;

// The reasons of a file that did not go, as src/agent/files/mod.rs gives them (Reason::sentence), and the details of the
// server a person may read, the ones /api/cmd carries as `detail`; any other detail stays unsaid
const FILE_REASONS: Record<string, string> = {
  "no-light": "The account has no light sign-in, so it cannot send files.",
  "shared-account": "A shared account cannot send files.",
  mcas: "The tenant controls the session with Defender for Cloud Apps, so files cannot be sent.",
  "no-grant": "Microsoft gave this account no access to its OneDrive.",
  policy: "A policy of the tenant refuses file access for this account.",
  "no-drive": "The account has no OneDrive.",
  binding: "The OneDrive belongs to a different Teams identity than this account.",
  recipients: "The members of the chat could not be read or granted.",
  "share-denied": "OneDrive refused to share the file with the chat.",
  empty: "The file is empty.",
  upload: "The file could not be uploaded to OneDrive.",
  rejected: "Teams refused the message.",
  unknown: "The message may or may not have been sent.",
};
const FILE_DETAILS: Record<string, string> = {
  "account unknown": "The account is not identified yet: wait a minute, then try again.",
  "no room": "The computer of the relay has no room for it: it keeps 5 GB of its disk free.",
  "not from the server": "The relay did not get it from the server: try again.",
};
const NOT_CONFIRMED = "Not confirmed: check the chat before sending again.";

export function fileReasonText(result: unknown): string {
  const of = (table: Record<string, string>, key: unknown) => (typeof key === "string" && Object.hasOwn(table, key) ? table[key] : null);
  const r = result as { reason?: unknown; detail?: unknown } | null | undefined;
  const sentence = of(FILE_REASONS, r?.reason) ?? "Teams did not get to it in time.";
  const detail = of(FILE_DETAILS, r?.detail);
  return detail ? `${sentence} ${detail}` : sentence;
}

const NOT_UPLOADED = "The file could not be uploaded.";

// The bytes of a file, the body of a request of their own that answers the name they are staged under. XMLHttpRequest:
// fetch does not tell how far an upload is
function upload(file: File, acc: number, onShare: (share: number) => void): Promise<string> {
  return new Promise((resolve, reject) => {
    const x = new XMLHttpRequest();
    x.open("PUT", `/api/sendfile/file?a=${acc}`);
    x.setRequestHeader("Content-Type", "application/octet-stream");
    x.upload.onprogress = (e) => {
      if (e.lengthComputable) onShare(e.loaded / e.total);
    };
    x.onload = () => {
      let j: { file?: string; detail?: string } = {};
      try {
        j = JSON.parse(x.responseText);
      } catch {
        // the page of a proxy
      }
      if (x.status === 401) toLogin();
      if (x.status === 200 && j.file) resolve(j.file);
      else reject(new ApiError(x.status, j.detail || NOT_UPLOADED));
    };
    x.onerror = () => reject(new ApiError(0, NOT_UPLOADED));
    x.send(file);
  });
}

// A file with its caption to a chat: its bytes first, then the command, which the agent runs by putting the file in
// OneDrive, sharing it with the chat and posting it. onProgress: 0 to 50 the bytes to this server, 50 to 100 to OneDrive,
// on an account of another computer half of it to that computer first.
// A post that got no answer, or no verdict in time, may still have queued or sent it: not confirmed
export async function sendFile(chat: string, file: File, text: string, acc: number, onProgress?: (percent: number) => void): Promise<CommandResult> {
  let shown = 0;
  const tell = (percent: number) => {
    if (Math.floor(percent) > shown) onProgress?.((shown = Math.floor(percent)));
  };
  let staged: string;
  try {
    staged = await upload(file, acc, (share) => tell(share * 50));
  } catch (e) {
    return { status: "failed", result: null, detail: e instanceof ApiError && e.status < 500 ? e.message : NOT_UPLOADED };
  }
  tell(50);
  try {
    const { id } = await post<{ id: number }>("/api/sendfile", { name: chat, text, file: staged, filename: file.name }, acc);
    const r = await followCmd(id, acc, FILE_CMD_TRIES, 700, (percent) => tell(50 + percent / 2));
    return r.status === "failed" && r.result === null ? { ...r, detail: NOT_CONFIRMED } : r;
  } catch (e) {
    // a refusal of the server came before anything was queued; a proxy or server failure after the post may have queued it
    return { status: "failed", result: null, detail: e instanceof ApiError && e.status < 500 ? e.message : NOT_CONFIRMED };
  }
}

export const mediaUrl = (file: string, acc: number) => `/media/${encodeURIComponent(file)}?a=${acc}`;
export const isSelf = (name: string) => /\(you\)/i.test(name || "");

// Teams keeps an activity bold until it is clicked in Teams itself, while its Activity badge counts only
// what arrived after the feed was last opened. The tab badge does the same with the ids already seen here. Missed
// calls count on the Calls tab instead: Teams shows them as read (not bold), new or not, so every call this device has
// not shown yet counts. Feed items carry no time: an older item that only a longer read of the feed shows counts as
// new too.
export const isMissedCall = (a: Pick<ActivityItem, "kind">) => a.kind === "call";

export function unseenActivity(items: ActivityItem[], seen: string[] | null): number {
  return unseenIds(items.filter((a) => a.unread && !isMissedCall(a) && hasTeamsId(a.id)).map((a) => a.id), seen);
}

export function unseenCalls(items: ActivityItem[], seen: string[] | null): number {
  return unseenIds(items.filter((a) => isMissedCall(a) && hasTeamsId(a.id)).map((a) => a.id), seen);
}

// Same count from the ids of the unread items or of the missed calls, as /api/accounts gives them for every account
export function unseenIds(ids: string[], seen: string[] | null): number {
  if (!seen) return 0;
  const known = new Set(seen);
  return ids.filter((id) => !known.has(id)).length;
}

export type Unread = { chats: number; notifications: number; calls: number };

const unreadTotal = (u: Unread) => u.chats + u.notifications + u.calls;

// What waits in an account the app does not show: unread chats, the notifications and the missed calls this device has
// not shown yet, the numbers its Chats, Notifications and Calls tabs would have. A stopped account reads nothing new
// from Teams and would keep its last numbers until started again: it counts nothing.
export function accountUnread(a: Account, seen: string[] | null): Unread {
  if (a.stopped) return { chats: 0, notifications: 0, calls: 0 };
  const calls = a.missedCalls ?? [];
  const isCall = new Set(calls);
  return {
    chats: a.unread,
    notifications: unseenIds((a.unreadActivity ?? []).filter((id) => !isCall.has(id)), seen),
    calls: unseenIds(calls, seen),
  };
}

// What waits in the accounts not on screen: the account menu button shows it and, on a phone, the back arrow of an
// open chat, where the menu is hidden. Like Teams, the account on screen has its numbers on its own tabs.
export function unreadInOthers(accounts: Account[], shown: number, unreadOf: (a: Account) => Unread): number {
  return accounts.reduce((n, a) => (a.slot === shown ? n : n + unreadTotal(unreadOf(a))), 0);
}

// What waits in every account, the one on screen included: the number on the icon of the installed app
export function appBadgeCount(accounts: Account[], unreadOf: (a: Account) => Unread): number {
  return accounts.reduce((n, a) => n + unreadTotal(unreadOf(a)), 0);
}

// The same number in the title of the page, for the tab and the taskbar: "(5) TeamsRelay"
// A count as a badge shows it
export const capped = (n: number) => (n > 99 ? "99+" : String(n));

export const pageTitle = (n: number) => (n > 0 ? `(${capped(n)}) TeamsRelay` : "TeamsRelay");

// An account never signed in to Microsoft has no name nor email yet: it shows as an account being added, not as a
// numbered one, until its first sign-in. One signed out since keeps who it was.
export const NEW_ACCOUNT = "New Teams account";
export const accName = (a: Pick<Account, "name" | "email">) => a.name || a.email || NEW_ACCOUNT;
export const signedInOnce = (a: Pick<Account, "name" | "email">) => !!(a.name || a.email);
export const addingTitle = (accounts: Account[]) =>
  accounts.some(signedInOnce) ? "Finish adding this Teams account" : "Add your first Teams account";

export function markActivitySeen(seen: string[] | null, items: ActivityItem[]): string[] {
  const ids = items.map((a) => a.id);
  const now = new Set(ids);
  return [...ids, ...(seen ?? []).filter((id) => !now.has(id))].slice(0, 200);
}

// The seen list of the account on screen once its feed arrived: the first feed counts as seen, missed calls included;
// later the Notifications list marks what it shows but the missed calls, which only the Calls list marks
export function markShown(stored: string[] | null, items: ActivityItem[], list: "chats" | "activity" | "calls"): string[] {
  if (!stored) return markActivitySeen(null, items);
  if (list === "activity") return markActivitySeen(stored, items.filter((a) => !isMissedCall(a)));
  if (list === "calls") return markActivitySeen(stored, items.filter(isMissedCall));
  return stored;
}

// The seen list the Calls list compares with while it is open, for its dots: the one of when it opened, and the one of
// the new account when the account changes under it
type CallsSnapshot = { acc: number; seen: string[] | null };
export const callsSnapshot = (s: CallsSnapshot | null, acc: number, seen: string[] | null): CallsSnapshot => (s?.acc === acc ? s : { acc, seen });

export function parseSeen(raw: string | null): string[] | null {
  try {
    const v: unknown = JSON.parse(raw ?? "");
    return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : null;
  } catch {
    return null;
  }
}

// Per slot and per time the slot was taken: an account added on a freed slot does not get the list of the removed one
export const seenKey = (a: Pick<Account, "slot" | "added">) => `actseen:${a.slot}:${a.added}`;
// Set once the seen list holds the missed calls of the account: a list an earlier release stored has none of them
const callsKey = (a: Pick<Account, "slot" | "added">) => `actcalls:${a.slot}:${a.added}`;

// Notification ids already seen on this device, per slot. An account met here for the first time takes every item of
// its feed as seen, like the first feed of the selected account: only what comes later counts. A list stored by an
// earlier release takes the items it lists now, once, first (a later mark keeps the first 200 ids). Nothing is stored
// for an account whose feed the agent has not saved yet.
export function loadSeen(accounts: Account[]): Record<number, string[]> {
  const seen: Record<number, string[]> = {};
  for (const a of accounts) {
    const stored = parseSeen(readStorage(seenKey(a)));
    if (stored && (!a.missedCalls || readStorage(callsKey(a)))) seen[a.slot] = stored;
    else if (stored || a.unreadActivity) {
      const now = [...(a.activityIds ?? []), ...(a.unreadActivity ?? []), ...(a.missedCalls ?? [])];
      seen[a.slot] = [...new Set([...now, ...(stored ?? [])])].slice(0, 200);
      writeStorage(seenKey(a), JSON.stringify(seen[a.slot]));
      writeStorage(callsKey(a), "1");
    }
  }
  return seen;
}

// The seen list of the account on screen once its feed arrived (markShown), kept on this device; stored is the list
// before
export function noteShown(a: Account, items: ActivityItem[], list: "chats" | "activity" | "calls"): { stored: string[] | null; seen: string[] } {
  const stored = parseSeen(readStorage(seenKey(a)));
  const seen = markShown(stored, items, list);
  if (seen !== stored) writeStorage(seenKey(a), JSON.stringify(seen));
  if (!stored) writeStorage(callsKey(a), "1");
  return { stored, seen };
}

export function initials(s: string): string {
  s = (s || "?").trim().replace(/\(.*?\)/g, "").trim();
  const p = s.split(/[\s,]+/).filter(Boolean);
  return ((p[0]?.[0] || "") + (p[1]?.[0] || "") || s[0] || "?").toUpperCase();
}

export function ago(ts?: number): string {
  if (!ts) return "never";
  const s = Math.max(0, Date.now() / 1000 - ts);
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} d ago`;
}

export const clock = (ts: number) => timeLabel(ts * 1000);

// The interval of the checks of an account: "1 h", "2 h", "4 h"
export const hours = (seconds: number) => `${Math.round(seconds / 3600)} h`;

// The one status of an account, as Settings chooses it: stopped, always on (0), checked every N seconds or light (no
// browser of its own). A stopped account keeps its mode, the one it resumes when started again.
export const accountStatus = (a: Pick<Account, "stopped" | "checkEvery"> & Partial<Pick<Account, "light">>): "stopped" | "light" | number =>
  a.stopped ? "stopped" : a.light ? "light" : a.checkEvery;

// An account checked every N hours, between two checks: no browser, no agent, the chats and numbers of its last check
export const idleChecked = (a: Pick<Account, "checkEvery" | "checking" | "stopped">) => a.checkEvery > 0 && !a.checking && !a.stopped;

// A light account whose browser does not run now
export const noBrowser = (a: Partial<Pick<Account, "light" | "refreshing">>) => !!a.light && !a.refreshing;

// The accounts with a window on the remote desktop: not on another computer, and with a browser running
export const onDesktop = (accounts: Account[]) => accounts.filter((a) => !a.relay && !a.stopped && !idleChecked(a) && !noBrowser(a));

// The one desktop of the browsers container, where every account has its window
export const DEFAULT_DESKTOP_URL = "/api/desktop/{n}";
export const DESKTOP_TAB = "teamsrelay-desktop";

// Where a PC opens the desktop of account n: the one desktop in one tab of its own, with a button per account on top
// (/remote), which the next opening of any account reuses (a second tab of that desktop would cut off the first); a
// DESKTOP_URL of another desktop in a new tab
export function desktopTarget(template: string, n: number): { url: string; target: string } {
  if (template === DEFAULT_DESKTOP_URL) return { url: `/remote?account=${n}`, target: DESKTOP_TAB };
  return { url: template.replace("{n}", String(n)), target: "_blank" };
}

// An account on another computer whose relay has not synced for a minute, or never did
export const relayOffline = (a: Partial<Pick<Account, "relay" | "teams">>) => !!a.relay && (a.teams === "unknown" || a.teams === "starting");

// Its last check: "Checked 14:05", "Check failed 14:05"
export const lastCheck = (a: Pick<Account, "checked" | "checkResult">) => `${a.checkResult === "failed" ? "Check failed" : "Checked"} ${clock(a.checked)}`;

// Its last check and the next one: "Checked 14:05 · next 15:05"
export function checkLine(a: Account, now = Date.now() / 1000): string {
  if (a.checking) return "Checking now";
  const next = a.nextCheck > now ? `next ${clock(a.nextCheck)}` : "next check soon";
  if (!a.checked) return `Checked every ${hours(a.checkEvery)} · ${next}`;
  return `${lastCheck(a)} · ${next}`;
}

// Time left, for the account menu: "45 min", "1 h 20 min", "2 h"; less than a minute is one
export function untilText(seconds: number): string {
  const min = Math.max(1, Math.ceil(seconds / 60));
  if (min < 60) return `${min} min`;
  const h = Math.floor(min / 60);
  return min % 60 ? `${h} h ${min % 60} min` : `${h} h`;
}

// A running account whose Teams sits on the Microsoft sign-in page: it reads nothing until the owner signs in again
export const signedOut = (a: Partial<Pick<Account, "stopped" | "teams">>) => !a.stopped && a.teams === "login";

// The status of an account on its row of the account menu: stopped, signed out, active (always on), or when the next
// check updates it. A check asked from the app has no time yet; a due one waits for the check of another account.
export function statusText(a: Pick<Account, "stopped" | "checkEvery" | "checking" | "nextCheck"> & Partial<Pick<Account, "relay" | "teams" | "light" | "refreshing">>, now = Date.now() / 1000): string {
  if (signedOut(a)) return "Signed out";
  if (a.relay) return relayOffline(a) ? "Not connected" : "Active";
  if (a.stopped) return "Stopped";
  if (a.light) return a.refreshing ? "Signing in again" : "Active, no browser";
  if (!a.checkEvery) return "Active";
  if (a.checking) return "Updating now";
  return a.nextCheck > now ? `Updating in ${untilText(a.nextCheck - now)}` : "Updating soon";
}

export function readStorage(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

export function writeStorage(key: string, value: string) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // private mode: the choice is not remembered
  }
}

// The bell of new messages while the app is open (sw.js, App.tsx), per device: on unless turned off in Settings
const BELL_KEY = "bell";
export const bellOn = () => readStorage(BELL_KEY) !== "off";
export const setBellOn = (on: boolean) => writeStorage(BELL_KEY, on ? "on" : "off");
