// TeamsRelay local: one Teams account in a local browser, relayed to the phone. Built into dist/relay.cjs (esbuild).
// RELAY_ENGINE=node or rust: Teams API polling with a temporary browser for sign-in and renewal.
//   node dist/relay.cjs          runs the relay: browser, agent, push, API (environment: src/local/config.ts, relay.env)
//   node dist/relay.cjs login    opens the browser on its profile for the sign-in, closes it once Teams shows the chats
//   node dist/relay.cjs --check-calls  whether this computer can carry calls: one line of JSON (check-calls.ts)
//   node dist/relay.cjs --check  loads the runtime dependencies, the page scripts and the app files, then exits
import fs from "node:fs";
import path from "node:path";
import Database from "better-sqlite3";
import { chromium, type BrowserContext } from "playwright-core";
import { ConfigError } from "@/shared/env";
import { loadConfig as loadAgentConfig } from "@/agent/config";
import { createLight } from "@/agent/light/slot";
import { moving } from "@/agent/light/files";
import { runLight } from "@/agent/light/loop";
import { isTeamsUrl, pickTeamsPage } from "@/agent/logic/hosts";
import { NewMessageDetector } from "@/agent/logic/new-messages";
import { errorText, log } from "@/agent/log";
import { runAgent } from "@/agent/loop";
import { Media } from "@/agent/media";
import { Notifier } from "@/agent/push/notifier";
import { loadVapidKeys } from "@/agent/push/vapid";
import { SlotStore } from "@/agent/store/slot-store";
import { sleep } from "@/agent/teams/page";
import * as activityScripts from "@/agent/teams/scripts/activity";
import * as callScripts from "@/agent/teams/scripts/calls";
import * as chatListScripts from "@/agent/teams/scripts/chat-list";
import * as composeScripts from "@/agent/teams/scripts/compose";
import * as conversationScripts from "@/agent/teams/scripts/conversation";
import * as mediaScripts from "@/agent/teams/scripts/media";
import * as memberScripts from "@/agent/teams/scripts/members";
import * as mentionScripts from "@/agent/teams/scripts/mentions";
import * as actionScripts from "@/agent/teams/scripts/message-actions";
import * as pageScripts from "@/agent/teams/scripts/page-state";
import * as signInScripts from "@/agent/teams/scripts/sign-in";
import { probePage, readIdentity } from "@/agent/teams/scripts/page-state";
import { SEL, TEXTS } from "@/agent/teams/selectors";
import { AgentHealth, Identity, parseState, STATE } from "@/shared/slot-db/state";
import { BrowserKeeper, launchBrowser, openTeams } from "./browser";
import { BrowserHost, loadPlaywrightMcp } from "./browser-host";
import { BrowserLink } from "./browser-link";
import { CallBridge } from "./call-bridge";
import { callingFilesThere, getCallingFiles } from "./calling-files";
import * as bridgeScripts from "./call-bridge-page";
import { checkCalls } from "./check-calls";
import { callingWorker, loadConfig, readToken, type Config } from "./config";
import { RelayDevices } from "./devices";
import { Engine, engineEnv, engineSlot } from "./engine";
import { MailLink } from "./mail-link";
import { MailSignIn, mailTokenFile } from "./mail-sign-in";
import { acquireLock, acquireLoginLock, LOGIN_TIMEOUT_MS, LockError, loginAsked } from "./lock";
import { dropLeftovers, FilesOfRelay } from "./relay-files";
import { appFiles, startServer } from "./server";
import { ServerLink, ServerNotifier } from "./server-link";
import { headlessBrowser, lightTokenFile, markControl, SignIn, watchControl } from "./sign-in";
import { inCallNow, mailOf, StatusFile, stateOf } from "./status";
import { onStop } from "./stop";

// the bundle is dist/relay.cjs in app/: the page of the app is in src/local/web, the files it shares with the web app
// (service worker, manifest, icons) in public/. Found from the bundle, not from the working folder, which holds relay.env
// and state/ and may be another one; RELAY_APP_DIR names another app/
const APP_DIR = path.resolve(process.env.RELAY_APP_DIR || path.join(__dirname, ".."));
const WEB_DIR = path.join(APP_DIR, "src", "local", "web");
const PUBLIC_DIR = path.join(APP_DIR, "public");

