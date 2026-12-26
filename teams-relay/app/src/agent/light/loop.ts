import { NativeCalls } from "./native-calls";
import { setTimeout as sleep } from "node:timers/promises";
import fs from "node:fs";
import { Identity, LightSignIn, parseState, STATE, Watch, type AgentHealth, type TeamsState } from "@/shared/slot-db/state";
import { nowSeconds } from "../context";
import { inApp } from "../jobs/page-setup";
import { pushMentions } from "../jobs/mentions";
import { pushMissedCalls } from "../jobs/missed-calls";
import { watchProblem } from "../logic/health";
import { errorText, log } from "../log";
import { z } from "zod";
import { union } from "../logic/check-seen";
import { lightFeed } from "./activity";
import type { CsaChat, Notification } from "./api";
import { lightHandlers, markRead, runLightCommands, saveChat } from "./commands";
import type { Light } from "./context";
import { moving } from "./files";
import { lightList, listedChats, othersOf, presenceWord, unnamedChats, unnamedPeople } from "./list";
import { CHATSVCAGG, IC3, PRESENCE, LightToken, SignedOut, SPACES } from "./token";
import { NeedsSignIn, SessionAuth, sessionFile } from "./session-auth";
import { McasSession, mcasSessionFile } from "./mcas-session";

// A sign-in that still needs owner interaction after this long pushes an alert.
const SIGN_IN_AFTER = 30 * 60;
// the access tokens are redeemed once more this long before the refresh token ends: they then outlive it by an hour,
// the time the browser run takes
const RENEW_BEFORE_MS = 10 * 60_000;
const HEALTH_EVERY_MS = 10_000;
const VIEWING_EVERY_MS = 5_000;
const PRESENCE_EVERY_MS = 4 * 60_000;

// The sign-in Microsoft refused, for the web app's existing needs-sign-in state.
function refused(l: Light, e: unknown): boolean {
  if (!(e instanceof SignedOut)) return false;
  if (!l.signedOut) log.warn("light", `sign-in refused: ${e.message}`);
  l.signedOut = true;
  const s = parseState(LightSignIn, l.store.getState(STATE.lightToken));
  if (!s.refused) l.store.setState(STATE.lightToken, JSON.stringify({ ...s, refused: true } satisfies LightSignIn));
  return true;
}

// Renew captured sessions over HTTP; legacy accounts keep their access tokens until the one-time session capture.
export async function renewSignIn(l: Light, renewed: { for: number; retryAt: number }) {
  const previous = parseState(LightSignIn, l.store.getState(STATE.lightToken));
  // A shared Microsoft account: the broker renews, nothing is stored here. The state tells the web app never to start
  // the browser of this slot; a refusal ends once the broker gives tokens again (readList cleared signedOut).
  if (l.token.brokerBacked) {
    if (!previous.broker) l.store.setState(STATE.lightToken, JSON.stringify({ at: nowSeconds(), expiresOn: 0, refused: false, broker: true } satisfies LightSignIn));
    else if (previous.refused && !l.signedOut) l.store.setState(STATE.lightToken, JSON.stringify({ ...previous, refused: false } satisfies LightSignIn));
    return;
  }
  const file = l.config.lightTokenFile;
  if (previous.browser) return;
  if (file && (previous.session || previous.mcas || fs.existsSync(sessionFile(file)))) {
    if (!previous.session) l.store.setState(STATE.lightToken, JSON.stringify({ ...previous, session: true } satisfies LightSignIn));
    const stored = l.token.stored();
    if (Date.now() < renewed.retryAt) return;
    try {
      if (!stored) throw new NeedsSignIn("no refresh token stored");
      if (!previous.refused && stored.expiresOn * 1000 - Date.now() > 4 * 3600_000) return;
      const fresh = previous.mcas ? await new McasSession(mcasSessionFile(file)).renew(stored) : await new SessionAuth(sessionFile(file)).renew(stored);
      LightToken.save(file, fresh);
      l.token.renewAll();
      l.signedOut = false;
      renewed.retryAt = 0;
      const next = { at: previous.at || nowSeconds(), expiresOn: fresh.expiresOn, refused: false, session: true, ...(previous.mcas ? { mcas: true } : {}) } satisfies LightSignIn;
      l.store.setState(STATE.lightToken, JSON.stringify(next));
      if (previous.expiresOn !== fresh.expiresOn) log.info("light", "Microsoft session renewed without browser", { until: new Date(fresh.expiresOn * 1000).toISOString() });
    } catch (e) {
      renewed.retryAt = Date.now() + (e instanceof NeedsSignIn ? 5 * 60_000 : 60_000);
      if (e instanceof NeedsSignIn) {
        l.store.setState(STATE.lightToken, JSON.stringify({ ...previous, browser: true } satisfies LightSignIn));
        log.info("light", "Microsoft session needs browser renewal");
      } else log.warn("light", errorText(e));
    }
    return;
  }
  const s = l.token.stored();
  if (!s?.expiresOn || renewed.for === s.expiresOn || s.expiresOn * 1000 - Date.now() > RENEW_BEFORE_MS) return;
  renewed.for = s.expiresOn;
  l.token.renewAll();
  for (const scope of [IC3, CHATSVCAGG, SPACES, PRESENCE]) await l.token.accessToken(scope).catch(() => undefined);
  log.info("light", "access tokens renewed ahead of the end of the sign-in");
}

