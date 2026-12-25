// Answer on a notification brings the sound of the call to the app, in the local Google Chrome, headless: from the socket
// of the server for an account whose agent or relay sends it there (callAudio), from the remote desktop for the others.
// The whole app runs, on a server played by the test; the sockets it opens are recorded, not opened.
import path from "node:path";
import { build } from "esbuild";
import { chromium, type Browser } from "playwright-core";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import type { Account } from "@/lib/client";

const APP = path.join(__dirname, "..");
const ORIGIN = "https://app.test";
const RELAY = "wss://app.test/api/call/audio/socket?a=2";
const DESKTOP = "wss://app.test/desktop/api/websockets";

const account = (more: Partial<Account>): Account => ({
  slot: 2, name: "Test User", email: "test.user@contoso.example", tenant: "Contoso Srl", av: "", presence: "", teams: "ok", overall: "green", stopped: false, unread: 0,
  unreadActivity: [], missedCalls: [], activityIds: [], added: 1790000000, desktop: "", checkEvery: 0, checked: 0, checkResult: "", nextCheck: 0, checking: false,
  relay: false, host: "", relaySeen: 0, callAudio: false, light: false, refreshing: false, callJoin: false, ...more,
});
const LIGHT = account({ light: true, callAudio: true });
const ON_ANOTHER_PC = account({ relay: true, host: "office-pc", relaySeen: 1790000000, callAudio: true });
const IN_ITS_BROWSER = account({});
const OLD_RELAY = account({ relay: true, host: "office-pc", relaySeen: 1790000000 });

let html = "";
let browser: Browser;

beforeAll(async () => {
  const out = await build({
    entryPoints: [path.join(__dirname, "notification-sound-page.tsx")], bundle: true, write: false, format: "iife", platform: "browser", jsx: "automatic",
    define: { "process.env.NODE_ENV": '"production"' }, tsconfig: path.join(APP, "tsconfig.json"), logLevel: "silent",
    alias: { "next/link": path.join(__dirname, "next-link-stub.tsx") },
  });
  // sockets are recorded and stay as they start
  const record = `window.opened = []; window.WebSocket = class extends EventTarget { constructor(u) { super(); this.readyState = 0; opened.push(String(u)); } send() {} close() {} };`;
  html = `<!doctype html><html lang="en"><body><div id="root"></div><script>${record}</script><script>${out.outputFiles[0].text.replaceAll("</script", "<\\/script")}</script></body></html>`;
  browser = await chromium.launch({ channel: "chrome", headless: true, args: ["--autoplay-policy=no-user-gesture-required"] });
}, 120_000);

afterAll(async () => {
  await browser?.close();
});

// The app opened at `path` on this account; the sockets it opened
async function open(at: string, a: Account) {
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  await ctx.route("**/*", (route) => {
    const url = new URL(route.request().url());
    if (!/^https?:/.test(url.protocol)) return route.continue();
    if (url.pathname === "/") return route.fulfill({ contentType: "text/html", body: html });
    if (url.pathname === "/api/events") return route.fulfill({ contentType: "text/event-stream", body: `retry: 60000\n\nevent: accounts\ndata: ${JSON.stringify({ accounts: [a], max: null })}\n\n` });
    return route.fulfill({ status: 404, contentType: "application/json", body: "{}" });
  });
  await page.goto(ORIGIN + at);
  await expect.poll(() => page.evaluate(() => document.body.innerText.includes("Test User")), { timeout: 10_000 }).toBe(true);
  return { page, opened: () => page.evaluate(() => (window as unknown as { opened: string[] }).opened), close: () => ctx.close() };
}

const cases: [string, Account, string[]][] = [
  ["a light account", LIGHT, [RELAY]],
  ["an account on another computer whose relay sends the sound", ON_ANOTHER_PC, [RELAY]],
  ["an account with a browser of its own", IN_ITS_BROWSER, [DESKTOP]],
  ["an account on another computer whose sound stays there", OLD_RELAY, []],
];

describe("Answer on a notification", () => {
  it.each(cases)("with no window of the app open: %s", async (_, a, sockets) => {
    const app = await open("/?a=2&call=1", a);
    if (sockets.length) await expect.poll(app.opened, { timeout: 5_000 }).toEqual(sockets);
    else await new Promise((r) => setTimeout(r, 500));
    expect(await app.opened()).toEqual(sockets);
    await app.close();
  });

  it.each(cases)("with the app open, told by the service worker: %s", async (_, a, sockets) => {
    const app = await open("/", a);
    expect(await app.opened()).toEqual([]);
    await app.page.evaluate(() => navigator.serviceWorker.dispatchEvent(new MessageEvent("message", { data: { acc: 2, call: true } })));
    if (sockets.length) await expect.poll(app.opened, { timeout: 5_000 }).toEqual(sockets);
    else await new Promise((r) => setTimeout(r, 500));
    expect(await app.opened()).toEqual(sockets);
    await app.close();
  });
});