// The build runs this: a runtime package missing, a native binary of another platform, a page script the bundler
// changed (they reach the page as source text) or a file of the app missing fail the build
function check() {
  const db = new Database(":memory:");
  const sqlite = (db.prepare("SELECT sqlite_version() AS v").get() as { v: string }).v;
  db.close();
  let scripts = 0;
  for (const scriptModule of [activityScripts, chatListScripts, composeScripts, conversationScripts, mediaScripts, memberScripts, mentionScripts, actionScripts, pageScripts, callScripts, signInScripts, bridgeScripts]) {
    for (const [name, fn] of Object.entries(scriptModule)) {
      if (typeof fn !== "function") continue;
      const source = fn.toString();
      if (/\b__(name|async|awaiter|spreadValues|spreadProps|objRest|publicField|require|toESM)\b/.test(source)) {
        throw new Error(`page script ${name} calls a bundler helper, which does not exist in the page`);
      }
      new Function(`return (${source})`);
      scripts++;
    }
  }
  const files = appFiles(WEB_DIR, PUBLIC_DIR);
  const missing = files.filter((f) => !fs.existsSync(f));
  if (missing.length) throw new Error(`app files missing: ${missing.join(", ")}`);
  const calling = callingWorker(__dirname, "");
  if (calling.missing) throw new Error(`worker of the calls: ${calling.missing} missing`);
  // the browser for MCP clients: @playwright/mcp and the Playwright it brings, loaded only when RELAY_BROWSER=1
  const mcp = loadPlaywrightMcp();
  log.info("relay", "check ok", {
    sqlite,
    playwright: typeof chromium.launchPersistentContext === "function",
    browserMcp: typeof mcp.createConnection === "function" && typeof mcp.launch === "function",
    scripts,
    web: files.length,
  });
}

// The profile for the relay. While the sign-in holds it the relay waits (pm2 would otherwise restart it until it gave
// up, and the relay would stay down after the sign-in); another relay on it stops this one.
async function relayLock(file: string, signal?: AbortSignal): Promise<() => void> {
  let waiting = false;
  for (;;) {
    try {
      return acquireLock(file, "relay");
    } catch (e) {
      if (!(e instanceof LockError) || e.heldBy !== "login") throw e;
      if (!waiting) log.info("relay", "waiting for the sign-in to finish");
      waiting = true;
      await sleep(5000);
      if (signal?.aborted) return () => {};
    }
  }
}

// Give interactive login exclusive access to the profile, then restart the engine on that same profile.
async function withLogin(config: Config, lock: { release: () => void }, signal: AbortSignal, runEngine: (signal: AbortSignal) => Promise<void>, signIn?: SignIn) {
  while (!signal.aborted) {
    const turn = new AbortController();
    const both = AbortSignal.any([signal, turn.signal]);
    const ended = runEngine(both);
    while (!signal.aborted && !loginAsked(config.lockFile)) await sleep(500);
    turn.abort();
    await ended;
    if (signal.aborted) return;
    log.info("relay", "sign-in asked: engine stopped, profile free");
    lock.release();
    while (!signal.aborted && loginAsked(config.lockFile)) await sleep(200);
    if (signal.aborted) return;
    lock.release = await relayLock(config.lockFile, signal);
    signIn?.again();
  }
}