// Who you are, from the access token; the identity row of the account when the browser never wrote one
async function identify(l: Light) {
  const auth = await l.api.auth({});
  if (!auth.oid) throw new Error("no object id in the access token");
  const saved = parseState(Identity, l.store.getState(STATE.me));
  // a slot mapped to a shared account reads that account only, and never the chats of a slot signed in as someone else
  const broker = l.config.sharedBroker?.account.toLowerCase();
  if (broker) {
    const upn = (auth.upn ?? "").toLowerCase();
    if (upn !== broker) throw new SignedOut(`the shared broker gave a token of ${upn || "an unknown account"}, not of ${broker}`);
    if (saved.email && saved.email.toLowerCase() !== broker) throw new SignedOut(`slot signed in as ${saved.email}, not the shared account ${broker}: remove this Teams account, the shared account gets a new one`);
  }
  l.me = { oid: auth.oid, name: saved.name || auth.name || "" };
  if (!l.store.getState(STATE.me)) l.store.setState(STATE.me, JSON.stringify({ ...saved, name: auth.name ?? "", email: auth.upn ?? "" }));
}

// Chats whose messages are read for a name, in one read of the list: each once per last message
const AUTHOR_READS = 3;

// A chat with a person neither look-up names: the names the messages of the chat carry. A 1:1 chat whose other person
// never wrote in its last messages stays out of the list until they write, and a message then names them.
async function nameFromMessages(l: Light, listed: readonly CsaChat[]) {
  let reads = 0;
  for (const c of unnamedChats(listed, l.me.oid, l.people)) {
    const last = c.lastMessage?.id ?? "";
    if (reads >= AUTHOR_READS || l.authorsRead.get(c.id) === last) continue;
    reads++;
    l.authorsRead.set(c.id, last);
    try {
      for (const [mri, p] of await l.api.authors(c.id)) if (!l.people.has(mri)) l.people.set(mri, p);
    } catch (e) {
      log.warn("chats", `names of ${c.isOneOnOne ? "a 1:1 chat" : "a group chat"}: ${errorText(e)}`);
    }
  }
}

// The chat list: saved complete, new messages notified as the browser agent does (src/agent/jobs/chat-list.ts)
export async function readList(l: Light): Promise<boolean> {
  try {
    if (!l.me.oid) await identify(l);
    const chats = await l.api.chats();
    const listed = listedChats(chats);
    const missing = unnamedPeople(listed, l.me.oid, l.people);
    if (missing.length) for (const [mri, p] of await l.api.people(missing).catch(() => new Map())) l.people.set(mri, p);
    await nameFromMessages(l, listed);
    const mine = `8:orgid:${l.me.oid}`;
    const watched = [...new Set([mine, ...listed.filter((c) => c.isOneOnOne).map((c) => othersOf(c, l.me.oid)[0]).filter(Boolean)])];
    const presence = await l.api.presence(watched).catch(() => new Map());
    const me = parseState(Identity, l.store.getState(STATE.me));
    const notes = await l.api.notesLast().catch(() => null);
    const { rows, ids } = lightList(chats, {
      me: l.me.oid,
      names: l.people,
      presence,
      mentioned: l.mentioned,
      now: new Date(),
      notes: notes && { name: `${me.name || l.me.name} (You)`, content: notes.content, time: notes.time },
    });
    l.list = { ids, names: new Map([...ids].map(([name, id]) => [id, name])), members: new Map(chats.map((c) => [c.id, othersOf(c, l.me.oid)])) };
    l.store.saveChats(rows, true);
    l.store.setState(STATE.lastScanTs, String(nowSeconds()));
    const own = presenceWord(presence.get(mine));
    if (own) l.store.setState(STATE.presence, own);
    await notifyNew(l, rows);
    l.scanAt = Date.now();
    l.error = "";
    l.signedOut = false;
    return true;
  } catch (e) {
    if (!refused(l, e)) {
      l.error = errorText(e);
      log.warn("chats", l.error);
    }
    return false;
  }
}

