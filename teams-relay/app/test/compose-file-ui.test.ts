// The compose box of the web app in the local Google Chrome, headless, with its routes answered here and no network:
// any file attached, pasted or dropped waits above the box as a chip and goes to /api/sendfile/file and /api/sendfile, an
// image keeps going to /api/sendimage, and a file never goes to another chat or account, nor twice. Mocked: no Teams, OneDrive or agent.
import path from "node:path";
import { build } from "esbuild";
import { chromium, type Browser, type Page, type Route } from "playwright-core";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import type { Message, OpenStatus } from "@/lib/client";

let browser: Browser;
let page: Page;
let js = "";
let errors: string[];
type Posted = { path: string; query: string; body: string };
// what the routes were asked, what /api/sendfile answers and what /api/cmd/<id> says of the command
let posted: Posted[];
let sendAnswer: { status: number; body: unknown };
let verdict: unknown;

const BASE = "http://chat.test/";
const STAGED = "0123456789abcdef.bin";
const done = { status: "done", result: null };
const pending = { status: "pending", result: null };
const open: OpenStatus = { id: 41, status: "done" };
const PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "base64");

beforeAll(async () => {
  const out = await build({
    entryPoints: [path.join(__dirname, "conversation-page.tsx")],
    bundle: true,
    write: false,
    format: "iife",
    platform: "browser",
    jsx: "automatic",
    define: { "process.env.NODE_ENV": '"production"' },
    tsconfig: path.join(__dirname, "../tsconfig.json"),
    logLevel: "silent",
  });
  js = out.outputFiles[0].text;
  browser = await chromium.launch({ channel: "chrome", headless: true });
});

afterAll(async () => {
  await browser?.close();
});

async function start(viewport = { width: 1280, height: 800 }) {
  await page?.close();
  page = await browser.newPage({ viewport });
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("console", (m) => {
    if (m.type() === "error" || m.type() === "warning") errors.push(m.text());
  });
  await page.route(`${BASE}**`, (route: Route) => {
    const req = route.request();
    const url = new URL(req.url());
    if (url.pathname === "/") return route.fulfill({ contentType: "text/html", body: `<!doctype html><html><body><div id="root"></div><script>${js}</script></body></html>` });
    if (req.method() !== "GET") posted.push({ path: url.pathname, query: url.search, body: req.postDataBuffer()?.toString("latin1") ?? "" });
    const json = (status: number, body: unknown) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) });
    if (url.pathname === "/api/sendfile/file") return json(200, { ok: true, file: STAGED });
    if (url.pathname === "/api/sendfile") return json(sendAnswer.status, sendAnswer.body);
    if (url.pathname.startsWith("/api/cmd/")) return json(200, verdict);
    if (url.pathname.startsWith("/api/")) return json(200, { ok: true, id: 41 });
    return route.fulfill({ status: 404, body: "" });
  });
  await page.goto(BASE);
  await expect.poll(() => page.evaluate(() => typeof (window as { setView?: unknown }).setView)).toBe("function");
  await setView(saved, open);
}

beforeEach(async () => {
  errors = [];
  posted = [];
  sendAnswer = { status: 200, body: { ok: true, id: 9 } };
  verdict = pending;
  await start();
});

const saved: Message[] = [{ mid: "1790670000000", author: "Anna Rossi", text: "saved at the last visit", mine: 0, reacts: "" }];
const setView = (rows: Message[] | null, status: OpenStatus | null, extra: { chat?: string; acc?: number; noFiles?: string } = {}) =>
  page.evaluate((v) => (window as unknown as { setView: (x: unknown) => void }).setView(v), { rows, open: status, ...extra });