async function run(config: Config) {
  // stop handling from the first moment: pm2 may stop the relay while it waits for the sign-in or starts, and must not
  // have to kill it. What to close grows as the relay opens it.
  let close = async () => undefined;
  onStop(() => close());
  const startedAt = Date.now();
  const lock = { release: await relayLock(config.lockFile) };
  process.on("exit", () => lock.release());
  const { kind } = config.engine;
  const token = readToken(config.tokenFile);
  const store = SlotStore.open(config.dbPath);
  const devices = RelayDevices.open(config.dbPath);
  const vapid = loadVapidKeys(config.vapid.privateKeyFile, config.vapid.appKeyFile);
  if (!vapid) log.warn("push", `no VAPID private key: push notifications off${process.env.RELAY_TRAY ? "" : ", run npm run relay:setup"}`, { file: config.vapid.privateKeyFile });
  // joined to a server, the sound of a call answered or placed from its app goes to that app (call-bridge.ts)
  const bridge = config.server && kind === "browser" ? new CallBridge(config.server) : null;
  // the Node and the Rust engine say so themselves, once the worker of the calls is ready
  if (config.server) store.setState(STATE.callAudio, bridge ? "1" : "0");
  // files go with the Node engine only, once it says so (relay-files.ts)
  if (config.server) store.setState(STATE.sendFiles, kind === "node" && !config.files.on ? "off" : "");
  dropLeftovers(config);
  // only a worker of the Node engine that joins meetings says that it does (src/agent/light/native-calls.ts)
  store.setState(STATE.callJoin, "0");
  // joined to a server, the account shows in its web app, which sends the notifications to the devices of its owner
  const link = config.server
    ? new ServerLink({
        ...config.server,
        host: config.hostLabel,
        dbPath: config.dbPath,
        store,
        mediaDir: config.mediaDir,
        filesDir: config.filesDir,
        uploadsDir: config.uploadsDir,
        onCallAudio: () => bridge?.arm(),
      })
    : null;
  const notifier = link ? new ServerNotifier(link, store) : new Notifier({ store, devices, vapid, subject: config.vapid.subject, ntfy: config.ntfy });
  // the hook of the bridge goes in before Teams loads, and before the microphone hook of the agent
  const launch = async () => {
    const context = await launchBrowser({ profileDir: config.profileDir, channel: config.channel, headless: config.headless, extraArgs: config.browserArgs });
    await bridge?.attach(context).catch((e: unknown) => log.warn("bridge", `call sound hook: ${errorText(e)}`));
    return context;
  };
  const signInHint = kind !== "browser" || config.headless ? config.alerts.signIn : undefined;
  const server = await startServer({ ...config.api, store, devices, token, signInHint, vapidKey: vapid?.publicKey ?? "", webDir: WEB_DIR, publicDir: PUBLIC_DIR, mediaDir: config.mediaDir });
  log.info("relay", "start", { engine: kind, browser: config.channel, api: server.url, push: !!vapid, ntfy: !!config.ntfy, devices: devices.count(), server: config.server?.url, mcpBrowser: !!config.browser });
  const stopped = new AbortController();
  // files/: the attachments a server joined asks for (the app of the relay sends no download command)
  const media = new Media(config.mediaDir, config.filesDir);
  const health = () => parseState<AgentHealth | null>(AgentHealth, store.getState(STATE.health), null);
  const account = () => parseState(Identity, store.getState(STATE.me)).email;
  const engine = kind === "rust" ? new Engine({ command: config.engine.bin, env: engineEnv(process.env), slot: engineSlot(config, process.env), notifier }) : null;
  // the mailbox of the account for the server joined, whatever Teams does
  const mail = config.mail ? new MailSignIn({ file: mailTokenFile(config.stateDir) }) : undefined;
  const mailLink = mail && config.server ? new MailLink({ ...config.server, mail }) : null;
  const signIn = kind !== "browser"
    ? new SignIn({ file: lightTokenFile(config.stateDir), account, mail, refusedByTeams: () => health()?.teams === "login", launch: headlessBrowser(config), hidesControl: config.channel === "msedge" })
    : null;
  const detector = new NewMessageDetector();
  const runBrowser = async (signal: AbortSignal) => {
    const keeper = new BrowserKeeper(launch, config.teamsUrl);
    let closing: Promise<void> | undefined;
    signal.addEventListener("abort", () => { closing = keeper.close(); }, { once: true });
    await Promise.all([
      runAgent({ config, store, notifier, media, detector }, keeper, signal),
      mail?.run(signal, () => health()?.teams === "ok", () => keeper.context(), account),
    ]);
    await closing;
  };
  // one for the life of the relay: a file on its way goes on through a relay:login
  const files = link && kind === "node" && config.files.on ? new FilesOfRelay({ stateDir: config.stateDir, edgeSeen: config.files.edgeSeen, link, signal: stopped.signal, say: (v) => store.setState(STATE.sendFiles, v) }) : null;
  void files?.run();
  if (config.calling) {
    const off = process.env.RELAY_CALLS === "0" ? "RELAY_CALLS=0" : !config.server ? "no server joined" : `not there: ${config.calling.missing}`;
    log.info("calling", config.engine.calls ? "calls on" : `calls off, ${off}`);
  }
  const callingFiles = config.engine.calls && config.calling ? config.calling.bundles : "";
  if (callingFiles) void getCallingFiles(callingFiles, stopped.signal);
  const runNode = async (signal: AbortSignal) => {
    const agent = loadAgentConfig(engineSlot(config, process.env));
    agent.alerts = config.alerts;
    agent.answerCalls = false;
    if (!moving(files)) store.interruptedCommands();
    const l = createLight(agent, store, notifier);
    if (link) l.meetingLink = (input) => link.meetingLink(input);
    files?.use(l);
    if (callingFiles) l.callsWanted = () => callingFilesThere(callingFiles);
    await runLight(l, signal);
    // its call left and its registration removed, before a next one makes its own
    await l.calls?.gone;
  };
  const loop = signIn
    ? withLogin(config, lock, stopped.signal, async (signal) => {
        if (!signIn.until()) await signIn.look(signal);
        if (signal.aborted) return;
        await Promise.all([engine ? engine.run(signal) : runNode(signal), signIn.run(signal)]);
      }, signIn)
    : config.headless ? withLogin(config, lock, stopped.signal, runBrowser) : runBrowser(stopped.signal);
  mailLink?.start();
  const status = new StatusFile(config.statusFile, { engine: kind });
  const iso = (ms: number) => (ms > 0 ? new Date(ms).toISOString() : null);
  const look = () => {
    const tokenUntil = signIn?.until() ?? 0;
    const state = stateOf({
      now: Date.now(),
      startedAt,
      engine: kind,
      health: health(),
      server: link && { problem: link.problem },
      signInRefused: signIn?.refused ?? "",
      signInHint,
      signInFailing: signIn?.failing ?? false,
      tokenUntil,
      engineDown: engine?.down ? engine.problem : "",
    });
    status.write({ ...state, account: account(), busy: inCallNow(store), lastSync: iso(link?.lastSync ?? 0), tokenUntil: iso(tokenUntil * 1000), mail: mailOf(mail && mailLink ? { refused: mail.refused, signedIn: mail.state() === "ok", serving: mailLink.serving } : null) });
  };
  look();
  const looking = setInterval(look, 500);
  const unlinked = new AbortController();
  const linked = link?.run(unlinked.signal);
  // RELAY_BROWSER=1: a browser of its own for the MCP clients of the server, driven over a socket the relay opens
  const browserLink =
    config.browser && config.server
      ? new BrowserLink({ ...config.server, host: new BrowserHost({ ...config.browser, channel: config.channel }) })
      : null;
  browserLink?.start();
  close = async () => {
    const calling = inCallNow(store);
    stopped.abort();
    // the app hears that the call is over with the relay
    if (calling) await link?.syncCalls(2_000).catch(() => undefined);
    unlinked.abort();
    clearInterval(looking);
    status.remove();
    bridge?.stop();
    await browserLink?.stop();
    await mailLink?.stop();
    await loop;
    await files?.settled();
    await linked;
    await server.close();
    devices.close();
    store.close();
  };
  await loop;
}