async function notifyNew(l: Light, rows: Parameters<Light["detector"]["scan"]>[0]) {
  for (const { chat, body } of l.detector.scan(rows)) {
    const shown = inApp(l, chat);
    log.info("NEWMSG", chat, { preview: body.slice(0, 50), inApp: shown || undefined });
    void saveChat(l, chat).catch(() => undefined);
    if (shown) void markRead(l, chat);
    else await l.notifier.message(chat, body, chat);
  }
  for (const chat of l.detector.takeOwn()) void saveChat(l, chat).catch(() => undefined);
  // a muted chat with something new: the feed tells whether it is a mention of you
  if (l.detector.takeMuted().length) l.due.activity = 0;
}

// The service gives more of the feed than the page shows (prod, 2026-11-03: 40 items back three weeks, 29 in the page):
// at its first read the light agent takes the items older than this as told, so a change of mode pushes no call or
// mention of weeks ago; newer ones may have come while the account changed mode, and push
const TOLD_BEFORE_START_MS = 10 * 60_000;

function tellOld(l: Light, items: readonly Notification[], since: number) {
  const old = items.filter((n) => (Date.parse(n.activity.activityTimestamp ?? "") || 0) < since).map((n) => String(n.activity.activityId));
  for (const key of [STATE.callsTold, STATE.mentionsTold]) {
    const raw = l.store.getState(key);
    const told = raw ? parseState(z.array(z.string()).catch([]), raw, []) : [];
    l.store.setState(key, JSON.stringify(union(told, old)));
  }
}

// The Activity feed: saved, its missed calls and the mentions the list does not tell pushed (src/agent/jobs/activity.ts)
export async function readFeed(l: Light): Promise<boolean> {
  if (!l.me.oid) return false;
  try {
    const items = await l.api.notifications();
    if (!l.feedRead) tellOld(l, items, l.startedAt - TOLD_BEFORE_START_MS);
    l.feedRead = true;
    const feed = lightFeed(items, (id) => l.list.names.get(id) ?? "", new Date());
    l.mentioned = new Set(items.filter((n) => !n.read && /mention/i.test(n.activity.activityType ?? "") && n.activity.sourceThreadId).map((n) => n.activity.sourceThreadId!));
    if (feed.length) l.store.saveActivity(feed);
    l.store.setState(STATE.activityTs, String(nowSeconds()));
    await pushMissedCalls(l);
    await pushMentions(l);
    return true;
  } catch (e) {
    if (!refused(l, e)) log.warn("activity", errorText(e));
    return false;
  }
}

// The health row of the web app, as the browser agent writes it (src/agent/jobs/health.ts)
async function writeHealth(l: Light) {
  const now = nowSeconds();
  const poll = l.config.lightPoll;
  const fresh = !!l.scanAt && Date.now() - l.scanAt < (2 * poll + 15) * 1000;
  const teams: TeamsState = l.signedOut ? "login" : fresh ? "ok" : l.scanAt || !l.error ? "loading" : "err";
  const h: AgentHealth = {
    cdp: "ok",
    ts: now,
    teams,
    push_subs: l.notifier.deviceCount(),
    last_msg_ts: l.store.lastNotificationTs(),
    last_scan_ts: Number(l.store.getState(STATE.lastScanTs)) || 0,
    watcher: fresh ? "ok" : "stale",
    overall: teams === "login" || teams === "err" ? "red" : fresh ? "green" : "yellow",
  };
  const w = parseState(Watch, l.store.getState(STATE.loginWatch));
  const { next, push } = watchProblem(teams === "login" ? "problem" : teams === "ok" ? "fine" : "unknown", w, { armed: !!l.store.getState(STATE.me), after: SIGN_IN_AFTER, now });
  l.store.setState(STATE.loginWatch, JSON.stringify(next));
  if (push === "problem") {
    log.warn("SESSION", "light account signed out: alert pushed");
    await l.notifier.alert("Teams signed out", l.config.env?.LOCAL_RELAY === "1" ? l.config.alerts.signIn : "Microsoft requires sign-in: open this account's remote desktop and sign in again.");
  } else if (push === "fine") {
    await l.notifier.alert("Teams back", "Signed in again: messages are relayed.");
  }
  l.store.setState(STATE.teamsStatusPrev, teams);
  l.store.setState(STATE.health, JSON.stringify(h));
  l.health = h;
}

// The chat the app shows now, read again every few seconds: its new messages show as they come
async function readViewing(l: Light) {
  const chat = l.store.getState(STATE.activeChat);
  if (chat && inApp(l, chat)) await saveChat(l, chat).catch((e: unknown) => void refused(l, e));
}

// The apps whose tokens Teams calling takes: Teams web (the sign-in of a slot's own browser) and Teams desktop/mobile (the
// calendar agent asks the Teams resources of an Outlook Mobile sign-in as this one)
const TEAMS_APPS = new Set(["5e3ce6c0-2b1f-4285-8d4b-75ee78787346", "1fec8e78-bce4-4aaf-ab1b-5451cc387264"]);
// light agents already told that calls are off on their shared account
const noCallsTold = new WeakSet<Light>();

