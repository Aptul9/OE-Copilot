// Both ways into a meeting from the phone in the local Google Chrome, headless, with the CSS of the app: Join in the header
// of a meeting chat and Join a meeting with a pasted link, on the real MeetingSurface, banner, sound and toasts of
// test/join-flow-page.tsx. The services answer from the routes of the test, built by key from meeting-replies.json; links
// come from the synthetic cases of links.json. Chrome has no outbound network: whatever is neither the page nor a mocked
// route is aborted and counted, and every test says the count is zero. Clicks are real input at the middle of the
// element, as test/call-ring.test.ts does, and the page is read through CDP without a user gesture.
import fs from "node:fs";
import path from "node:path";
import tailwind from "@tailwindcss/postcss";
import { build } from "esbuild";
import { chromium, type Browser, type BrowserContext, type CDPSession, type Page, type Route } from "playwright-core";
import postcss from "postcss";
import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import type { Account } from "@/lib/client";
import { meetingLinkIn, NOTE_FRESH_MS } from "@/lib/meeting";

const APP = path.join(__dirname, "..");
const read = (file: string) => JSON.parse(fs.readFileSync(path.join(APP, "webapp-rs/src", file), "utf8")) as unknown;

type Row = { id: string; status: number; body: Record<string, unknown> };
type Replies = {
  must_not_contain: string[];
  routes: Record<string, { success: Row[]; refusals: Row[] }>;
  reason_texts_phone_side: Record<string, string | { chat: string; link: string }>;
};
const replies = read("routes/meeting-replies.json") as Replies;
const rows = new Map(Object.values(replies.routes).flatMap((r) => [...r.success, ...r.refusals]).map((r): [string, Row] => [r.id, r]));
const row = (id: string): Row => {
  const r = rows.get(id);
  if (!r) throw new Error(`no row ${id} in meeting-replies.json`);
  return r;
};
const reason = (key: string) => {
  const t = replies.reason_texts_phone_side[key];
  return typeof t === "string" ? t : t.link;
};

type LinkCase = { id: string; text: string; kind: "code" | "ids" | null };
const linkCases = (read("calling/meeting/links.json") as { cases: LinkCase[] }).cases;
const linkCase = (id: string) => {
  const c = linkCases.find((l) => l.id === id);
  if (!c) throw new Error(`no case ${id} in links.json`);
  return c.text;
};
// a link with a passcode, and a text the grammar refuses
const LINK = linkCase("L-002");
const BAD = linkCases.find((l) => l.kind === null && /^[\x21-\x7e]+$/.test(l.text) && meetingLinkIn(l.text) === null && !/teams\.live\.com/.test(l.text))?.text ?? "";
// every part of the links that must not stay anywhere in the page
const MARKERS = replies.must_not_contain;

const ORIGIN = "https://join.test";
const TITLE = "TeamsRelay join test";
const OBS = String(row("M-S2").body.obs);
const OBS_CHANGED = "fedcba9876543210";
// the phone clock the page starts from, where a test installs it
const START = Date.UTC(2027, 0, 15, 9, 0, 0);
const SINCE = 1_790_000_000_000;

const account = (slot: number, tenant: string, more: Partial<Account> = {}): Account => ({
  slot,
  name: `Test User ${slot}`,
  email: `test.user${slot}@contoso.example`,
  tenant,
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
  ...more,
});
const A2 = account(2, "Contoso Srl");
const A4 = account(4, "Fabrikam Spa");
const MEETING = { name: "Weekly sync", kind: "meeting" };

type View = { acc: number; accounts: Account[]; chat: { name: string; kind: string } | null; streamUp: boolean; visible: boolean };
type Reply = { status: number; body: unknown };
type Sent = { method: string; path: string; body: string; status?: number };
type Mock = (body: Record<string, unknown>) => Reply | Promise<Reply>;
type C = {
  ctx: BrowserContext;
  page: Page;
  cdp: CDPSession;
  view: View;
  // the pages errors, the requests that were neither the page nor a mocked route, and every request of a mocked route
  errors: string[];
  aborted: string[];
  sent: Sent[];
  mock: Record<string, Mock>;
  // what the web app holds of the chat: the join of the mock takes this obs only
  serverObs: string;
  // the phone's clock in ms since the epoch: the time the page started at, moved by tick where the page clock is installed
  now: number;
  gates: (() => void)[];
  touch: boolean;
};

let js = "";
let html = "";
let browser: Browser;
const opened: C[] = [];
// the requests of every test that were neither the page nor a mocked route
const strays: string[] = [];

beforeAll(async () => {
  const out = await build({
    entryPoints: [path.join(__dirname, "join-flow-page.tsx")],
    bundle: true,
    write: false,
    format: "iife",
    platform: "browser",
    jsx: "automatic",
    define: { "process.env.NODE_ENV": '"production"' },
    tsconfig: path.join(APP, "tsconfig.json"),
    logLevel: "silent",
  });
  js = out.outputFiles[0].text;
  const globals = path.join(APP, "src/app/globals.css");
  const css = await postcss([tailwind({ base: APP })]).process(fs.readFileSync(globals, "utf8"), { from: globals });
  html = `<!doctype html><html lang="en"><head><meta name="viewport" content="width=device-width, initial-scale=1"><title>${TITLE}</title><style>${css.css}</style></head><body><div id="root"></div><script>${js}</script></body></html>`;
  browser = await chromium.launch({ channel: "chrome", headless: true, args: ["--autoplay-policy=no-user-gesture-required"] });
}, 120_000);

