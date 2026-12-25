import { healthOf, STATE } from "@/shared/slot-db/state";
import fs from "node:fs";
import path from "node:path";
import { appDb, countPushSubscriptions, slotsOf, type Slot } from "./appdb";
import { config, desktopUrlOf } from "./config";
import { HttpError } from "./http";
import { withSlotOr, type Health } from "./slotdb";

export function saveMailboxIdentity(dataDir: string, slot: number, account: string) {
  const folder = path.join(dataDir, String(slot));
  const file = path.join(folder, "mailbox-identity.json");
  fs.mkdirSync(folder, { recursive: true, mode: 0o700 });
  fs.writeFileSync(file + ".new", JSON.stringify(account), { mode: 0o600 });
  fs.renameSync(file + ".new", file);
}
function mailboxIdentity(slot: number): string {
  try {
    const email = JSON.parse(fs.readFileSync(path.join(config.dataDir, String(slot), "mailbox-identity.json"), "utf8")) as unknown;
    return typeof email === "string" && /^[^\s@]+@[^\s@]+$/.test(email) ? email.toLowerCase() : "";
  } catch { return ""; }
}

export type AccountSummary = {
  slot: number;
  name: string;
  email: string;
  tenant: string;
  av: string;
  // the owner's own presence word (shared/presence), "" when unknown
  presence: string;
  teams: string;
  overall: string;
  stopped: boolean;
  unread: number;
  // ids of the unread items of the Teams Activity feed, null until the agent has saved the feed once: the app counts
  // the ones its device has not shown yet; missedCalls: the ids of every missed call of the feed (Teams shows them
  // as read, new or not), those its device has not shown yet count as missed
  unreadActivity: string[] | null;
  missedCalls: string[] | null;
  // ids of every item of the feed, newest first, null likewise
  activityIds: string[] | null;
  // Unix seconds the account took its slot: a slot freed and taken by another account gets a new value
  added: number;
  desktop: string;
  // seconds between two checks, 0 for an account always on; end and outcome (ok, login, failed) of the last check, 0
  // and "" before the first; when the next one is due, 0 once asked from the app; a check running now
  checkEvery: number;
  checked: number;
  checkResult: string;
  nextCheck: number;
  checking: boolean;
  // an account on another computer: its relay joined this server; host: the name of that computer ("" before the
  // first sync), relaySeen: Unix seconds of its last sync
  relay: boolean;
  host: string;
  relaySeen: number;
  // its relay sends the sound of a call answered or placed from the app to the app (a relay of before does not)
  callAudio: boolean;
  // why the account cannot send files, "" when it can; absent (a server of an earlier release): the send says it
  noFiles?: string;
  // a light account, no browser of its own (src/lib/light.ts); refreshing: its browser runs now to sign it in again
  light: boolean;
  // the account can join a meeting now, as the web app confirmed it for the list or the event; absent (a server of an
  // earlier release): it cannot
  callJoin?: boolean;
  // calls of an account with no browser switched on in Settings; absent: on
  calls?: boolean;
  // where its notifications go, on unless switched off in Settings; absent (a server of an earlier release): on
  notifyMobile?: boolean;
  notifyDesktop?: boolean;
  refreshing: boolean;
  // the shared Microsoft account of the OE calendar agent this slot runs on (src/lib/shared-accounts.ts), "" for a slot
  // with its own sign-in (absent in the answers of a server of an earlier release)
  shared?: string;
};

// The grace for a browser still starting runs from the last start, not from the day the account was added: a start
// from the app, the start of a check or of the sign-in run of a light account
export const upSince = (s: Slot) => Math.max(s.added, s.started, s.checking, s.refreshing);

// A stopped account is grey, whatever its agent wrote before it stopped; so is an account checked every N hours
// between two checks, whose browser does not run
export function slotHealth(h: Health, s: Slot): Health {
  if (s.stopped) return { ...h, teams: "stopped", agent: "stopped", watcher: "stopped", overall: "grey" };
  if (s.check_every && !s.checking) return { ...h, teams: "checked", agent: "stopped", watcher: "stopped", overall: "grey" };
  return h;
}

export function accountSummary(s: Slot): AccountSummary {
  const d = withSlotOr(
    s.slot,
    (r) => ({
      me: r.identity(),
      health: r.health(upSince(s)),
      unread: r.unreadCount(),
      unreadActivity: r.unreadActivity(),
      missedCalls: r.missedCalls(),
      activityIds: r.activityIds(),
      link: r.relayLink(),
      callAudio: r.state<unknown>(STATE.callAudio, 0) === 1,
      // the owner's own presence word, for the dot on their own avatar
      presence: r.state<string>(STATE.presence, ""),
    }),
    null,
  );
  const health = slotHealth(d?.health ?? healthOf({}, upSince(s)), s);
  const me = d?.me;
  return {
    slot: s.slot,
    name: me?.name ?? "",
    email: me?.email || mailboxIdentity(s.slot),
    tenant: me?.tenant ?? "",
    av: me?.av ?? "",
    presence: d?.presence ?? "",
    teams: String(health.teams ?? ""),
    overall: String(health.overall ?? ""),
    stopped: !!s.stopped,
    unread: d?.unread ?? 0,
    unreadActivity: d?.unreadActivity ?? null,
    missedCalls: d?.missedCalls ?? null,
    activityIds: d?.activityIds ?? null,
    added: s.added,
    // the Teams window of an account on another computer is there, not in the remote desktop; a light account has one
    // only while its browser runs
    desktop: s.relay || (s.light && !s.refreshing) ? "" : desktopUrlOf(s.slot),
    checkEvery: s.check_every,
    checked: s.checked,
    checkResult: s.check_result,
    nextCheck: s.check_due,
    checking: !!s.checking,
    relay: !!s.relay,
    host: d?.link.host ?? "",
    relaySeen: d?.link.seen ?? 0,
    callAudio: (!!s.relay || !!s.light) && !!d?.callAudio,
    light: !!s.light,
    calls: s.calls !== 0,
    notifyMobile: s.notify_mobile !== 0,
    notifyDesktop: s.notify_desktop !== 0,
    refreshing: !!s.refreshing,
    shared: s.shared_account ?? "",
  };
}

export function accountsOf(userId: string) {
  return {
    accounts: slotsOf(appDb(), userId).map(accountSummary),
    max: config.accountsPerUser,
  };
}

export function healthFor(userId: string, slot: number): Health {
  const s = slotsOf(appDb(), userId).find((x) => x.slot === slot);
  if (!s) throw new HttpError(404, "Account not found");
  const h = withSlotOr(slot, (r) => r.health(upSince(s)), healthOf({}, upSince(s)));
  return { ...slotHealth(h, s), push_subs: countPushSubscriptions(appDb(), userId) };
}