const shows = (text: string) => page.evaluate((t) => document.body.innerText.includes(t), text);
const until = (text: string, shown = true) => expect.poll(() => shows(text), { timeout: 5000 }).toBe(shown);
const box = () => page.getByRole("textbox", { name: "Message" });
const chip = () => page.getByRole("group", { name: "File to send" });
const sendButton = () => page.getByRole("button", { name: "Send", exact: true });
const sent = (route: string) => posted.filter((p) => p.path === route);
const toasts = () => page.locator("[data-sonner-toast]").allInnerTexts();
const toasted = (text: string) => expect.poll(async () => (await toasts()).join("\n"), { timeout: 5000 }).toContain(text);
const buffer = (size: number) => Buffer.alloc(size, 7);

async function attach(name: string, mimeType: string, data: Buffer) {
  const [chooser] = await Promise.all([page.waitForEvent("filechooser"), page.getByRole("button", { name: "Attach a file" }).click()]);
  expect(chooser.isMultiple()).toBe(false);
  await chooser.setFiles({ name, mimeType, buffer: data });
}

// a file put in the box as the system does: through a DataTransfer of the page
const fromClipboard = (files: { name: string; type: string; size: number }[]) =>
  page.evaluate((fs) => {
    const dt = new DataTransfer();
    for (const f of fs) dt.items.add(new File([new Uint8Array(f.size).fill(7)], f.name, { type: f.type }));
    const e = new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true });
    document.querySelector("textarea")!.dispatchEvent(e);
    return e.defaultPrevented;
  }, files);
const dropped = (files: { name: string; type: string; size: number }[]) =>
  page.evaluate((fs) => {
    const dt = new DataTransfer();
    for (const f of fs) dt.items.add(new File([new Uint8Array(f.size).fill(7)], f.name, { type: f.type }));
    const e = new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true });
    document.querySelector("textarea")!.dispatchEvent(e);
    return e.defaultPrevented;
  }, files);

