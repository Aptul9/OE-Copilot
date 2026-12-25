import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import type { BrowserContext } from "playwright-core";
import { nowSeconds } from "@/agent/context";
import { saveCredential } from "@/agent/light/session-auth";
import { errorText, log } from "@/agent/log";
import type { MailState } from "./mail-link";
import { askMicrosoft, claimsOf, LIFE_S, LOGIN, RENEW_BEFORE_S, SignInRefused, type WebApp } from "./sign-in";

// The sign-in of the mail of the account, for the server this relay joined (mail-link.ts): Outlook web's own, asked by a
// page of the browser of the relay like that of Teams (sign-in.ts), in the same run of it. The refresh token stays in
// STATE_DIR/mail-token.json, the access tokens in memory: neither leaves this computer.

export const OUTLOOK_WEB: WebApp = {
  client: "9199bf20-a13f-4107-85dc-02114787ef48",
  redirect: "https://outlook.cloud.microsoft/mail/",
  scope: "https://outlook.office.com/.default openid profile offline_access",
};
const AUDIENCE = /^https:\/\/outlook\.office(365)?\.com\/?$/;
const MARGIN_S = 5 * 60;
// Microsoft gives no mail to this account, or wants a person: Teams goes on, so no browser every half hour for it. The
// next sign-in of Teams, and relay:login, ask again at once.
const REFUSED_WAIT_MS = 6 * 3600_000;
const RETRY_FIRST_MS = 60_000;
const RETRY_MAX_MS = 15 * 60_000;
// a sign-in Microsoft refuses although new: the next one not at once
const AGAIN_MS = 10 * 60_000;
const LOOK_MS = 5_000;

export const mailTokenFile = (stateDir: string) => path.join(stateDir, "mail-token.json");

type Stored = { refreshToken: string; tenantId: string; address: string; expiresOn: number };
type Tokens = { access_token?: string; refresh_token?: string; refresh_token_expires_in?: number; error?: string };

export class MailSignIn {
  // why Microsoft refused the last sign-in, "" when it did not
  refused = "";
  private failures = 0;
  private nextAt = 0;
  private signedAt = 0;
  private access: { token: string; expiresOn: number } | null = null;
  private renewing: Promise<string> | null = null;
  private stored: Stored | null;

  constructor(private readonly o: { file: string; fetch?: typeof fetch }) {
    this.stored = this.load();
  }

  private load(): Stored | null {
    try {
      const s = JSON.parse(fs.readFileSync(this.o.file, "utf8")) as Partial<Stored>;
      if (![s.refreshToken, s.tenantId, s.address].every((v) => typeof v === "string" && v)) return null;
      return { refreshToken: s.refreshToken!, tenantId: s.tenantId!, address: s.address!, expiresOn: Number(s.expiresOn) || 0 };
    } catch {
      return null;
    }
  }

  private save(s: Stored) {
    this.stored = s;
    saveCredential(this.o.file, s);
  }

  // The mailbox, as its token names it; "" before the first sign-in
  address = () => this.stored?.address ?? "";

  until = () => this.stored?.expiresOn ?? 0;

  state = (): MailState => (this.until() > nowSeconds() ? "ok" : this.refused ? "signin" : "failed");

  again() {
    this.refused = "";
    this.failures = 0;
    this.nextAt = 0;
  }

  get due(): boolean {
    return Date.now() >= this.nextAt && this.until() - nowSeconds() < RENEW_BEFORE_S;
  }

  // A new sign-in from the session of the browser. Its failure is the mail's alone: it never throws.
  async renew(context: BrowserContext, loginHint: string, o: { alone: boolean; signal?: AbortSignal }) {
    try {
      const asked = { tenantId: this.stored?.tenantId ?? "", loginHint: this.address() || loginHint };
      const { tokens, tenantId } = await askMicrosoft(context, OUTLOOK_WEB, asked, this.o.fetch, o.alone);
      const { address } = this.keep(tokens.access_token);
      if (this.stored && this.stored.address !== address) log.info("mail", "signed in to another mailbox than before");
      this.save({ refreshToken: tokens.refresh_token!, tenantId, address, expiresOn: nowSeconds() + (Number(tokens.refresh_token_expires_in) || LIFE_S) });
      this.again();
      this.signedAt = Date.now();
      log.info("mail", "signed in", { until: new Date(this.until() * 1000).toISOString() });
    } catch (e) {
      if (!o.signal?.aborted) this.failed(e);
    }
  }