afterEach(async () => {
  for (const c of opened.splice(0)) {
    c.gates.forEach((release) => release());
    await c.ctx.close().catch(() => undefined);
  }
});

afterAll(async () => {
  await browser?.close();
});

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
// the page answers inside a second on a free host, and Step 3 runs on two CPUs: a poll waits up to five
const POLL = { timeout: 5000 };
const ok = (id: string): Reply => ({ status: row(id).status, body: row(id).body });
const DONE: Reply = { status: 200, body: { status: "done", result: null } };
const failed = (why: string): Reply => ({ status: 200, body: { status: "failed", result: { reason: why } } });
// The reply of the web app to a poll, from the row of `id`: its ts is the phone's clock at the time of the reply (plus
// `drift` seconds), since the 1700000000 of the rows is a fictitious time; a reply with no ts (a cold open) stays as it is
const note = (c: C, id: string, drift = 0, obs?: string): Reply => {
  const r = row(id);
  const stamped = r.body.ts === 0 ? r.body : { ...r.body, ts: Math.floor(c.now / 1000) + drift };
  return { status: r.status, body: obs === undefined ? stamped : { ...stamped, obs } };
};

// The mocked routes of a page, by path. A request to any other path, or to another origin, is aborted and counted.
function routes(c: C): Record<string, Mock> {
  return {
    "/api/meeting": () => note(c, "M-S2"),
    "/api/call/join": (b) => (b.obs === c.serverObs ? ok("J-S1") : ok("J-R7b")),
    "/api/call/join-link": () => ok("L-S1"),
    "/api/cmd/:id": () => DONE,
    "/api/call/hangup": () => ok("J-S1"),
    "/api/call/mute": () => ok("J-S1"),
  };
}

async function answer(c: C, route: Route) {
  const req = route.request();
  // blob: and data: URLs are the page's own (its audio worklet is a blob), not network
  if (!/^https?:/.test(req.url())) return route.continue();
  const url = new URL(req.url());
  if (url.origin === ORIGIN && url.pathname === "/") return route.fulfill({ contentType: "text/html", body: html });
  // the icon the tab asks for, part of the page
  if (url.origin === ORIGIN && url.pathname === "/favicon.ico") return route.fulfill({ status: 204 });
  const key = url.pathname.replace(/^\/api\/cmd\/\d+$/, "/api/cmd/:id");
  // the follow-up of a command is a GET, as the app sends it
  const mock = url.origin === ORIGIN && (key !== "/api/cmd/:id" || req.method() === "GET") ? c.mock[key] : undefined;
  if (!mock) {
    c.aborted.push(req.url());
    strays.push(req.url());
    return route.abort();
  }
  const sent: Sent = { method: req.method(), path: url.pathname + url.search, body: req.postData() ?? "" };
  c.sent.push(sent);
  let body: Record<string, unknown> = {};
  try {
    body = JSON.parse(sent.body) as Record<string, unknown>;
  } catch {
    // a request with no body
  }
  const r = await mock(body);
  sent.status = r.status;
  return route.fulfill({ status: r.status, contentType: "application/json", body: JSON.stringify(r.body) });
}

type Opts = { clock?: boolean; touch?: boolean; size?: { width: number; height: number }; browser?: Browser };

// A new page of the app on its own: the accounts and the chat are given afterwards (view). With the clock, the page
// time is the phone's and stands still until tick moves it.
async function open(o: Opts = {}): Promise<C> {
  const ctx = await (o.browser ?? browser).newContext({ viewport: o.size ?? { width: 1280, height: 800 }, hasTouch: !!o.touch });
  const page = await ctx.newPage();
  const c: C = {
    ctx,
    page,
    cdp: await ctx.newCDPSession(page),
    view: { acc: 2, accounts: [A2, A4], chat: MEETING, streamUp: true, visible: true },
    errors: [],
    aborted: [],
    sent: [],
    mock: {},
    serverObs: OBS,
    now: Date.now(),
    gates: [],
    touch: !!o.touch,
  };
  c.mock = routes(c);
  opened.push(c);
  page.on("pageerror", (e) => c.errors.push(e.message));
  await ctx.route("**/*", (route) => void answer(c, route).catch(() => undefined));
  if (o.clock) await page.clock.install({ time: START });
  await page.goto(`${ORIGIN}/`);
  await expect.poll(() => run(c, "typeof window.setView"), { timeout: 10_000 }).toBe("function");
  if (o.clock) {
    await page.clock.pauseAt(START + 60_000);
    c.now = START + 60_000;
  }
  return c;
}

// An expression evaluated in the page as its own code would run: no user gesture
async function run<T>(c: C, expression: string): Promise<T> {
  const r = await c.cdp.send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: false });
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
  return r.result.value as T;
}

// The accounts, the chat on screen and the state of the stream the page shows; what is not given stays as it was
const view = (c: C, v: Partial<View> = {}) => {
  c.view = { ...c.view, ...v };
  return run(c, `window.setView(${JSON.stringify(c.view)})`);
};
const setCalls = (c: C, calls: object[]) => run(c, `window.setCalls(${JSON.stringify(calls)})`);
const setEnds = (c: C, ends: object[]) => run(c, `window.setCallEnds(${JSON.stringify(ends)})`);