describe("a file in the compose box", () => {
  it("is refused with the reason of the account that sends images only, whose button offers just those", async () => {
    const why = "The relay of this account cannot send files now.";
    await setView(saved, open, { noFiles: why });
    expect(await page.getByRole("button", { name: "Attach a file" }).count()).toBe(0);
    expect(await page.getByRole("button", { name: "Attach an image" }).count()).toBe(1);
    expect(await page.locator('input[type="file"]').getAttribute("accept")).toContain("image/png");
    await dropped([{ name: "a.pdf", type: "application/pdf", size: 10 }]);
    await toasted(why);
    expect(await chip().count()).toBe(0);
    await fromClipboard([{ name: "a.png", type: "image/png", size: 10 }]);
    await expect.poll(() => page.getByAltText("Image to send").count()).toBe(1);
    expect(sent("/api/sendfile/file")).toEqual([]);
  });

  it("is attached with any type from the button, waits as a chip with its name and size, and goes with the caption", async () => {
    expect(await page.locator('input[type="file"]').getAttribute("accept")).toBeNull();
    expect(await sendButton().isDisabled()).toBe(true);
    await attach("Q3 report.pdf", "application/pdf", buffer(2460));
    await expect.poll(() => chip().innerText()).toContain("Q3 report.pdf");
    expect(await chip().innerText()).toContain("2.5 kB");
    expect(await chip().getByRole("button", { name: "Remove file" }).count()).toBe(1);
    expect(await page.getByAltText("Image to send").count()).toBe(0);
    await box().fill("the report");
    await sendButton().click();
    await expect.poll(() => sent("/api/sendfile").length).toBe(1);
    const [post] = sent("/api/sendfile");
    expect(post.query).toBe("?a=2");
    expect(JSON.parse(post.body)).toEqual({ name: "Anna Rossi", text: "the report", file: STAGED, filename: "Q3 report.pdf" });
    expect(sent("/api/sendfile/file").map((p) => [p.query, p.body.length])).toEqual([["?a=2", 2460]]);
    expect(sent("/api/sendimage")).toEqual([]);
    expect(await chip().count()).toBe(0);
    await until("Sending…");
    expect(await page.getByRole("button", { name: /Q3 report/ }).count()).toBe(0);
    verdict = done;
    await until("Sending…", false);
    await until("Q3 report.pdf", false);
    expect(await toasts()).toEqual([]);
    expect(errors).toEqual([]);
  });

  it("goes with no caption, and nothing goes with neither a file nor a caption", async () => {
    await attach("notes.txt", "text/plain", buffer(10));
    await expect.poll(() => sendButton().isEnabled()).toBe(true);
    await sendButton().click();
    await expect.poll(() => sent("/api/sendfile").length).toBe(1);
    expect(JSON.parse(sent("/api/sendfile")[0].body).text).toBe("");
    await expect.poll(() => sendButton().isDisabled()).toBe(true);
    await box().focus();
    await page.keyboard.press("Enter");
    expect(posted.filter((p) => !["/api/open", "/api/sendfile/file", "/api/sendfile"].includes(p.path))).toEqual([]);
  });

  it("is sent as text when it is only a caption, and a file takes no part in it", async () => {
    await box().fill("only words");
    await sendButton().click();
    await expect.poll(() => sent("/api/send").length).toBe(1);
    expect(JSON.parse(sent("/api/send")[0].body)).toEqual({ name: "Anna Rossi", text: "only words" });
    expect(sent("/api/sendfile")).toEqual([]);
  });

  it("keeps an image on the image flow, with its preview and no chip", async () => {
    await attach("photo.png", "image/png", PNG);
    await expect.poll(() => page.getByAltText("Image to send").count()).toBe(1);
    expect(await chip().count()).toBe(0);
    await sendButton().click();
    await expect.poll(() => sent("/api/sendimage").length).toBe(1);
    expect(sent("/api/sendimage")[0].body).toContain('filename="photo.png"');
    expect(sent("/api/sendfile")).toEqual([]);
  });

  it("holds one thing at a time: a file replaces an image and an image replaces a file", async () => {
    await attach("photo.png", "image/png", PNG);
    await expect.poll(() => page.getByAltText("Image to send").count()).toBe(1);
    await attach("a.pdf", "application/pdf", buffer(10));
    await expect.poll(() => chip().count()).toBe(1);
    expect(await page.getByAltText("Image to send").count()).toBe(0);
    await attach("photo.png", "image/png", PNG);
    await expect.poll(() => page.getByAltText("Image to send").count()).toBe(1);
    expect(await chip().count()).toBe(0);
  });

  it("is taken away by its Remove button, and nothing is sent", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await chip().getByRole("button", { name: "Remove file" }).click();
    await expect.poll(() => chip().count()).toBe(0);
    expect(await box().evaluate((el) => el === document.activeElement)).toBe(true);
    expect(await sendButton().isDisabled()).toBe(true);
    await page.keyboard.press("Enter");
    expect(sent("/api/sendfile")).toEqual([]);
  });

  it("is taken from a paste or a drop, and from nothing that is more than one file", async () => {
    expect(await fromClipboard([{ name: "pasted.zip", type: "application/zip", size: 20 }])).toBe(true);
    await expect.poll(() => chip().innerText()).toContain("pasted.zip");
    await chip().getByRole("button", { name: "Remove file" }).click();
    expect(await dropped([{ name: "dropped.docx", type: "", size: 20 }])).toBe(true);
    await expect.poll(() => chip().innerText()).toContain("dropped.docx");
    await chip().getByRole("button", { name: "Remove file" }).click();
    expect(await dropped([{ name: "one.pdf", type: "application/pdf", size: 20 }, { name: "two.pdf", type: "application/pdf", size: 20 }])).toBe(true);
    await toasted("One file at a time");
    expect(await chip().count()).toBe(0);
    await fromClipboard([{ name: "shot.png", type: "image/png", size: 20 }]);
    await expect.poll(() => page.getByAltText("Image to send").count()).toBe(1);
    expect(await chip().count()).toBe(0);
  });

  it("is refused with its reason when it is empty or has a name that cannot be used, and is taken at any size", async () => {
    await attach("empty.pdf", "application/pdf", buffer(0));
    await toasted("Empty file");
    await fromClipboard([{ name: "..", type: "application/pdf", size: 20 }]);
    await toasted("The file name cannot be used: rename the file");
    expect(await chip().count()).toBe(0);
    expect(await sendButton().isDisabled()).toBe(true);
    await attach("big.bin", "", buffer(10_100_000));
    await expect.poll(() => chip().innerText()).toContain("10.1 MB");
  });

  it("is not taken into a reply", async () => {
    await page.getByText("saved at the last visit").hover();
    await page.getByRole("button", { name: "Reply with quote" }).click();
    await until("Replying to Anna Rossi");
    expect(await page.getByRole("button", { name: "Attach a file" }).isDisabled()).toBe(true);
    expect(await fromClipboard([{ name: "a.pdf", type: "application/pdf", size: 20 }])).toBe(true);
    await toasted("Files go in a new message, not in a reply or an edit");
    expect(await chip().count()).toBe(0);
  });
});

