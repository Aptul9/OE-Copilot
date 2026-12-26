import { readFileSync } from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fileProblem, fileReasonText, isImageFile, sendFile, sizeLabel } from "@/lib/client";

const file = (type: string, size: number, name = "report.pdf") => new File([new Uint8Array(size)], name, { type });

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("a file picked in the app", () => {
  it("is an image only when it is a PNG, JPEG, GIF or WebP", () => {
    for (const type of ["image/png", "image/jpeg", "image/gif", "image/webp"]) expect(isImageFile(file(type, 10)), type).toBe(true);
    for (const type of ["application/pdf", "image/svg+xml", "text/plain", ""]) expect(isImageFile(file(type, 10)), type).toBe(false);
  });

  it("goes when it is 1 byte or more under a plain name, whatever its type and size", () => {
    expect(fileProblem({ name: "disk.img", size: 50e9, type: "" } as File)).toBeNull();
    expect(fileProblem(file("", 1000))).toBeNull();
    expect(fileProblem(file("application/pdf", 1, ".hidden"))).toBeNull();
    expect(fileProblem(file("application/pdf", 1, "é".repeat(255)))).toBeNull();
  });

  it("is refused with the reason otherwise", () => {
    expect(fileProblem(file("application/pdf", 0))).toBe("Empty file");
    for (const name of ["", " ", ".", "..", "a\u0007.pdf", "a\nb.pdf", "a\\b.pdf", "é".repeat(256)]) {
      expect(fileProblem(file("application/pdf", 10, name)), JSON.stringify(name)).toBe("The file name cannot be used: rename the file");
    }
  });

  it("shows its size in the unit it is closest to", () => {
    expect([1, 999, 1000, 1500, 999_949, 1e6, 2_460_000, 10e6, 999.9e6, 1e9, 4_360_000_000].map(sizeLabel)).toEqual(["1 B", "999 B", "1 kB", "1.5 kB", "999.9 kB", "1 MB", "2.5 MB", "10 MB", "999.9 MB", "1 GB", "4.4 GB"]);
  });
});

// The Rust side of the vocabulary: the sentence of each reason and the details a caller may read
const RUST = readFileSync(path.join(__dirname, "../webapp-rs/src/agent/files/mod.rs"), "utf8");
const RUST_DETAILS = readFileSync(path.join(__dirname, "../webapp-rs/src/mcp/tools.rs"), "utf8");
const REASONS = ["no-light", "shared-account", "mcas", "no-grant", "policy", "no-drive", "binding", "recipients", "share-denied", "empty", "upload", "rejected", "unknown"];
const SENTENCES: Record<string, string> = {
  "no-light": "The account has no light sign-in, so it cannot send files.",
  "shared-account": "A shared account cannot send files.",
  mcas: "The tenant controls the session with Defender for Cloud Apps, so files cannot be sent.",
  "no-grant": "Microsoft gave this account no access to its OneDrive.",
  policy: "A policy of the tenant refuses file access for this account.",
  "no-drive": "The account has no OneDrive.",
  binding: "The OneDrive belongs to a different Teams identity than this account.",
  recipients: "The members of the chat could not be read or granted.",
  "share-denied": "OneDrive refused to share the file with the chat.",
  empty: "The file is empty.",
  upload: "The file could not be uploaded to OneDrive.",
  rejected: "Teams refused the message.",
  unknown: "The message may or may not have been sent.",
};
const DETAILS: Record<string, string> = {
  "account unknown": "The account is not identified yet: wait a minute, then try again.",
  "no room": "The computer of the relay has no room for it: it keeps 5 GB of its disk free.",
  "not from the server": "The relay did not get it from the server: try again.",
};
const DEFAULT = "Teams did not get to it in time.";