// A gate for the answer of a route: the request is recorded when it arrives and answered when the test lets it go
function hold(c: C) {
  let release!: () => void;
  const wait = new Promise<void>((r) => (release = r));
  c.gates.push(release);
  return { wait, release };
}

// The page clock moves, then the page answers whatever it asked for
async function tick(c: C, ms: number) {
  await c.page.clock.runFor(ms);
  c.now += ms;
  await sleep(150);
}

const HEADER = 'button[aria-label="Join Weekly sync"]';
const SIDEBAR = 'button[aria-label="Join a meeting"]';
const ASK = '[role="alertdialog"] button';
const DIALOG = '[role="dialog"] button[type="submit"]';
const FIELD = 'input[aria-label="Teams meeting link"]';

const shows = (c: C, text: string) => run<boolean>(c, `document.body.innerText.includes(${JSON.stringify(text)})`);
const until = (c: C, text: string, shown = true) => expect.poll(() => shows(c, text), { timeout: 5000 }).toBe(shown);
const present = (c: C, selector: string) => run<boolean>(c, `!!document.querySelector(${JSON.stringify(selector)})`);
const untilPresent = (c: C, selector: string, on = true) => expect.poll(() => present(c, selector), { timeout: 5000 }).toBe(on);
const toasts = (c: C) => run<string[]>(c, `[...document.querySelectorAll("[data-sonner-toast]")].map((t) => t.textContent)`);
const posts = (c: C, p: string) => c.sent.filter((s) => s.method === "POST" && s.path.split("?")[0] === p);
const polls = (c: C, a?: number) => c.sent.filter((s) => s.path.startsWith("/api/meeting") && (a === undefined || s.path.endsWith(`a=${a}`)));
const clicked = (c: C) => run<number | undefined>(c, "window.selected");

// The middle of the element matching `selector` whose text or label holds `text`
async function middle(c: C, selector: string, text: string) {
  const at = await run<{ x: number; y: number } | null>(
    c,
    `(() => {
      const el = [...document.querySelectorAll(${JSON.stringify(selector)})].find((e) => (e.textContent + " " + (e.getAttribute("aria-label") ?? "")).includes(${JSON.stringify(text)}));
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
    })()`,
  );
  if (!at) throw new Error(`no ${selector} with "${text}"`);
  return at;
}

// A real click (trusted input), or a tap on a phone, in the middle of the element
async function click(c: C, selector: string, text = "", times = 1) {
  const at = await middle(c, selector, text);
  if (c.touch) await c.page.touchscreen.tap(at.x, at.y);
  else if (times === 2) await c.page.mouse.dblclick(at.x, at.y);
  else await c.page.mouse.click(at.x, at.y);
}

// The text of a paste into the field the dialog shows
async function paste(c: C, text: string) {
  await click(c, FIELD);
  await c.page.keyboard.press("ControlOrMeta+A");
  await c.page.keyboard.insertText(text);
}

// The dialogs of Radix grow in over 100 ms: nothing is clicked in them before they stand
const settle = () => sleep(250);

// The sidebar button, and the dialog it opens
async function openDialog(c: C) {
  await click(c, SIDEBAR);
  await until(c, "Audio only, on");
  await settle();
}

// The header button, and the confirmation it opens
async function openAsk(c: C) {
  await click(c, HEADER);
  await until(c, "Join Weekly sync?");
  await settle();
}

const submit = (c: C) => click(c, DIALOG);
const accept = (c: C) => click(c, ASK, "Join");

// Everything the page keeps where a link or a passcode could be found: its DOM (without its own script), the values of
// its fields, its storage, its title, its address and the state of its history
const traces = (c: C) =>
  run<string>(
    c,
    `(() => {
      const body = document.body.cloneNode(true);
      body.querySelectorAll("script").forEach((s) => s.remove());
      const fields = [...document.querySelectorAll("input,textarea")].map((e) => e.value);
      return JSON.stringify([body.outerHTML, fields, { ...localStorage }, { ...sessionStorage }, document.title, location.href, history.state]);
    })()`,
  );
const leaves = async (c: C) => {
  const t = await traces(c);
  for (const m of MARKERS) expect(t, m).not.toContain(m);
};

const person = (name: string, muted = false, lobby = false) => ({ name, muted, lobby });
const meetingCall = (phase: "joining" | "lobby" | "in", extra: object = {}) => ({
  acc: 2,
  caller: "Weekly sync",
  since: SINCE,
  active: true,
  meeting: { phase, count: 0, waiting: 0, people: [], ...extra },
});
const LOBBY = meetingCall("lobby");
const PEOPLE = [person("Anna Example"), person("Bob Example", true), person("Carla Example", false, true)];
const IN = meetingCall("in", { count: 2, waiting: 1, people: PEOPLE });
// the same call as a stream that sends no list of people would carry it
const IN_NO_PEOPLE = { ...IN, meeting: { phase: "in", count: 2, waiting: 1 } };