describe("a file waiting to go", () => {
  it("never goes to another chat or another account", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await expect.poll(() => chip().count()).toBe(1);
    await setView(saved, open, { chat: "Bruno Bianchi" });
    await expect.poll(() => chip().count()).toBe(0);
    expect(await sendButton().isDisabled()).toBe(true);
    await setView(saved, open, {});
    expect(await chip().count()).toBe(0);
    await attach("a.pdf", "application/pdf", buffer(10));
    await expect.poll(() => chip().count()).toBe(1);
    await setView(saved, open, { acc: 3 });
    await expect.poll(() => chip().count()).toBe(0);
    expect(await sendButton().isDisabled()).toBe(true);
    expect(sent("/api/sendfile")).toEqual([]);
  });

  it("is followed for the chat and account it was sent to, whatever is open when it ends", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    await expect.poll(() => sent("/api/sendfile").length).toBe(1);
    await setView(saved, open, { chat: "Bruno Bianchi", acc: 3 });
    expect(await page.getByPlaceholder("Message Bruno Bianchi").count()).toBe(1);
    expect(await shows("Sending…")).toBe(false);
    verdict = { status: "failed", result: { reason: "upload", detail: "AADSTS70000" } };
    await toasted("The file could not be uploaded to OneDrive.");
    expect(sent("/api/sendfile")).toHaveLength(1);
    expect(sent("/api/sendfile")[0].query).toBe("?a=2");
    expect(JSON.parse(sent("/api/sendfile")[0].body).name).toBe("Anna Rossi");
    expect(await shows("AADSTS")).toBe(false);
  });

  it("is sent once, whatever the number of presses on Send or Enter", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().dblclick();
    await box().focus();
    await page.keyboard.press("Enter");
    await page.keyboard.press("Enter");
    await new Promise((r) => setTimeout(r, 1500));
    expect(sent("/api/sendfile")).toHaveLength(1);
    expect(await chip().count()).toBe(0);
  });

  it("is not sent again by a failure: it has to be attached again", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    verdict = { status: "failed", result: { reason: "no-light" } };
    await toasted("The account has no light sign-in, so it cannot send files.");
    await until("Sending…", false);
    expect(await chip().count()).toBe(0);
    expect(await sendButton().isDisabled()).toBe(true);
    await new Promise((r) => setTimeout(r, 1500));
    expect(sent("/api/sendfile")).toHaveLength(1);
  });
});

