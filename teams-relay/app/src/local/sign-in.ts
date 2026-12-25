import { createHash, randomBytes } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import type { BrowserContext, Page } from "playwright-core";
import { nowSeconds } from "@/agent/context";
import { saveCredential, SessionAuth, sessionFile, TEAMS_WEB_CLIENT, type MicrosoftSession } from "@/agent/light/session-auth";
import { LightToken, type StoredToken } from "@/agent/light/token";
import { errorText, log } from "@/agent/log";
import { regionOf } from "@/agent/teams/chatsvc";
import { launchBrowser } from "./browser";
import type { Config } from "./config";
import type { MailSignIn } from "./mail-sign-in";

// Sign-in for the Node and Rust API engines: the browser of the relay, headless on the profile relay:login signed in,
// asks Microsoft for a code of Teams web, and the code gives the refresh token the engine runs on. A page of the browser
// and not a request with its cookies: on a computer of an organization the browser adds the Windows sign-in to it, and
// the cookies alone are refused there (AADSTS50058). The refresh token holds 24 h and its rolls do not extend it.
// The mail of the account (mail-sign-in.ts) signs in the same way, in the same run of the browser.

export const LOGIN = "https://login.microsoftonline.com";
export type WebApp = { client: string; redirect: string; scope: string };
const TEAMS_WEB: WebApp = {
  client: TEAMS_WEB_CLIENT,
  redirect: "https://teams.cloud.microsoft/v2/authv2",
  scope: "https://ic3.teams.office.com/.default openid profile offline_access",
};
export const LIFE_S = 24 * 3600;
// a new sign-in this long before the end of the one in use: half a day of tries for a computer that sleeps
export const RENEW_BEFORE_S = 12 * 3600;
const LOOK_MS = 5_000;
const PAGE_WAIT_MS = 30_000;
// after a refusal, and at most between two failures of the network
const REFUSED_WAIT_MS = 30 * 60_000;
const RETRY_MAX_MS = 15 * 60_000;
// a sign-in Teams refuses although new: the next one not at once
const AGAIN_MS = 10 * 60_000;

export const lightTokenFile = (stateDir: string) => path.join(stateDir, "light-token.json");

// Microsoft wants a person: relay:login
export class SignInRefused extends Error {}

// Defender for Cloud Apps stands between the browser and Teams under these names (Microsoft, network requirements of
// Defender for Cloud Apps)
const PROXY_HOST = /(^|\.)(m?cas\.ms|admin-mcas\.ms|(admin-)?mcas-gov\.(ms|us))$/i;

// Whether the session of this browser goes through it: an address it asked for from now on, or a cookie in its profile
export function watchControl(context: BrowserContext): () => Promise<boolean> {
  let met = false;
  context.on("request", (r) => (met ||= PROXY_HOST.test(URL.parse(r.url())?.hostname ?? "")));
  return async () => met || (await context.cookies().catch(() => [])).some((c) => PROXY_HOST.test(c.domain));
}

// The mark a sign-in through it leaves next to the token file, also where it gave no token. Only a relay:login that does
// not meet it takes it away.
const controlFile = (stateDir: string) => path.join(stateDir, "session-control");
export function markControl(stateDir: string, met: boolean) {
  if (met) fs.writeFileSync(controlFile(stateDir), "");
  else fs.rmSync(controlFile(stateDir), { force: true });
}

// What is known of it for the sign-in in use: undefined with a token file of an earlier version, "hidden" from Microsoft
// Edge, which can control the session with no proxy to meet
export function sessionControl(stateDir: string): StoredToken["mcas"] {
  return fs.existsSync(controlFile(stateDir)) || LightToken.load(lightTokenFile(stateDir))?.mcas;
}

type Asked = { tenantId: string; loginHint: string };
type Renewed = { token: StoredToken; session: MicrosoftSession };
type Tokens = { access_token?: string; refresh_token?: string; refresh_token_expires_in?: number; id_token?: string; error_description?: string };