describe("the meeting join from the phone, in Chrome", () => {
  it("a_chat_join_from_the_header_runs_the_real_flow_and_the_banner_follows_it", async () => {
    const c = await open();
    await view(c);
    await untilPresent(c, HEADER);
    await openAsk(c);
    await accept(c);
    await expect.poll(() => posts(c, "/api/call/join").length, POLL).toBe(1);

    // the sound of the real class started from the tap, before the first request of the join
    const order = await run<string[]>(c, "window.order");
    const started = order.indexOf("answered.start 2");
    const first = order.findIndex((l) => l.startsWith("POST /api/call/join?"));
    expect(started).toBeGreaterThan(-1);
    expect(started).toBeLessThan(first);
    expect(await run(c, "window.sockets.map((s) => s.url)")).toEqual([expect.stringMatching(/\?a=2$/)]);
    // the chat name and the handle of the last reply, and no link anywhere
    const join = posts(c, "/api/call/join")[0];
    expect(join.path).toBe("/api/call/join?a=2");
    expect(JSON.parse(join.body)).toEqual({ name: "Weekly sync", obs: OBS });
    expect(posts(c, "/api/call/join-link")).toEqual([]);
    expect(c.sent.filter((s) => /link/i.test(s.path + s.body) || MARKERS.some((m) => s.path.includes(m) || s.body.includes(m)))).toEqual([]);

    // Joining, the lobby card, the meeting card with its count and People
    await until(c, "Joining Weekly sync");
    await untilPresent(c, HEADER, false);
    await setCalls(c, [LOBBY]);
    await until(c, "Waiting in the lobby of Weekly sync");
    await until(c, "Waiting to be let in");
    await until(c, "Joining Weekly sync", false);
    await setCalls(c, [IN]);
    await until(c, "In meeting Weekly sync");
    await until(c, "2 people, 1 waiting");
    await click(c, "[role=alert] button", "People");
    await until(c, "Anna Example");
    await until(c, "Carla Example");

    // the same call again with no list of people: nothing fails, the card stays, the panel is gone
    await setCalls(c, [IN_NO_PEOPLE]);
    await until(c, "Anna Example", false);
    await sleep(300);
    expect(c.errors).toEqual([]);
    expect(await shows(c, "In meeting Weekly sync")).toBe(true);
    expect(await shows(c, "2 people, 1 waiting")).toBe(true);
    await setCalls(c, [IN]);
    await until(c, "In meeting Weekly sync");

    // Mute and Leave are posted to their routes
    await click(c, "[role=alert] button", "Mute");
    await expect.poll(() => posts(c, "/api/call/mute").length, POLL).toBe(1);
    expect(posts(c, "/api/call/mute")[0].path).toBe("/api/call/mute?a=2");
    expect(JSON.parse(posts(c, "/api/call/mute")[0].body)).toEqual({ on: true });
    await until(c, "Unmute");
    await click(c, "[role=alert] button", "Leave");
    await expect.poll(() => posts(c, "/api/call/hangup").length, POLL).toBe(1);
    expect(posts(c, "/api/call/hangup")[0].path).toBe("/api/call/hangup?a=2");
    expect(JSON.parse(posts(c, "/api/call/hangup")[0].body)).toEqual({});
    await until(c, "Leaving the meeting");
    await expect.poll(() => run(c, "window.sockets[0].closed"), POLL).toBe(true);
    await setCalls(c, []);
    await until(c, "In meeting Weekly sync", false);

    // a meeting that ended: the user's own leave raises no toast, a refusal at the door raises one, however often the
    // stream repeats it
    await setEnds(c, [{ acc: 2, caller: "Weekly sync", since: SINCE, end: "left" }]);
    await sleep(400);
    expect(await toasts(c)).toEqual([]);
    const denied = { acc: 2, caller: "Weekly sync", since: SINCE + 60_000, end: "denied" };
    await setEnds(c, [denied]);
    await expect.poll(() => toasts(c).then((t) => t.length), POLL).toBe(1);
    expect((await toasts(c))[0]).toContain("Not let in");
    await setEnds(c, [denied]);
    await setEnds(c, [{ acc: 2, caller: "Weekly sync", since: SINCE, end: "left" }, denied]);
    await sleep(400);
    expect(await toasts(c)).toHaveLength(1);
    expect(c.errors).toEqual([]);
    expect(c.aborted).toEqual([]);
  }, 120_000);

  it("a_link_join_without_a_chat_pastes_validates_posts_and_leaves_no_trace", async () => {
    const c = await open();
    await view(c, { chat: null });
    await untilPresent(c, SIDEBAR);
    expect(await present(c, HEADER)).toBe(false);
    const history = await run<number>(c, "history.length");

    // the dialog names the account; a text that is not a link sends nothing
    await openDialog(c);
    await until(c, "Audio only, on Contoso Srl.");
    await paste(c, BAD);
    await submit(c);
    await until(c, "No Teams meeting in this text");
    expect(posts(c, "/api/call/join-link")).toEqual([]);
    expect(c.sent).toEqual([]);

    // a link typed and the dialog closed: nothing of it stays, and the field is empty when the dialog opens again
    await paste(c, LINK);
    await until(c, "No Teams meeting in this text", false);
    await c.page.keyboard.press("Escape");
    await until(c, "Audio only, on", false);
    await leaves(c);
    await openDialog(c);
    expect(await run(c, `document.querySelector(${JSON.stringify(FIELD)}).value`)).toBe("");
    await c.page.keyboard.press("Escape");
    await until(c, "Audio only, on", false);

    // a refused answer says why, and Join is offered again, enabled once a link is pasted
    let refused = 0;
    for (const why of ["expired", "busy", "unsupported"]) {
      c.mock["/api/cmd/:id"] = () => failed(why);
      const sentBefore = posts(c, "/api/call/join-link").length;
      await openDialog(c);
      expect(await run(c, `document.querySelector(${JSON.stringify(DIALOG)}).disabled`)).toBe(true);
      await paste(c, LINK);
      expect(await run(c, `document.querySelector(${JSON.stringify(DIALOG)}).disabled`)).toBe(false);
      await submit(c);
      await until(c, reason(why));
      await until(c, "Meeting not joined");
      await untilPresent(c, SIDEBAR);
      expect(posts(c, "/api/call/join-link")).toHaveLength(sentBefore + 1);
      await until(c, "Joining Teams meeting", false);
      // the refused join stops the sound its tap started, and the socket of that sound is closed
      refused++;
      await expect.poll(() => run(c, `window.order.filter((l) => l === "answered.stop 2").length`), POLL).toBe(refused);
      expect(await run(c, "window.sockets.length === " + refused + " && window.sockets.every((s) => s.closed)")).toBe(true);
    }
    expect(posts(c, "/api/call/join-link").map((s) => JSON.parse(s.body))).toEqual([{ link: LINK }, { link: LINK }, { link: LINK }]);

    // the join that goes through, with the answer held: the link left in the body of one request, the URL holds the
    // account only, the field is empty and nothing of the link is anywhere in the page, a double tap sends one request
    c.mock["/api/cmd/:id"] = () => DONE;
    const gate = hold(c);
    c.mock["/api/call/join-link"] = async () => {
      await gate.wait;
      return ok("L-S1");
    };
    await openDialog(c);
    await paste(c, LINK);
    // a double click: the second click lands on a dialog that is already closing, so it never reaches the `sending` guard of
    // JoinLink.submit (JoinLink.tsx:34); this clause shows the dialog sends once, not that the guard holds
    await click(c, DIALOG, "", 2);
    await expect.poll(() => posts(c, "/api/call/join-link").length, POLL).toBe(4);
    await sleep(400);
    expect(posts(c, "/api/call/join-link")).toHaveLength(4);
    const sent = posts(c, "/api/call/join-link")[3];
    expect(sent.path).toBe("/api/call/join-link?a=2");
    expect(JSON.parse(sent.body)).toEqual({ link: LINK });
    expect(c.sent.filter((s) => MARKERS.some((m) => s.path.includes(m)))).toEqual([]);
    expect(await run(c, `[...document.querySelectorAll("input,textarea")].map((e) => e.value)`)).toEqual([]);
    await until(c, "Joining Teams meeting");
    await leaves(c);
    gate.release();
    await expect.poll(() => c.sent.filter((s) => s.path.startsWith("/api/cmd/")).length, POLL).toBeGreaterThan(3);
    await setCalls(c, [{ ...LOBBY, caller: "Teams meeting" }]);
    await until(c, "Waiting in the lobby of Teams meeting");
    await leaves(c);
    expect(await run(c, "history.length")).toBe(history);
    expect(await run(c, "document.title")).toBe(TITLE);
    expect(await run(c, "location.href")).toBe(`${ORIGIN}/`);
    expect(await run(c, "localStorage.length + sessionStorage.length")).toBe(0);
    expect(c.errors).toEqual([]);
    expect(c.aborted).toEqual([]);
  }, 120_000);

  it("account_switch_or_join_invalidation_closes_the_dialog_and_hides_unavailable_controls", async () => {
    // a switch with text typed closes the dialog and clears it; the dialog of the other account posts for it only
    const sw = await open({ clock: true });
    await view(sw, { chat: null });
    await untilPresent(sw, SIDEBAR);
    await openDialog(sw);
    await until(sw, "Audio only, on Contoso Srl.");
    await paste(sw, LINK);
    await view(sw, { acc: 4 });
    await until(sw, "Audio only, on", false);
    expect(sw.sent).toEqual([]);
    await leaves(sw);
    await untilPresent(sw, SIDEBAR);
    await openDialog(sw);
    await until(sw, "Audio only, on Fabrikam Spa.");
    expect(await run(sw, `document.querySelector(${JSON.stringify(FIELD)}).value`)).toBe("");
    await paste(sw, LINK);
    await submit(sw);
    await expect.poll(() => posts(sw, "/api/call/join-link").length, POLL).toBe(1);
    expect(posts(sw, "/api/call/join-link")[0].path).toBe("/api/call/join-link?a=4");
    expect(sw.sent.filter((s) => s.path.endsWith("a=2"))).toEqual([]);
    expect(sw.errors).toEqual([]);

    // no account, a broker, a computer of its own and an account no web app stamped, or one that says it cannot, show
    // neither control, even where a live note was held a moment before
    const hidden: [string, Partial<View>][] = [
      ["account 0", { acc: 0 }],
      ["broker", { accounts: [account(2, "Contoso Srl", { shared: "oe-calendar" }), A4] }],
      ["node", { accounts: [account(2, "Contoso Srl", { light: false, relay: true, host: "office-pc", callJoin: false }), A4] }],
      ["unstamped", { accounts: [account(2, "Contoso Srl", { callJoin: undefined }), A4] }],
      ["callJoin false", { accounts: [account(2, "Contoso Srl", { callJoin: false }), A4] }],
    ];
    const no = await open({ clock: true });
    for (const [what, v] of hidden) {
      await view(no, { acc: 2, accounts: [A2, A4] });
      await untilPresent(no, HEADER);
      await untilPresent(no, SIDEBAR);
      await view(no, v);
      await untilPresent(no, HEADER, false);
      await untilPresent(no, SIDEBAR, false);
      expect(await present(no, '[role="dialog"]'), what).toBe(false);
    }
    expect(no.errors).toEqual([]);

    // an account that stops being able to join while either confirmation is open: both controls go, with the text and
    // the observation, the poll stops and nothing is sent; a positive update brings the link control back at once and
    // the chat control only after a new observation
    const lost: [string, Partial<View>][] = [
      ["binding reset", { accounts: [account(2, "Contoso Srl", { callJoin: false }), A4] }],
      ["restart", { accounts: [account(2, "Contoso Srl", { refreshing: true }), A4] }],
      ["stream loss", { streamUp: false }],
    ];
    for (const [what, v] of lost) {
      for (const entry of ["link", "chat"]) {
        const c = await open({ clock: true });
        await view(c);
        await untilPresent(c, HEADER);
        const seen = polls(c).length;
        if (entry === "link") {
          await openDialog(c);
          await paste(c, LINK);
        } else {
          await openAsk(c);
        }
        await view(c, v);
        await untilPresent(c, HEADER, false);
        await untilPresent(c, SIDEBAR, false);
        await until(c, "Audio only, on", false);
        await until(c, "Join Weekly sync?", false);
        await tick(c, 200);
        await leaves(c);
        expect(await run(c, "getComputedStyle(document.body).pointerEvents"), `${what} ${entry}`).not.toBe("none");
        // ordinary call state stays visible, the page takes taps and the poll is stopped
        await setCalls(c, [{ acc: 4, caller: "Luca Bianchi", since: SINCE, active: true }]);
        await until(c, "In call with Luca Bianchi");
        await click(c, "[role=alert] button", "In call with Luca Bianchi");
        await expect.poll(() => clicked(c), { ...POLL, message: `${what} ${entry}` }).toBe(4);
        const sentBefore = c.sent.length;
        await tick(c, NOTE_FRESH_MS - 20_000);
        expect(c.sent.length, `${what} ${entry}`).toBe(sentBefore);
        expect(polls(c)).toHaveLength(seen);
        await setCalls(c, []);

        // the update that brings the account back: the link control at once, the chat control after a new answer
        const gate = hold(c);
        c.mock["/api/meeting"] = async () => {
          await gate.wait;
          return note(c, "M-S2");
        };
        await view(c, { acc: 2, accounts: [A2, A4], streamUp: true });
        await untilPresent(c, SIDEBAR);
        await expect.poll(() => polls(c).length, { ...POLL, message: `${what} ${entry}` }).toBe(seen + 1);
        await sleep(300);
        expect(await present(c, HEADER), `${what} ${entry}`).toBe(false);
        gate.release();
        await untilPresent(c, HEADER);
        // a tap on a control of the page registers: the pointer lock of the closed dialog is gone
        await openDialog(c);
        expect(await run(c, `document.querySelector(${JSON.stringify(FIELD)}).value`), `${what} ${entry}`).toBe("");
        await c.page.keyboard.press("Escape");
        await until(c, "Audio only, on", false);
        expect(c.errors).toEqual([]);
        expect(c.aborted).toEqual([]);
        await c.ctx.close();
      }
    }
    expect(sw.aborted).toEqual([]);
    expect(no.aborted).toEqual([]);
  }, 180_000);

  it("the_sound_starts_from_the_tap_so_the_page_may_play", async () => {
    const policy = await chromium.launch({ channel: "chrome", headless: true, args: ["--autoplay-policy=document-user-activation-required", "--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream"] });
    try {
      // a fresh page that nobody tapped: the tap of the flow starts the sound, its audio context runs
      const c = await open({ browser: policy });
      expect(await run(c, "navigator.userActivation.hasBeenActive")).toBe(false);
      await view(c);
      await untilPresent(c, HEADER);
      const gate = hold(c);
      c.mock["/api/call/join"] = async () => {
        await gate.wait;
        return ok("J-S1");
      };
      await openAsk(c);
      await accept(c);
      // the request is still to be answered: the sound began in the tap itself
      expect(await run(c, "window.contexts.length")).toBe(1);
      await expect.poll(() => run(c, "window.contexts[0].state"), { timeout: 3000 }).toBe("running");
      expect(await run(c, "navigator.userActivation.hasBeenActive")).toBe(true);
      expect(c.errors).toEqual([]);
      expect(c.aborted).toEqual([]);

      // the negative control: another fresh page, the sound started by the page's own code, no gesture, stays quiet
      const n = await open({ browser: policy });
      expect(await run(n, "navigator.userActivation.hasBeenActive")).toBe(false);
      await run(n, "window.startSoundNow(2)");
      expect(await run(n, "window.contexts.length")).toBe(1);
      await sleep(1000);
      expect(await run(n, "window.contexts[0].state")).toBe("suspended");
      expect(await run(n, "navigator.userActivation.hasBeenActive")).toBe(false);
      expect(n.errors).toEqual([]);
      expect(n.aborted).toEqual([]);

      // a speaker saved on the device that is not the default one: the join from a tap starts the sound on it and the context
      // runs, and goes on running once it has moved to that speaker
      const s = await open({ browser: policy });
      const speaker = await run<string>(
        s,
        `(async () => { await navigator.mediaDevices.getUserMedia({ audio: true }); const out = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === "audiooutput" && d.deviceId !== "default"); return out[0]?.deviceId ?? ""; })()`,
      );
      expect(speaker, "the harness Chrome presents a speaker that is not the default one").not.toBe("");
      expect(await run(s, "navigator.userActivation.hasBeenActive")).toBe(false);
      await run(s, `window.speaker = ${JSON.stringify(speaker)}`);
      await view(s);
      await untilPresent(s, HEADER);
      await openAsk(s);
      await accept(s);
      expect(await run(s, "window.contexts.length")).toBe(1);
      await expect.poll(() => run(s, "window.contexts[0].sinkId"), POLL).toBe(speaker);
      await expect.poll(() => run(s, "window.contexts[0].state"), { timeout: 3000 }).toBe("running");
      await sleep(1000);
      expect(await run(s, "window.contexts[0].state")).toBe("running");
      // and back to the default speaker during the call (App.tsx, the switch of the device): the context goes on running
      await run(s, 'window.contexts[0].setSinkId("")');
      await sleep(1000);
      expect(await run(s, "window.contexts[0].state")).toBe("running");
      expect(s.errors).toEqual([]);
      expect(s.aborted).toEqual([]);
    } finally {
      await policy.close();
    }
  }, 120_000);

  it("the_observation_poll_runs_only_for_an_open_visible_meeting_chat_every_thirty_seconds", async () => {
    // the cadence: at 0, 1.5 s, 3 s and 6 s while the reply has no obs, then every 30 s
    const c = await open({ clock: true });
    c.mock["/api/meeting"] = () => {
      const n = polls(c).length - 1;
      return n < 3 ? ok("M-S1") : n === 3 ? note(c, "M-S2") : note(c, "M-S3");
    };
    await view(c);
    await expect.poll(() => polls(c).length, POLL).toBe(1);
    await sleep(150);
    expect(await present(c, HEADER)).toBe(false);
    for (const [wait, count] of [
      [1500, 2],
      [1500, 3],
      [3000, 4],
      [30_000, 5],
      [30_000, 6],
    ]) {
      await tick(c, wait - 1);
      expect(polls(c), `before ${wait}`).toHaveLength(count - 1);
      await tick(c, 1);
      await expect.poll(() => polls(c).length, POLL).toBe(count);
      await sleep(150);
    }
    const at = await run<{ url: string; at: number }[]>(c, "window.fetched");
    const times = at.filter((f) => f.url.startsWith("/api/meeting")).map((f) => f.at - at[0].at);
    expect(times).toEqual([0, 1500, 3000, 6000, 36_000, 66_000]);
    await untilPresent(c, HEADER);

    // a chat of another kind, a page that is hidden, and a switch away stop it
    await view(c, { chat: { name: "Anna Rossi", kind: "one" } });
    await untilPresent(c, HEADER, false);
    const n = polls(c).length;
    await tick(c, 90_000);
    expect(polls(c)).toHaveLength(n);
    await view(c, { chat: MEETING, visible: false });
    await tick(c, 90_000);
    expect(polls(c)).toHaveLength(n);
    await view(c, { visible: true });
    await expect.poll(() => polls(c).length, POLL).toBe(n + 1);
    await sleep(150);
    await tick(c, 30_000);
    await expect.poll(() => polls(c).length, POLL).toBe(n + 2);
    await sleep(150);
    const a2 = polls(c, 2).length;
    await view(c, { acc: 4 });
    await expect.poll(() => polls(c, 4).length, POLL).toBe(1);
    await sleep(150);
    await tick(c, 30_000);
    await expect.poll(() => polls(c, 4).length, POLL).toBe(2);
    expect(polls(c, 2)).toHaveLength(a2);
    await view(c, { chat: null });
    const last = polls(c).length;
    await tick(c, 90_000);
    expect(polls(c)).toHaveLength(last);
    expect(c.errors).toEqual([]);
    expect(c.aborted).toEqual([]);

    // freshness runs on the phone's clock from the arrival of a reply: a note whose next poll hangs goes stale after 120 s
    const stale = await open({ clock: true });
    stale.mock["/api/meeting"] = async () => {
      if (polls(stale).length < 2) return note(stale, "M-S2");
      await hold(stale).wait;
      return note(stale, "M-S2");
    };
    await view(stale);
    await untilPresent(stale, HEADER);
    await tick(stale, 30_000);
    await expect.poll(() => polls(stale).length, POLL).toBe(2);
    await tick(stale, 89_000);
    expect(await present(stale, HEADER)).toBe(true);
    await tick(stale, 11_000);
    await untilPresent(stale, HEADER, false);

    // a reply stamped ten minutes ahead of the phone: the same, whatever its ts says
    const ahead = await open({ clock: true });
    ahead.mock["/api/meeting"] = async () => {
      if (polls(ahead).length < 2) return note(ahead, "M-S2", 600);
      await hold(ahead).wait;
      return note(ahead, "M-S2", 600);
    };
    await view(ahead);
    await untilPresent(ahead, HEADER);
    await tick(ahead, 30_000);
    await expect.poll(() => polls(ahead).length, POLL).toBe(2);
    await tick(ahead, 89_000);
    expect(await present(ahead, HEADER)).toBe(true);
    await tick(ahead, 11_000);
    await untilPresent(ahead, HEADER, false);

    // a reply stamped ten minutes behind it is still offered
    const behind = await open({ clock: true });
    behind.mock["/api/meeting"] = () => note(behind, "M-S2", -600);
    await view(behind);
    await untilPresent(behind, HEADER);
    await tick(behind, 30_000);
    await expect.poll(() => polls(behind).length, POLL).toBe(2);
    await sleep(150);
    expect(await present(behind, HEADER)).toBe(true);

    // the page clock set back by 5 s while the note waits for its expiry: the timer still ends it at the expiry, whatever the
    // clock reads when it fires
    const skew = await open({ clock: true });
    skew.mock["/api/meeting"] = async () => {
      if (polls(skew).length < 2) return note(skew, "M-S2");
      await hold(skew).wait;
      return note(skew, "M-S2");
    };
    await view(skew);
    await untilPresent(skew, HEADER);
    await tick(skew, 30_000);
    await expect.poll(() => polls(skew).length, POLL).toBe(2);
    await skew.page.clock.setSystemTime(skew.now - 5000);
    skew.now -= 5000;
    await tick(skew, 89_000);
    expect(await present(skew, HEADER)).toBe(true);
    await tick(skew, 11_000);
    await untilPresent(skew, HEADER, false);

    // a tap between two polls joins with the obs of the reply the phone holds: the web app accepts it after an
    // unchanged refresh and refuses it after a changed one; the next tap carries the new obs
    for (const changed of [false, true]) {
      const t = await open({ clock: true });
      t.mock["/api/meeting"] = async () => {
        const n = polls(t).length - 1;
        if (n === 1) await hold(t).wait;
        return note(t, "M-S3", 0, t.serverObs);
      };
      await view(t);
      await untilPresent(t, HEADER);
      await tick(t, 30_000);
      await expect.poll(() => polls(t).length, POLL).toBe(2);
      if (changed) t.serverObs = OBS_CHANGED;
      await openAsk(t);
      await accept(t);
      await expect.poll(() => posts(t, "/api/call/join").length, POLL).toBe(1);
      expect(JSON.parse(posts(t, "/api/call/join")[0].body)).toEqual({ name: "Weekly sync", obs: OBS });
      if (!changed) {
        await expect.poll(() => posts(t, "/api/call/join")[0].status, POLL).toBe(200);
        await tick(t, 200);
        expect(await shows(t, "Meeting not joined")).toBe(false);
      } else {
        await expect.poll(() => posts(t, "/api/call/join")[0].status, POLL).toBe(409);
        // the toast of the page is added by a timer of the page clock
        await tick(t, 100);
        await until(t, row("J-R7b").body.detail as string);
        await until(t, "Meeting not joined");
        await expect.poll(() => polls(t).length, POLL).toBe(3);
        await untilPresent(t, HEADER);
        await openAsk(t);
        await accept(t);
        await expect.poll(() => posts(t, "/api/call/join").length, POLL).toBe(2);
        expect(JSON.parse(posts(t, "/api/call/join")[1].body)).toEqual({ name: "Weekly sync", obs: OBS_CHANGED });
        await expect.poll(() => posts(t, "/api/call/join")[1].status, POLL).toBe(200);
      }
      expect(t.errors).toEqual([]);
      expect(t.aborted).toEqual([]);
    }
    for (const x of [stale, ahead, behind, skew]) {
      expect(x.errors).toEqual([]);
      expect(x.aborted).toEqual([]);
    }
  }, 240_000);

  it("both_controls_are_usable_on_a_phone_and_nothing_left_the_page", async () => {
    const c = await open({ touch: true, size: { width: 390, height: 844 } });
    const [width, height] = [390, 844];
    const box = (selector: string) =>
      run<{ x: number; y: number; width: number; height: number }>(c, `(() => { const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height }; })()`);
    const inside = async (selector: string) => {
      const b = await box(selector);
      expect(b.x, selector).toBeGreaterThanOrEqual(0);
      expect(b.x + b.width, selector).toBeLessThanOrEqual(width);
      expect(b.y, selector).toBeGreaterThanOrEqual(0);
      expect(b.y + b.height, selector).toBeLessThanOrEqual(height);
      expect(await run(c, "document.documentElement.scrollWidth <= window.innerWidth"), selector).toBe(true);
    };
    await view(c);
    await untilPresent(c, HEADER);
    await untilPresent(c, SIDEBAR);
    await sleep(300);

    // both buttons are on screen, at least 40 px each way, and a tap on each reaches its dialog
    for (const selector of [SIDEBAR, HEADER]) {
      const b = await box(selector);
      expect(b.width, selector).toBeGreaterThanOrEqual(40);
      expect(b.height, selector).toBeGreaterThanOrEqual(40);
      await inside(selector);
    }
    await click(c, SIDEBAR);
    await until(c, "Audio only, on Contoso Srl.");
    await settle();
    await inside('[role="dialog"]');
    await paste(c, LINK);
    await inside(FIELD);
    await c.page.keyboard.press("Escape");
    await until(c, "Audio only, on", false);
    await click(c, HEADER);
    await until(c, "Join Weekly sync?");
    await settle();
    await inside('[role="alertdialog"]');
    await click(c, ASK, "Cancel");
    await until(c, "Join Weekly sync?", false);
    await untilPresent(c, HEADER);

    // the banners of the join and of the meeting stay inside the screen
    await click(c, HEADER);
    await settle();
    await accept(c);
    await until(c, "Joining Weekly sync");
    await inside("[role=status]");
    await setCalls(c, [IN]);
    await until(c, "In meeting Weekly sync");
    await click(c, "[role=alert] button", "People");
    await until(c, "Carla Example");
    await inside("[role=alert]");
    expect(c.errors).toEqual([]);
    expect(c.aborted).toEqual([]);
    expect(strays).toEqual([]);
  }, 120_000);
});