describe("why a file was not sent", () => {
  it("is the sentence of each of the 13 reasons, in the order of the server", () => {
    expect(Object.keys(SENTENCES)).toEqual(REASONS);
    for (const reason of REASONS) expect(fileReasonText({ reason }), reason).toBe(SENTENCES[reason]);
  });

  it("says the same as the server for every reason and every detail word", () => {
    const names = new Map([...RUST.matchAll(/Reason::(\w+) => "([a-z-]+)",/g)].map((m) => [m[1], m[2]]));
    const found = Object.fromEntries([...RUST.matchAll(/Reason::(\w+) => (?:"([^"]* [^"]*)",|\{\s*"([^"]* [^"]*)"\s*\})/g)].map((m) => [names.get(m[1]), m[2] ?? m[3]]));
    expect(found).toEqual(SENTENCES);
    const words = RUST_DETAILS.match(/const FILE_DETAILS: \[&str; \d+\] =\s*\[([^\]]*)\]/)?.[1].match(/"[^"]+"/g)?.map((w) => w.slice(1, -1));
    expect(words).toEqual(Object.keys(DETAILS));
  });

  it("is the default sentence for a reason the app does not know and for no result", () => {
    for (const result of [{ reason: "something-new" }, { reason: 7 }, { reason: "toString" }, {}, null, undefined, "no-grant", 5]) expect(fileReasonText(result), JSON.stringify(result)).toBe(DEFAULT);
  });

  it("adds the sentence of each detail word of the server", () => {
    for (const [detail, sentence] of Object.entries(DETAILS)) {
      expect(fileReasonText({ reason: "no-grant", detail }), detail).toBe(`${SENTENCES["no-grant"]} ${sentence}`);
    }
    expect(fileReasonText({ reason: "binding", detail: "account unknown" })).toBe(`${SENTENCES.binding} ${DETAILS["account unknown"]}`);
  });

  it("says what to do once: in the reason, never again in a detail", () => {
    for (const [word, sentence] of Object.entries(DETAILS)) expect(sentence, word).not.toMatch(/Settings|Connect/);
    expect(SENTENCES["no-grant"]).not.toMatch(/consent/);
    expect(SENTENCES.binding).not.toMatch(/token/);
    for (const sentence of Object.values({ ...SENTENCES, ...DETAILS })) expect(sentence.match(/\. /g)).toBeNull();
  });

  it("adds nothing for any other detail, nor shows it", () => {
    for (const detail of ["deadline", "status 403", "AADSTS70000", "https://x.example/?token=abc", "", 7, null, "toString"]) {
      expect(fileReasonText({ reason: "no-grant", detail }), String(detail)).toBe(SENTENCES["no-grant"]);
    }
    expect(fileReasonText({ reason: "something-new", detail: "account unknown" })).toBe(`${DEFAULT} ${DETAILS["account unknown"]}`);
  });
});

// The routes of the app: /api/sendfile/file stages the bytes (XMLHttpRequest, which tells how far they are), /api/sendfile
// answers the id of the command, /api/cmd/<id> its outcome
const STAGED = "0123456789abcdef.bin";

function app(opts: { upload?: { status?: number; body?: string; steps?: number[]; lost?: boolean }; send?: () => Response | Promise<Response>; verdict?: (read: number) => unknown }) {
  let reads = 0;
  const uploads: { method: string; url: string; headers: Record<string, string>; body: unknown }[] = [];
  const answer = opts.upload ?? {};
  vi.stubGlobal(
    "XMLHttpRequest",
    class {
      upload: { onprogress?: (e: { lengthComputable: boolean; loaded: number; total: number }) => void } = {};
      status = 0;
      responseText = "";
      onload?: () => void;
      onerror?: () => void;
      request = { method: "", url: "", headers: {} as Record<string, string>, body: null as unknown };
      open(method: string, url: string) {
        Object.assign(this.request, { method, url });
      }
      setRequestHeader(name: string, value: string) {
        this.request.headers[name] = value;
      }
      send(body: unknown) {
        uploads.push({ ...this.request, body });
        void Promise.resolve().then(() => {
          for (const share of answer.steps ?? []) this.upload.onprogress?.({ lengthComputable: true, loaded: share * 1000, total: 1000 });
          if (answer.lost) return this.onerror?.();
          this.status = answer.status ?? 200;
          this.responseText = answer.body ?? JSON.stringify({ ok: true, file: STAGED });
          this.onload?.();
        });
      }
    },
  );
  const fetch = vi.fn(async (...[url]: [string, RequestInit?]) => {
    if (url.startsWith("/api/sendfile")) return opts.send ? opts.send() : new Response(JSON.stringify({ ok: true, id: 9 }), { status: 200 });
    return new Response(JSON.stringify(opts.verdict ? opts.verdict(reads++) : { status: "pending", result: null }), { status: 200 });
  });
  vi.stubGlobal("fetch", fetch);
  return Object.assign(fetch, { uploads });
}