function appOf(token: string): string {
  try {
    return String((JSON.parse(Buffer.from(token.split(".")[1] ?? "", "base64url").toString("utf8")) as { appid?: unknown }).appid ?? "");
  } catch {
    return "";
  }
}

// The calling worker of this account follows its Calls switch: started when on, stopped (calls end) when off. On a shared
// Microsoft account only when its token is of a Teams app: Teams calling (authsvc authz) refuses any other with 410
// ApiRestricted (an Outlook web sign-in, or a token the agent cached before it asked as Teams), and the worker would ask
// again every 10 s for as long as the slot runs.
export async function syncNativeCalls(l: Light, want: boolean, make: (l: Light) => NonNullable<Light["calls"]> = (x) => new NativeCalls(x)) {
  if (want && !l.calls && l.token.brokerBacked && !TEAMS_APPS.has(appOf(await l.token.accessToken(SPACES)))) {
    if (!noCallsTold.has(l)) log.info("calling", "not available yet on this shared Microsoft account: its token is not of a Teams app; chats and notifications only");
    noCallsTold.add(l);
    want = false;
  }
  if (want && !l.calls) {
    if (!l.me.oid) await identify(l);
    l.calls = make(l);
    await l.calls.start().catch((e) => {
      log.warn("calling", errorText(e));
      l.calls?.schedule();
    });
  } else if (!want && l.calls) {
    log.info("calling", "switched off for this account");
    l.calls.stop();
    l.calls = undefined;
  }
  l.calls?.refreshJoin();
}

export async function runLight(l: Light, signal?: AbortSignal): Promise<void> {
  const nativeAllowed = l.config.nativeCalls;
  const callsWanted = () => nativeAllowed && (l.callsWanted?.() ?? true);
  if (nativeAllowed) {
    // the light host aborts the signal of its slots and owns the process signals: a call ends at once either way, not
    // after the read in progress
    if (signal) signal.addEventListener("abort", () => l.calls?.stop(), { once: true });
    else {
      process.once("SIGTERM", () => l.calls?.stop());
      process.once("SIGINT", () => l.calls?.stop());
    }
    await syncNativeCalls(l, callsWanted()).catch((e) => log.warn("calling", errorText(e)));
  }
  const handlers = lightHandlers({ list: () => readList(l), activity: () => readFeed(l) });
  const renewed = { for: 0, retryAt: 0 };
  let healthAt = 0;
  let viewingAt = 0;
  let renewalAt = 0;
  let presenceAt = 0;
  let callsAt = Date.now() + 5_000;
  // Call controls have their own lane: a chat-list read or message command must not hold an answer or hang-up.
  if (nativeAllowed && !moving(l.files)) l.store.interruptedCommands();
  let commandsBusy = false;
  const commandTimer = nativeAllowed ? setInterval(() => {
    if (commandsBusy) return;
    commandsBusy = true;
    void runLightCommands(l, handlers, "calls").catch(e => log.warn("cmd", errorText(e))).finally(() => { commandsBusy = false; });
  }, 250) : null;
  commandTimer?.unref();
  while (!signal?.aborted) {
    const now = Date.now();
    try {
      // an account not known yet is asked for by the read of the list
      if (nativeAllowed && now >= callsAt && (l.calls || l.me.oid)) {
        callsAt = now + 5_000;
        await syncNativeCalls(l, callsWanted());
      }
      // Local SignIn owns session renewal and closes Chromium after the token exchange.
      if (now >= renewalAt && l.config.env?.LOCAL_RELAY !== "1") {
        renewalAt = now + 60_000;
        await renewSignIn(l, renewed);
      }
      if (now >= presenceAt) {
        presenceAt = now + PRESENCE_EVERY_MS;
        await l.api.keepActive().catch((e: unknown) => { if (!refused(l, e)) log.warn("presence", errorText(e)); });
      }
      if (now >= l.due.list) {
        l.due.list = now + l.config.lightPoll * 1000;
        await readList(l);
        await l.status?.poll(l);
      }
      if (now >= l.due.activity) {
        l.due.activity = now + l.config.lightPoll * 1000;
        await readFeed(l);
      }
      if (now >= viewingAt) {
        viewingAt = now + VIEWING_EVERY_MS;
        await readViewing(l);
      }
      if (now >= healthAt) {
        healthAt = now + HEALTH_EVERY_MS;
        await writeHealth(l);
      }
      await runLightCommands(l, handlers, commandTimer ? "other" : "all");
    } catch (e) {
      log.warn("loop", errorText(e));
    }
    await sleep(250);
  }
  if (commandTimer) clearInterval(commandTimer);
  l.calls?.stop();
}