async function targetOf(context: BrowserContext, page: Page): Promise<string> {
  const cdp = await context.newCDPSession(page);
  return (await cdp.send("Target.getTargetInfo").finally(() => cdp.detach().catch(() => undefined))).targetInfo.targetId;
}

// A tab of its own that does not come in front of the one Teams is in
async function backgroundPage(context: BrowserContext): Promise<Page> {
  const browser = context.browser();
  if (!browser) return context.newPage();
  const session = await browser.newBrowserCDPSession();
  try {
    // Teams may open a tab in the same moment: the one waited for is told by its id
    const id = Promise.withResolvers<string>();
    const opened = context.waitForEvent("page", { timeout: 10_000, predicate: async (p) => (await targetOf(context, p)) === (await id.promise) });
    opened.catch(() => undefined);
    id.resolve((await session.send("Target.createTarget", { url: "about:blank", background: true })).targetId);
    return await opened;
  } finally {
    await session.detach().catch(() => undefined);
  }
}

// Where Microsoft sends the page back to, with the code or the error. `alone`: the browser runs for the sign-in only.
async function answerOf(context: BrowserContext, url: string, redirect: string, alone: boolean): Promise<{ back: URL; userAgent: string }> {
  const page = alone ? await context.newPage() : await backgroundPage(context);
  try {
    let back: URL | null = null;
    const seen = (u: string) => {
      if (!back && u.startsWith(redirect) && /[?&#](code|error)=/.test(u)) back = new URL(u.replace("#", "?"));
    };
    const cdp = await context.newCDPSession(page);
    await cdp.send("Network.enable");
    // the app never loads here: its service worker would answer the page it is sent back to
    await cdp.send("Network.setBypassServiceWorker", { bypass: true });
    cdp.on("Network.requestWillBeSent", (e) => seen(e.request.url + (e.request.urlFragment ?? "")));
    page.on("framenavigated", (f) => seen(f.url()));
    await page.route(`${redirect}*`, (r) => r.abort());
    // a tab the browser restored may be Teams
    if (alone) for (const other of context.pages()) if (other !== page) await other.close().catch(() => undefined);
    const userAgent = (await page.evaluate(() => navigator.userAgent)).replace("HeadlessChrome", "Chrome");
    let failed = "";
    await page.goto(url, { waitUntil: "commit", timeout: PAGE_WAIT_MS }).catch((e: unknown) => (failed = errorText(e)));
    for (const end = Date.now() + PAGE_WAIT_MS; !back && Date.now() < end && !failed.includes("net::ERR_") && !page.isClosed(); ) await wait(200);
    if (!back) throw new Error(`the sign-in page did not answer${/net::ERR_\w+/.exec(failed)?.[0].replace(/^/, ": ") ?? ""}`);
    return { back, userAgent };
  } finally {
    await page.close().catch(() => undefined);
  }
}

type Claims = { tid?: string; preferred_username?: string; upn?: string; unique_name?: string; aud?: string; scp?: string; exp?: number };

export const claimsOf = (jwt: string): Claims => {
  try {
    return JSON.parse(Buffer.from(jwt.split(".")[1] ?? "", "base64url").toString("utf8")) as Claims;
  } catch {
    return {};
  }
};

// A new sign-in of `app` from the session of the browser; SignInRefused when Microsoft wants a person, any other error
// passes
export async function askMicrosoft(context: BrowserContext, app: WebApp, asked: Asked, get: typeof fetch = fetch, alone = true) {
  const verifier = randomBytes(32).toString("base64url");
  const state = randomBytes(24).toString("base64url");
  const url = new URL(`${LOGIN}/${encodeURIComponent(asked.tenantId || "organizations")}/oauth2/v2.0/authorize`);
  url.search = new URLSearchParams({
    client_id: app.client, redirect_uri: app.redirect, response_type: "code", response_mode: "query", scope: app.scope, prompt: "none", state,
    ...(asked.loginHint && { login_hint: asked.loginHint }),
    code_challenge: createHash("sha256").update(verifier).digest("base64url"), code_challenge_method: "S256",
  }).toString();
  const { back, userAgent } = await answerOf(context, url.href, app.redirect, alone);
  const answer = back.searchParams;
  if (answer.get("state") !== state) throw new Error("the sign-in answered another request");
  const error = answer.get("error");
  if (error === "server_error" || error === "temporarily_unavailable") throw new Error("Microsoft sign-in temporarily unavailable");
  const code = answer.get("code");
  if (!code) throw new SignInRefused(`${error} ${/AADSTS\d+/.exec(answer.get("error_description") ?? "")?.[0] ?? ""}`.trim());
  const r = await get(url.href.split("?")[0].replace(/authorize$/, "token"), {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded", Origin: new URL(app.redirect).origin, "User-Agent": userAgent },
    body: new URLSearchParams({ client_id: app.client, redirect_uri: app.redirect, grant_type: "authorization_code", code, code_verifier: verifier, scope: app.scope }),
    signal: AbortSignal.timeout(20_000),
  });
  const j = (await r.json().catch(() => ({}))) as Tokens;
  if (r.status === 429 || r.status >= 500) throw new Error(`Microsoft token HTTP ${r.status}`);
  if (!r.ok || !j.refresh_token) throw new SignInRefused(`token ${/AADSTS\d+/.exec(j.error_description ?? "")?.[0] ?? `HTTP ${r.status}`}`);
  const who = claimsOf(j.id_token ?? "");
  return { tokens: j, who, tenantId: who.tid || asked.tenantId || "organizations", userAgent };
}

// That of Teams, for the engine
export async function signInFrom(context: BrowserContext, asked: Asked & { region: string }, get?: typeof fetch): Promise<Renewed> {
  const { tokens, who, userAgent } = await askMicrosoft(context, TEAMS_WEB, asked, get);
  const cookies = await context.cookies();
  const region = regionOf(cookies);
  return {
    token: {
      refreshToken: tokens.refresh_token!,
      clientId: TEAMS_WEB_CLIENT,
      tenantId: who.tid || asked.tenantId,
      // regionOf says emea for a browser without the cookie of Teams too
      region: region === "emea" && asked.region ? asked.region : region,
      expiresOn: nowSeconds() + (Number(tokens.refresh_token_expires_in) || LIFE_S),
    },
    session: { cookies: cookies.filter((c) => /^\.?login\.microsoftonline\.com$/i.test(c.domain)), userAgent, loginHint: who.preferred_username || asked.loginHint },
  };
}

type SignInOptions = {
  file: string;
  // the account of relay.db, "" before the first sign-in
  account: () => string;
  // Teams refused the sign-in in use, whatever its age
  refusedByTeams: () => boolean;
  // a headless browser on the profile of the relay
  launch: () => Promise<BrowserContext>;
  // that browser may keep Defender for Cloud Apps to itself: Microsoft Edge controls the session with no proxy
  hidesControl?: boolean;
  // the mail of the account, signed in with each run of the browser; none when the mail is off
  mail?: MailSignIn;
  fetch?: typeof fetch;
};

// Keeps the token file of the engine good: a new sign-in when there is none, when the one there ends within half a day,
// and when Teams refused it. The engine reads the file again within a minute.
export class SignIn {
  // why Microsoft refused the last try, "" when it did not: somebody has to run relay:login
  refused = "";
  private failures = 0;
  private nextAt = 0;
  private unsettled = false;

  constructor(private readonly o: SignInOptions) {}

  // The network failed more than once in a row
  get failing(): boolean {
    return this.failures > 1;
  }

  // Unix seconds the sign-in in use ends, 0 without one
  until(): number {
    return LightToken.load(this.o.file)?.expiresOn ?? 0;
  }

  // The next look signs in again, whatever the last tries said (relay:login just ran), also when nothing is known of the
  // control of the session
  again() {
    const known = LightToken.load(this.o.file)?.mcas;
    this.unsettled = known === undefined || known === true;
    this.refused = "";
    this.failures = 0;
    this.nextAt = 0;
    this.o.mail?.again();
  }

  private async due(): Promise<boolean> {
    if (Date.now() < this.nextAt) return false;
    // once met, only a relay:login settles it
    if ((this.unsettled && !fs.existsSync(controlFile(path.dirname(this.o.file)))) || this.o.refusedByTeams()) return true;
    if (this.until() - nowSeconds() >= RENEW_BEFORE_S) return false;
    // the engine may be writing the file: a second look
    await wait(500);
    return this.until() - nowSeconds() < RENEW_BEFORE_S;
  }

  // One look: a new sign-in when that of Teams or of the mail is due
  async look(signal: AbortSignal): Promise<void> {
    const teams = await this.due();
    if ((!teams && !this.o.mail?.due) || signal.aborted) return;
    if (!teams) {
      await this.browse(signal, (context) => this.renewMail(context, signal)).catch((e: unknown) => {
        if (!signal.aborted) this.o.mail?.failed(e);
      });
      return;
    }
    try {
      await this.renew(signal);
      this.refused = "";
      this.failures = 0;
      this.unsettled = false;
      this.nextAt = Date.now() + AGAIN_MS;
      log.info("sign-in", "renewed", { until: new Date(this.until() * 1000).toISOString() });
    } catch (e) {
      if (signal.aborted) return;
      if (e instanceof SignInRefused) {
        this.refused = e.message;
        this.nextAt = Date.now() + REFUSED_WAIT_MS;
      } else {
        this.nextAt = Date.now() + Math.min(RETRY_MAX_MS, 30_000 * 2 ** this.failures++);
      }
      log.warn("sign-in", `${this.refused ? "refused, somebody has to sign in" : "failed, tried again later"}: ${errorText(e)}`);
    }
  }

  async run(signal: AbortSignal) {
    while (!signal.aborted) {
      await this.look(signal);
      await wait(LOOK_MS, undefined, { signal }).catch(() => undefined);
    }
  }

  private async renewMail(context: BrowserContext, signal: AbortSignal) {
    if (!signal.aborted) await this.o.mail?.renew(context, this.o.account(), { alone: true, signal });
  }

  private async renew(signal: AbortSignal) {
    const stored = LightToken.load(this.o.file);
    await this.browse(signal, async (context, controlled) => {
      try {
        const { token, session } = await signInFrom(
          context,
          { tenantId: stored?.tenantId ?? "", loginHint: this.o.account(), region: stored?.region ?? "" },
          this.o.fetch,
        );
        SessionAuth.save(sessionFile(this.o.file), session);
        const mcas = (await controlled()) || (this.o.hidesControl ? "hidden" : false);
        saveCredential(this.o.file, { ...token, mcas } satisfies StoredToken);
      } finally {
        await this.renewMail(context, signal);
      }
    });
  }

  // One run of the browser. Defender for Cloud Apps met on the way leaves its mark, also when the run gave no sign-in.
  private async browse(signal: AbortSignal, work: (context: BrowserContext, controlled: () => Promise<boolean>) => Promise<void>) {
    const context = await this.o.launch();
    const controlled = watchControl(context);
    const close = () => void context.close().catch(() => undefined);
    signal.addEventListener("abort", close, { once: true });
    try {
      await work(context, controlled);
    } finally {
      if (await controlled()) markControl(path.dirname(this.o.file), true);
      signal.removeEventListener("abort", close);
      await context.close().catch(() => undefined);
    }
  }
}

export const headlessBrowser = (config: Config) => () => launchBrowser({ profileDir: config.profileDir, channel: config.channel, headless: true, extraArgs: config.browserArgs });