  failed(e: unknown) {
    const refused = e instanceof SignInRefused;
    if (refused) this.refused = e.message;
    this.nextAt = Date.now() + (refused ? REFUSED_WAIT_MS : Math.min(RETRY_MAX_MS, RETRY_FIRST_MS * 2 ** this.failures++));
    log.warn("mail", `sign-in ${refused ? "refused" : "failed, tried again later"}: ${errorText(e)}`);
  }

  // The access token, if it is for the mail of a mailbox
  private keep(token = ""): { address: string } {
    const c = claimsOf(token);
    const address = String(c.upn ?? c.preferred_username ?? c.unique_name ?? "").toLowerCase();
    if (!address.includes("@") || !AUDIENCE.test(String(c.aud ?? "")) || !String(c.scp ?? "").split(" ").includes("Mail.ReadWrite")) throw new SignInRefused("no mail in the sign-in");
    this.access = { token, expiresOn: Number(c.exp) || 0 };
    return { address };
  }

  // For one request to Outlook; `force` after it refused the one in use. SignInRefused: a new sign-in is needed.
  accessToken = async (force = false): Promise<string> => {
    if (!force && this.access && this.access.expiresOn - MARGIN_S > nowSeconds()) return this.access.token;
    this.renewing ??= this.redeem().finally(() => (this.renewing = null));
    return this.renewing;
  };

  private async redeem(): Promise<string> {
    const s = this.stored;
    if (!s || s.expiresOn <= nowSeconds()) throw new SignInRefused("the sign-in ended");
    const r = await (this.o.fetch ?? fetch)(`${LOGIN}/${encodeURIComponent(s.tenantId)}/oauth2/v2.0/token`, {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded", Origin: new URL(OUTLOOK_WEB.redirect).origin },
      body: new URLSearchParams({ client_id: OUTLOOK_WEB.client, grant_type: "refresh_token", refresh_token: s.refreshToken, scope: OUTLOOK_WEB.scope }),
      signal: AbortSignal.timeout(20_000),
    });
    const j = (await r.json().catch(() => ({}))) as Tokens;
    if (!r.ok || !j.access_token) {
      if (j.error !== "invalid_grant" && j.error !== "interaction_required") throw new Error(`Microsoft token HTTP ${r.status}`);
      // ended before its time (a password changed, a session revoked): the browser signs in again at the next look
      log.warn("mail", "Microsoft refused the refresh token: signing in again");
      this.access = null;
      if (this.stored === s) this.save({ ...s, expiresOn: 0 });
      this.nextAt = this.signedAt + AGAIN_MS;
      throw new SignInRefused("refresh token refused");
    }
    const { address } = this.keep(j.access_token);
    if (address !== s.address) throw new SignInRefused("the token is of another mailbox");
    // a sign-in of the browser that ended meanwhile is the newer one
    if (j.refresh_token && this.stored === s) this.save({ ...s, refreshToken: j.refresh_token });
    return j.access_token;
  }

  // With the browser engine: the browser that shows Teams signs in to the mail too, in a tab of its own
  async run(signal: AbortSignal, ready: () => boolean, context: () => Promise<BrowserContext>, loginHint: () => string) {
    while (!signal.aborted) {
      if (this.due && ready()) {
        const c = await context().catch(() => null);
        if (c && !signal.aborted) await this.renew(c, loginHint(), { alone: false, signal });
      }
      await wait(LOOK_MS, undefined, { signal }).catch(() => undefined);
    }
  }
}
