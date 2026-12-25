// The sign-in of the mail (src/local/mail-sign-in.ts) in a real headless Chrome with that of Teams (sign-in.ts),
// Microsoft played by routes of the browser and by the fetch given: nothing reaches it.
import fs from "node:fs";
import path from "node:path";
import type { BrowserContext } from "playwright-core";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LightToken } from "@/agent/light/token";
import { launchBrowser } from "@/local/browser";
import { MailSignIn, mailTokenFile } from "@/local/mail-sign-in";
import { lightTokenFile, SignIn, SignInRefused } from "@/local/sign-in";
import { tempDir } from "../helpers";

const TID = "11111111-2222-3333-4444-555555555555";
const MAIL = "9199bf20-a13f-4107-85dc-02114787ef48";
const jwt = (claims: object) => `h.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.s`;
const nowS = () => Math.floor(Date.now() / 1000);
const never = () => new AbortController().signal;
const mailToken = (n: number, o: object = {}) => jwt({ n, upn: "Me@Contoso.example", aud: "https://outlook.office.com", scp: "Calendars.ReadWrite Mail.ReadWrite Mail.Send", exp: nowS() + 3600, ...o });

afterEach(() => vi.restoreAllMocks());

function world(o: { answer?: (client: string) => string; claims?: () => object; redeem?: (b: URLSearchParams) => Response | null } = {}) {
  const dir = tempDir("teamsrelay-mail-sign-in-");
  const asked: URL[] = [];
  const redeemed: URLSearchParams[] = [];
  let launches = 0;
  const contexts: BrowserContext[] = [];
  const launch = async () => {
    launches++;
    const context = await launchBrowser({ profileDir: path.join(dir, "profile"), channel: "chrome", headless: true });
    contexts.push(context);
    await context.route("https://login.microsoftonline.com/**", (r) => {
      const url = new URL(r.request().url());
      asked.push(url);
      const back = `${url.searchParams.get("redirect_uri")}?${o.answer?.(url.searchParams.get("client_id")!) ?? "code=abc"}&state=${url.searchParams.get("state")}`;
      return r.fulfill({ status: 200, contentType: "text/html", body: `<script>location.href = ${JSON.stringify(back)}</script>` });
    });
    return context;
  };
  const get = (async (_url: string, init: RequestInit) => {
    const b = init.body as URLSearchParams;
    redeemed.push(b);
    const own = o.redeem?.(b);
    if (own) return own;
    const mail = b.get("client_id") === MAIL;
    return new Response(
      JSON.stringify({ refresh_token: `rt-${redeemed.length}`, id_token: jwt({ tid: TID, preferred_username: "me@contoso.example" }), ...(mail && { access_token: mailToken(redeemed.length, o.claims?.()) }) }),
    );
  }) as unknown as typeof fetch;
  const mail = new MailSignIn({ file: mailTokenFile(dir), fetch: get });
  const signIn = new SignIn({ file: lightTokenFile(dir), account: () => "me@contoso.example", refusedByTeams: () => false, launch, mail, fetch: get });
  return { dir, mail, signIn, asked, redeemed, launch, contexts, launches: () => launches };
}