// The one-time sign-in: the browser of the relay on its profile, for a person to sign in to Teams (MFA included).
// Done once Teams shows the chat list and the account; the browser then closes and keeps the session on disk.
async function login(config: Config): Promise<number> {
  const release = await acquireLoginLock(config.lockFile, config.engine.kind !== "browser" || config.headless);
  process.on("exit", release);
  let context: BrowserContext | null = await launchBrowser({ profileDir: config.profileDir, channel: config.channel, extraArgs: config.browserArgs });
  context.on("close", () => (context = null));
  const controlled = watchControl(context);
  if (!pickTeamsPage(context.pages())) await openTeams(context, config.teamsUrl);
  console.log("Sign in to Teams in the browser window that just opened, MFA included.");
  console.log('Answer "Yes" to "Stay signed in?": the session then survives restarts of the relay.');
  console.log("The window closes by itself once Teams shows your chats.");
  const deadline = Date.now() + LOGIN_TIMEOUT_MS;
  while (context && Date.now() < deadline) {
    const page = pickTeamsPage(context.pages());
    if (page && isTeamsUrl(page.url())) {
      const probe = await page.evaluate(probePage, { s: SEL, t: TEXTS, withPresence: false }).catch(() => null);
      const me = probe?.domReady && !probe.reduced ? await page.evaluate(readIdentity, SEL).catch(() => null) : null;
      if (me && (me.email || me.name)) {
        console.log(`Signed in: ${me.name}${me.email ? ` <${me.email}>` : ""}${me.tenant ? `, ${me.tenant}` : ""}`);
        // Teams writes its tokens right after it loads: let it finish before the browser closes
        await sleep(5000);
        markControl(config.stateDir, await controlled());
        await context?.close();
        return 0;
      }
    }
    await sleep(2000);
  }
  if (await controlled()) markControl(config.stateDir, true);
  if (!context) {
    console.error("The window was closed before Teams showed the chats: sign-in not confirmed.");
    return 1;
  }
  await (context as BrowserContext).close();
  console.error(`Nobody signed in within 15 minutes: ${process.env.RELAY_TRAY ? "choose Sign in from the TeamsRelay icon" : "run npm run relay:login"} again.`);
  return 1;
}

async function main() {
  if (process.argv.includes("--check")) return check();
  // the sound library crashes a process that ends by itself
  if (process.argv.includes("--check-calls")) {
    const found = await checkCalls(callingWorker(__dirname, ""));
    return process.stdout.write(`${JSON.stringify(found)}\n`, () => process.exit(found.ok ? 0 : 1));
  }
  // relay.env next to package.json (pm2 and npm run start the relay from there); the process environment wins. Not
  // .env: Next.js would load that one into the web app.
  if (fs.existsSync("relay.env")) process.loadEnvFile("relay.env");
  const config = loadConfig(process.env, process.cwd(), __dirname);
  if (process.argv[2] === "login") process.exit(await login(config));
  await run(config);
}

main().catch((e: unknown) => {
  const known = e instanceof ConfigError || e instanceof LockError;
  log.warn("relay", known ? e.message : errorText(e));
  process.exit(1);
});
