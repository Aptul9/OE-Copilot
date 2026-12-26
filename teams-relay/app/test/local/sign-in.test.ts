// The sign-in of the Node and Rust engines (src/local/sign-in.ts) in a real headless Chrome, Microsoft played by routes of the
// browser and by the fetch given: nothing reaches it.
import fs from "node:fs";
import path from "node:path";
import type { BrowserContext } from "playwright-core";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SessionAuth, sessionFile } from "@/agent/light/session-auth";
import { LightToken } from "@/agent/light/token";
import { launchBrowser } from "@/local/browser";
import { lightTokenFile, markControl, sessionControl, SignIn, watchControl } from "@/local/sign-in";
import { tempDir } from "../helpers";

const TID = "11111111-2222-3333-4444-555555555555";
const jwt = (claims: object) => `h.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.s`;
const nowS = () => Math.floor(Date.now() / 1000);

afterEach(() => vi.restoreAllMocks());

// `answer`: the query Microsoft sends the page back with, state added; null: it never sends it back. `proxied`: through
// Defender for Cloud Apps, which keeps the page under its own name
function world(answer: () => string | null, o: { account?: string; refusedByTeams?: () => boolean; proxied?: () => boolean; hidesControl?: boolean } = {}) {
  const dir = tempDir("teamsrelay-sign-in-");
  const file = lightTokenFile(dir);
  const asked: URL[] = [];
  const redeemed: URLSearchParams[] = [];
  let launches = 0;
  const launch = async (): Promise<BrowserContext> => {
    launches++;
    const context = await launchBrowser({ profileDir: path.join(dir, "profile"), channel: "chrome", headless: true });
    await context.addCookies([{ name: "ESTSAUTHPERSISTENT", value: "v", domain: ".login.microsoftonline.com", path: "/", expires: nowS() + 9000, secure: true }]);
    await context.route(/^https:\/\/[^/]+\.mcas\.ms\//, (r) => r.fulfill({ contentType: "text/html", body: "Teams" }));
    await context.route("https://login.microsoftonline.com/**", (r) => {
      const url = new URL(r.request().url());
      asked.push(url);
      const query = answer();
      if (query === null) return r.abort("connectionfailed");
      return r.fulfill({ status: 200, contentType: "text/html", body: `<script>location.href = ${JSON.stringify(`https://teams.cloud.microsoft${o.proxied?.() ? ".mcas.ms" : ""}/v2/authv2?${query}&state=${url.searchParams.get("state")}`)}</script>` });
    });
    return context;
  };
  const get = (async (_url: string, init: RequestInit) => {
    redeemed.push(init.body as URLSearchParams);
    return new Response(JSON.stringify({ refresh_token: `rt-${redeemed.length}`, id_token: jwt({ tid: TID, preferred_username: "me@contoso.example" }) }));
  }) as unknown as typeof fetch;
  const signIn = new SignIn({ file, account: () => o.account ?? "", refusedByTeams: o.refusedByTeams ?? (() => false), launch, fetch: get, hidesControl: o.hidesControl });
  return { signIn, file, dir, asked, redeemed, launches: () => launches };
}

const never = () => new AbortController().signal;

describe("the sign-in of the Node and Rust engines", () => {
  it("comes from the browser at the first start, and lands where the engine reads it", async () => {
    const w = world(() => "code=abc", { account: "me@contoso.example" });
    await w.signIn.look(never());
    const token = LightToken.load(w.file);
    expect(token).toEqual({ refreshToken: "rt-1", clientId: "5e3ce6c0-2b1f-4285-8d4b-75ee78787346", tenantId: TID, region: "emea", expiresOn: expect.any(Number), mcas: false });
    expect(token!.expiresOn - nowS()).toBeGreaterThan(86_000);
    expect(w.asked[0].pathname).toBe("/organizations/oauth2/v2.0/authorize");
    expect(Object.fromEntries(w.asked[0].searchParams)).toMatchObject({ prompt: "none", login_hint: "me@contoso.example", code_challenge_method: "S256" });
    expect(Object.fromEntries(w.redeemed[0])).toMatchObject({ grant_type: "authorization_code", code: "abc" });
    const session = SessionAuth.load(sessionFile(w.file));
    expect(session).toMatchObject({ loginHint: "me@contoso.example", cookies: [{ name: "ESTSAUTHPERSISTENT" }] });
    expect(session!.userAgent).not.toMatch(/Headless/);
    expect(fs.readdirSync(path.dirname(w.file)).filter((f) => f.endsWith(".new"))).toEqual([]);
    // a day ahead: nothing to do
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
  }, 60_000);

  it("is renewed half a day ahead, on the tenant and in the region known, and when Teams refuses it", async () => {
    let refused = false;
    const w = world(() => "code=abc", { refusedByTeams: () => refused });
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "amer", expiresOn: nowS() + 13 * 3600 });
    await w.signIn.look(never());
    expect(w.launches()).toBe(0);
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "amer", expiresOn: nowS() + 11 * 3600 });
    await w.signIn.look(never());
    expect(LightToken.load(w.file)).toMatchObject({ refreshToken: "rt-1", region: "amer" });
    expect(w.asked[0].pathname).toBe(`/${TID}/oauth2/v2.0/authorize`);
    // not at once after a renewal, whatever Teams says
    refused = true;
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    w.signIn.again();
    await w.signIn.look(never());
    expect(LightToken.load(w.file)).toMatchObject({ refreshToken: "rt-2" });
  }, 90_000);

  it("says when Microsoft wants a person, keeps the token in use, and goes on after relay:login", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    let answer = "error=login_required&error_description=AADSTS50058%3A+private+text";
    const w = world(() => answer);
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 3600 });
    await w.signIn.look(never());
    expect(w.signIn.refused).toBe("login_required AADSTS50058");
    expect(LightToken.load(w.file)?.refreshToken).toBe("old");
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    answer = "code=abc";
    w.signIn.again();
    await w.signIn.look(never());
    expect([w.signIn.refused, LightToken.load(w.file)?.refreshToken]).toEqual(["", "rt-1"]);
  }, 90_000);

  it("tries again after a failure of the network, which is no refusal", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const w = world(() => null);
    await w.signIn.look(never());
    expect([w.signIn.refused, w.signIn.failing]).toEqual(["", false]);
    vi.spyOn(Date, "now").mockReturnValue(Date.now() + 31_000);
    await w.signIn.look(never());
    expect([w.signIn.refused, w.signIn.failing, w.launches()]).toEqual(["", true, 2]);
  }, 90_000);
});