describe("the sign-in of the mail", () => {
  it("comes with that of Teams, from one run of the browser", async () => {
    const w = world();
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    expect(w.asked.map((u) => u.searchParams.get("client_id"))).toEqual(["5e3ce6c0-2b1f-4285-8d4b-75ee78787346", MAIL]);
    expect(Object.fromEntries(w.asked[1].searchParams)).toMatchObject({
      prompt: "none", redirect_uri: "https://outlook.cloud.microsoft/mail/", login_hint: "me@contoso.example", code_challenge_method: "S256",
      scope: "https://outlook.office.com/.default openid profile offline_access",
    });
    expect(w.asked[0].searchParams.get("state")).not.toBe(w.asked[1].searchParams.get("state"));
    expect([w.mail.address(), w.mail.state()]).toEqual(["me@contoso.example", "ok"]);
    expect(w.mail.until() - nowS()).toBeGreaterThan(86_000);
    // the token that came with the sign-in is used first
    const n = w.redeemed.length;
    expect(await w.mail.accessToken()).toBe(mailTokenAsKept(await w.mail.accessToken()));
    expect(w.redeemed).toHaveLength(n);
    // only the refresh token is on disk
    const file = fs.readFileSync(mailTokenFile(w.dir), "utf8");
    expect(Object.keys(JSON.parse(file) as object).sort()).toEqual(["address", "expiresOn", "refreshToken", "tenantId"]);
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
  }, 60_000);

  it("of an account with no mail leaves Teams as it is, with no browser every few minutes", async () => {
    const warned = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const w = world({ answer: (client) => (client === MAIL ? "error=interaction_required&error_description=AADSTS50105%3A+private+text" : "code=abc") });
    await w.signIn.look(never());
    expect(w.signIn.refused).toBe("");
    expect(LightToken.load(lightTokenFile(w.dir))?.refreshToken).toBe("rt-1");
    expect([w.mail.refused, w.mail.state(), w.mail.address()]).toEqual(["interaction_required AADSTS50105", "signin", ""]);
    vi.spyOn(Date, "now").mockReturnValue(Date.now() + 3600_000);
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    expect(warned.mock.calls.join("\n")).not.toMatch(/private|contoso/);
  }, 60_000);

  it("takes only a token for the mail of a mailbox", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    for (const claims of [{ aud: "https://graph.microsoft.com" }, { scp: "Calendars.Read" }, { upn: undefined }]) {
      const w = world({ claims: () => claims });
      await w.signIn.look(never());
      expect([w.mail.refused, fs.existsSync(mailTokenFile(w.dir))], JSON.stringify(claims)).toEqual(["no mail in the sign-in", false]);
    }
  }, 90_000);

  it("gives access tokens for a day, one request at a time, and keeps the refresh token Microsoft rolls", async () => {
    let life = 3600;
    const w = world({ claims: () => ({ exp: nowS() + life }) });
    fs.writeFileSync(mailTokenFile(w.dir), JSON.stringify({ refreshToken: "old", tenantId: TID, address: "me@contoso.example", expiresOn: nowS() + 13 * 3600 }));
    const mail = new MailSignIn({ file: mailTokenFile(w.dir), fetch: (w.mail as unknown as { o: { fetch: typeof fetch } }).o.fetch });
    const [a, b] = await Promise.all([mail.accessToken(), mail.accessToken()]);
    expect(a).toBe(b);
    expect(w.redeemed.map((x) => [x.get("grant_type"), x.get("refresh_token")])).toEqual([["refresh_token", "old"]]);
    // forced after a 401, then about to end: the rolled refresh token
    life = 200;
    expect(await mail.accessToken(true)).not.toBe(a);
    await mail.accessToken();
    expect(w.redeemed.map((x) => x.get("refresh_token"))).toEqual(["old", "rt-1", "rt-2"]);
    expect(new MailSignIn({ file: mailTokenFile(w.dir) }).until()).toBe(mail.until());
    expect(w.launches()).toBe(0);
  });

  it("signs in again when Microsoft ends the refresh token before its time", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const w = world({ redeem: (b) => (b.get("grant_type") === "refresh_token" ? new Response('{"error":"invalid_grant"}', { status: 400 }) : null) });
    LightToken.save(lightTokenFile(w.dir), { refreshToken: "teams", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 20 * 3600 });
    fs.writeFileSync(mailTokenFile(w.dir), JSON.stringify({ refreshToken: "old", tenantId: TID, address: "me@contoso.example", expiresOn: nowS() + 20 * 3600 }));
    const o = (w.signIn as unknown as { o: { mail: MailSignIn } }).o;
    const get = (w.mail as unknown as { o: { fetch: typeof fetch } }).o.fetch;
    o.mail = new MailSignIn({ file: mailTokenFile(w.dir), fetch: get });
    await w.signIn.look(never());
    expect(w.launches()).toBe(0);
    await expect(o.mail.accessToken()).rejects.toBeInstanceOf(SignInRefused);
    expect([o.mail.state(), o.mail.address()]).toEqual(["failed", "me@contoso.example"]);
    // the mail alone: the sign-in of Teams stays
    await w.signIn.look(never());
    expect([w.launches(), o.mail.state(), LightToken.load(lightTokenFile(w.dir))?.refreshToken]).toEqual([1, "ok", "teams"]);
    expect(w.asked).toHaveLength(1);
    // refused again at once: not a browser after the other
    await expect(o.mail.accessToken(true)).rejects.toBeInstanceOf(SignInRefused);
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
  }, 60_000);

  it("with the browser engine uses a tab of its own and leaves the one of Teams open", async () => {
    const w = world();
    const context = await w.launch();
    await context.route("https://teams.cloud.microsoft/**", (r) => r.fulfill({ contentType: "text/html", body: "<title>Teams</title>" }));
    const teams = context.pages()[0];
    await teams.goto("https://teams.cloud.microsoft/");
    const stop = new AbortController();
    let ready = false;
    const run = w.mail.run(stop.signal, () => ready, async () => context, () => "me@contoso.example");
    await new Promise((r) => setTimeout(r, 300));
    expect(w.asked).toHaveLength(0);
    ready = true;
    await vi.waitFor(() => expect(w.mail.state()).toBe("ok"), { timeout: 20_000 });
    await vi.waitFor(() => expect(context.pages()).toEqual([teams]), { timeout: 5000 });
    expect(teams.url()).toBe("https://teams.cloud.microsoft/");
    stop.abort();
    await run;
    await context.close();
  }, 60_000);
});

// the claims of a kept token are those Microsoft gave
function mailTokenAsKept(t: string) {
  expect(JSON.parse(Buffer.from(t.split(".")[1], "base64url").toString("utf8"))).toMatchObject({ upn: "Me@Contoso.example" });
  return t;
}