describe("why a file was not sent", () => {
  it("is the sentence of the reason and of its detail word, and nothing the service said", async () => {
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    verdict = { status: "failed", result: { reason: "binding", detail: "account unknown" } };
    await toasted("The OneDrive belongs to a different Teams identity than this account. The account is not identified yet: wait a minute, then try again.");
    await attach("b.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    verdict = { status: "failed", result: { reason: "share-denied", detail: "status 403 https://tenant.example/f?token=secret" } };
    await toasted("OneDrive refused to share the file with the chat.");
    const text = (await toasts()).join("\n");
    expect(text).not.toContain("403");
    expect(text).not.toContain("secret");
    expect(errors).toEqual([]);
  });

  it("is the sentence of the server when it refuses before queueing", async () => {
    sendAnswer = { status: 409, body: { detail: "A shared account cannot send files." } };
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    await toasted("A shared account cannot send files.");
    expect(posted.filter((p) => p.path.startsWith("/api/cmd"))).toEqual([]);
  });

  it("is that nothing was confirmed when the command has no verdict after 105 s", async () => {
    await page.clock.install();
    await attach("a.pdf", "application/pdf", buffer(10));
    await sendButton().click();
    await expect.poll(() => sent("/api/sendfile").length).toBe(1);
    for (let i = 0; i < 200 && !(await toasts()).length; i++) {
      await page.clock.runFor(700);
      await new Promise((r) => setTimeout(r, 15));
    }
    await toasted("Not confirmed: check the chat before sending again.");
    expect(sent("/api/sendfile")).toHaveLength(1);
  });
});

describe("a file that Teams has not given a link for yet", () => {
  const rows = (files: { name: string; url: string }[]): Message[] => [{ mid: "1790670000001", author: "me", text: "", mine: 1, reacts: "", files }];

  it("shows each as a plain card of its own that downloads nothing, and the others still download", async () => {
    await setView(
      rows([
        { name: "first.pdf", url: "" },
        { name: "second.pdf", url: "" },
        { name: "second.pdf", url: "" },
        { name: "linked.pdf", url: "https://tenant.sharepoint.com/f/linked.pdf" },
      ]),
      open,
    );
    await until("linked.pdf");
    expect(await page.getByText("first.pdf").count()).toBe(1);
    expect(await page.getByText("second.pdf").count()).toBe(2);
    expect(await page.getByRole("button", { name: /first\.pdf|second\.pdf/ }).count()).toBe(0);
    await page.getByText("first.pdf").click();
    await page.getByText("second.pdf").first().click();
    await new Promise((r) => setTimeout(r, 300));
    expect(sent("/api/download")).toEqual([]);
    await page.getByRole("button", { name: /linked\.pdf/ }).click();
    await expect.poll(() => sent("/api/download").length).toBe(1);
    expect(JSON.parse(sent("/api/download")[0].body)).toEqual({ url: "https://tenant.sharepoint.com/f/linked.pdf", name: "linked.pdf" });
    expect(errors.filter((e) => /key/i.test(e))).toEqual([]);
  });
});

describe("on a phone", () => {
  const LONG = `${"quarterly-report-with-a-very-long-name-".repeat(5)}final.pdf`;
  const fits = async () => {
    const width = page.viewportSize()!.width;
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
    return width;
  };

  it("keeps the chip, its Remove button and the box within the screen for a long name", async () => {
    await start({ width: 360, height: 740 });
    await attach(LONG, "application/pdf", buffer(1_234_567));
    await expect.poll(() => chip().count()).toBe(1);
    const width = await fits();
    const c = (await chip().boundingBox())!;
    expect(c.x).toBeGreaterThanOrEqual(0);
    expect(c.x + c.width).toBeLessThanOrEqual(width);
    const remove = (await chip().getByRole("button", { name: "Remove file" }).boundingBox())!;
    expect(remove.x + remove.width).toBeLessThanOrEqual(width);
    expect(Math.min(remove.width, remove.height)).toBeGreaterThanOrEqual(24);
    const send = (await sendButton().boundingBox())!;
    expect(send.x + send.width).toBeLessThanOrEqual(width);
    expect(await chip().innerText()).toContain("1.2 MB");
  });

  it("keeps the card of the file being sent within the screen too", async () => {
    await start({ width: 360, height: 740 });
    await attach(LONG, "application/pdf", buffer(100));
    await sendButton().click();
    await until("Sending…");
    await fits();
    const card = (await page.getByText(LONG).first().boundingBox())!;
    expect(card.x + card.width).toBeLessThanOrEqual(360);
  });
});