describe("Defender for Cloud Apps", () => {
  it("met by a sign-in gives no token on this engine and leaves its mark, which only a relay:login takes away", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    let proxied = true;
    const w = world(() => "code=abc", { proxied: () => proxied });
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 3600, mcas: false });
    expect(sessionControl(w.dir)).toBe(false);
    await w.signIn.look(never());
    // the page stays under teams.cloud.microsoft.mcas.ms: the code is never read
    expect([w.redeemed.length, LightToken.load(w.file)?.refreshToken, sessionControl(w.dir)]).toEqual([0, "old", true]);
    // not asked over and over: relay:login settles it, not another run of the browser
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 20 * 3600 });
    w.signIn.again();
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    LightToken.save(w.file, { refreshToken: "old", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 3600 });
    proxied = false;
    w.signIn.again();
    await w.signIn.look(never());
    expect([LightToken.load(w.file)?.refreshToken, sessionControl(w.dir)]).toEqual(["rt-1", true]);
    markControl(w.dir, false);
    expect(sessionControl(w.dir)).toBe(false);
  }, 120_000);

  it("is not known from a token file of an earlier version until a relay:login or a renewal looks, and hidden from Edge", async () => {
    const old = { refreshToken: "old", clientId: "c", tenantId: TID, region: "emea", expiresOn: nowS() + 20 * 3600 };
    const w = world(() => "code=abc");
    LightToken.save(w.file, old);
    await w.signIn.look(never());
    expect([w.launches(), sessionControl(w.dir)]).toEqual([0, undefined]);
    w.signIn.again();
    await w.signIn.look(never());
    expect([w.launches(), sessionControl(w.dir)]).toEqual([1, false]);
    // known: a relay:login needs no sign-in of its own
    w.signIn.again();
    await w.signIn.look(never());
    expect(w.launches()).toBe(1);
    const edge = world(() => "code=abc", { hidesControl: true });
    await edge.signIn.look(never());
    expect([LightToken.load(edge.file)?.refreshToken, sessionControl(edge.dir)]).toEqual(["rt-1", "hidden"]);
    // it looked: a relay:login needs no sign-in of its own
    edge.signIn.again();
    await edge.signIn.look(never());
    expect(edge.launches()).toBe(1);
    // and what it did meet is met
    const met = world(() => "code=abc", { hidesControl: true, proxied: () => true });
    LightToken.save(met.file, { ...old, expiresOn: nowS() + 3600, mcas: "hidden" });
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    await met.signIn.look(never());
    expect(sessionControl(met.dir)).toBe(true);
  }, 120_000);

  it("is told by its names, in an address or a cookie, and by no other", async () => {
    const met = async (url: string, domain = "teams.microsoft.com") => {
      let request!: (r: { url(): string }) => void;
      const controlled = watchControl({ on: (_: string, f: typeof request) => (request = f), cookies: async () => [{ domain }] } as unknown as BrowserContext);
      request({ url: () => url });
      return controlled();
    };
    for (const host of ["teams.cloud.microsoft.mcas.ms", "contoso.access.mcas.ms", "x.cas.ms", "x.admin-mcas.ms", "teams.microsoft.com.mcas-gov.us", "x.mcas-gov.ms"]) {
      expect([host, await met(`https://${host}/aad_login`), await met("https://login.microsoftonline.com/", `.${host}`)]).toEqual([host, true, true]);
    }
    for (const url of ["https://teams.cloud.microsoft/v2/?x=mcas.ms", "https://notmcas.ms/", "https://mcas.ms.example.test/", "about:blank"]) expect([url, await met(url)]).toEqual([url, false]);
  });
});