const sent = (fetch: ReturnType<typeof app>) => fetch.mock.calls.filter(([url]) => String(url).startsWith("/api/sendfile"));
const reads = (fetch: ReturnType<typeof app>) => fetch.mock.calls.filter(([url]) => String(url).startsWith("/api/cmd/"));
const NOT_CONFIRMED = "Not confirmed: check the chat before sending again.";

describe("sending a file", () => {
  it("puts the file as the body of a request, then posts the chat, the caption and the staged name", async () => {
    const fetch = app({ verdict: () => ({ status: "done", result: null }) });
    vi.useFakeTimers();
    const picked = file("application/pdf", 20, "Q3 report.pdf");
    const outcome = sendFile("Anna Rossi", picked, "the report", 3);
    await vi.advanceTimersByTimeAsync(700);
    await expect(outcome).resolves.toEqual({ status: "done", result: null });
    expect(fetch.uploads).toEqual([{ method: "PUT", url: "/api/sendfile/file?a=3", headers: { "Content-Type": "application/octet-stream" }, body: picked }]);
    const [[url, init]] = sent(fetch);
    expect(url).toBe("/api/sendfile?a=3");
    expect(init?.method).toBe("POST");
    expect(init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(init?.body as string)).toEqual({ name: "Anna Rossi", text: "the report", file: STAGED, filename: "Q3 report.pdf" });
    expect(reads(fetch)).toHaveLength(1);
    expect(reads(fetch)[0][0]).toBe("/api/cmd/9?a=3");
  });

  it("tells one percentage that only grows: the first half the browser's, the second the agent's", async () => {
    vi.useFakeTimers();
    const agent = [{}, { progress: 0 }, { progress: 32 }, { progress: 40 }, { progress: 30 }, { progress: 100 }];
    app({ upload: { steps: [0.2, 0.5, 1] }, verdict: (n) => (n < agent.length ? { status: "running", result: null, ...agent[n] } : { status: "done", result: null }) });
    const told: number[] = [];
    const outcome = sendFile("Anna Rossi", file("application/pdf", 20), "", 3, (percent) => told.push(percent));
    await vi.advanceTimersByTimeAsync((agent.length + 1) * 700);
    await expect(outcome).resolves.toMatchObject({ status: "done" });
    expect(told).toEqual([10, 25, 50, 66, 70, 100]);
  });

  it("follows the command 150 times every 700 ms and says it is not confirmed when no verdict came", async () => {
    vi.useFakeTimers();
    const fetch = app({});
    let outcome: unknown;
    void sendFile("Anna Rossi", file("application/pdf", 20), "", 3).then((r) => (outcome = r));
    await vi.advanceTimersByTimeAsync(149 * 700);
    expect(reads(fetch)).toHaveLength(149);
    expect(outcome).toBeUndefined();
    await vi.advanceTimersByTimeAsync(700);
    expect(reads(fetch)).toHaveLength(150);
    expect(outcome).toEqual({ status: "failed", result: null, detail: NOT_CONFIRMED });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(reads(fetch)).toHaveLength(150);
    expect(sent(fetch)).toHaveLength(1);
  });

  it("follows on while the progress moves or the file waits for its turn, and 150 reads after it stops", async () => {
    vi.useFakeTimers();
    const fetch = app({ verdict: (n) => (n < 200 ? { status: "pending", result: null, waiting: true } : { status: "running", result: null, progress: Math.min(n - 200, 90) }) });
    let outcome: unknown;
    void sendFile("Anna Rossi", file("application/pdf", 20), "", 3).then((r) => (outcome = r));
    await vi.advanceTimersByTimeAsync((291 + 149) * 700);
    expect(outcome).toBeUndefined();
    await vi.advanceTimersByTimeAsync(700);
    expect(reads(fetch)).toHaveLength(441);
    expect(outcome).toMatchObject({ status: "failed", detail: NOT_CONFIRMED });
  });

  it("gives the reason of a failed command as it is, with no detail of its own", async () => {
    vi.useFakeTimers();
    app({ verdict: (n) => (n < 2 ? { status: "pending", result: null } : { status: "failed", result: { reason: "no-grant", detail: "account unknown" } }) });
    const outcome = sendFile("Anna Rossi", file("application/pdf", 20), "", 3);
    await vi.advanceTimersByTimeAsync(3 * 700);
    const r = await outcome;
    expect(r).toEqual({ status: "failed", result: { reason: "no-grant", detail: "account unknown" } });
    expect(fileReasonText(r.result)).toBe(`${SENTENCES["no-grant"]} ${DETAILS["account unknown"]}`);
  });

  it("says it is not confirmed for a failed command that left no reason", async () => {
    vi.useFakeTimers();
    app({ verdict: () => ({ status: "failed", result: null }) });
    const outcome = sendFile("Anna Rossi", file("application/pdf", 20), "", 3);
    await vi.advanceTimersByTimeAsync(700);
    await expect(outcome).resolves.toMatchObject({ status: "failed", detail: NOT_CONFIRMED });
  });

  it("gives the refusal of the bytes and posts nothing: nothing is queued by them alone", async () => {
    const full = "The server does not have room for this file: it keeps 5 GB of its disk free.";
    for (const [upload, detail] of [
      [{ status: 413, body: JSON.stringify({ detail: full }) }, full],
      [{ status: 409, body: JSON.stringify({ detail: "A shared account cannot send files." }) }, "A shared account cannot send files."],
      [{ status: 502, body: "<html>Bad gateway from proxy.internal</html>" }, "The file could not be uploaded."],
      [{ status: 500, body: JSON.stringify({ detail: "internal" }) }, "The file could not be uploaded."],
      [{ lost: true }, "The file could not be uploaded."],
    ] as const) {
      const fetch = app({ upload });
      await expect(sendFile("Anna Rossi", file("application/pdf", 20), "", 3)).resolves.toEqual({ status: "failed", result: null, detail });
      expect(fetch.uploads).toHaveLength(1);
      expect(fetch).not.toHaveBeenCalled();
    }
  });

  it("gives the refusal of the server and follows nothing", async () => {
    vi.useFakeTimers();
    const fetch = app({ send: () => new Response(JSON.stringify({ detail: "A shared account cannot send files." }), { status: 409 }) });
    await expect(sendFile("Anna Rossi", file("application/pdf", 20), "", 3)).resolves.toEqual({ status: "failed", result: null, detail: "A shared account cannot send files." });
    expect(reads(fetch)).toHaveLength(0);
  });

  it("says it is not confirmed when a proxy or the server fails after the post, whatever it says, and posts once", async () => {
    vi.useFakeTimers();
    for (const [status, body] of [
      [502, "<html>Bad gateway from proxy.internal</html>"],
      [504, JSON.stringify({ detail: "upstream timed out at 10.0.0.7" })],
      [500, JSON.stringify({ detail: "internal" })],
      [503, ""],
    ] as const) {
      const fetch = app({ send: () => new Response(body, { status }) });
      const r = await sendFile("Anna Rossi", file("application/pdf", 20), "", 3);
      expect(r, String(status)).toEqual({ status: "failed", result: null, detail: NOT_CONFIRMED });
      expect(sent(fetch), String(status)).toHaveLength(1);
      expect(reads(fetch), String(status)).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(sent(fetch), String(status)).toHaveLength(1);
    }
  });

  it("keeps the refusals the server gives before it queues anything", async () => {
    vi.useFakeTimers();
    for (const [status, detail] of [
      [400, "Invalid file name"],
      [409, "A shared account cannot send files."],
      [413, "Text too long"],
    ] as const) {
      const fetch = app({ send: () => new Response(JSON.stringify({ detail }), { status }) });
      await expect(sendFile("Anna Rossi", file("application/pdf", 20), "", 3)).resolves.toEqual({ status: "failed", result: null, detail });
      expect(sent(fetch)).toHaveLength(1);
      expect(reads(fetch)).toHaveLength(0);
    }
  });

  it("says it is not confirmed when the answer to the post never came: the file may be queued", async () => {
    vi.useFakeTimers();
    const fetch = app({ send: () => Promise.reject(new TypeError("Failed to fetch")) });
    await expect(sendFile("Anna Rossi", file("application/pdf", 20), "", 3)).resolves.toEqual({ status: "failed", result: null, detail: NOT_CONFIRMED });
    expect(sent(fetch)).toHaveLength(1);
    expect(reads(fetch)).toHaveLength(0);
  });
});
