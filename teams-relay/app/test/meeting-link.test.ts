// The link a user pastes to join a meeting: the phone applies the grammar of the web app byte for byte, on the cases both
// sides read from links.json, and keeps the link to the one request that carries it.
import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { joinChat, joinLink, type JoinEffects } from "@/lib/join-flow";
import { askedMeeting, meetingLinkIn, meetingTarget, noLinkText, parseMeetingLink } from "@/lib/meeting";

type Kind = "code" | "ids" | null;
type Template = { prefix: string; pad_char: string; total_length: number; suffix?: string };
type Links = { cases: { text: string; kind: Kind; parts?: Record<string, string | null> }[]; generated_cases: { kind: Kind; template: Template }[] };
const links = JSON.parse(fs.readFileSync(path.join(__dirname, "../webapp-rs/src/calling/meeting/links.json"), "utf8")) as Links;

// a generated case is its prefix padded to total_length, then the suffix
const expand = (t: Template) => t.prefix + t.pad_char.repeat(t.total_length - t.prefix.length) + (t.suffix ?? "");
const cases = [...links.cases.map((c) => ({ text: c.text, kind: c.kind })), ...links.generated_cases.map((c) => ({ text: expand(c.template), kind: c.kind }))];

const CODE = "https://teams.microsoft.com/meet/123456789012";
const IDS =
  "https://teams.microsoft.com/l/meetup-join/19%3ameeting_ZmljdGl0aW91cw%40thread.v2/1700000000000?context=%7b%22Tid%22%3a%2200000000-0000-4000-8000-000000000001%22%2c%22Oid%22%3a%2200000000-0000-4000-8000-000000000002%22%7d";

afterEach(() => vi.useRealTimers());

describe("the link grammar", () => {
  it("answers the kind of every accepted case of links.json and null for every refusal", () => {
    expect(cases).toHaveLength(112);
    expect(cases.filter((c) => c.kind === "code")).toHaveLength(24);
    expect(cases.filter((c) => c.kind === "ids")).toHaveLength(12);
    expect(cases.filter((c) => c.kind === null)).toHaveLength(76);
    cases.forEach((c, i) => expect(parseMeetingLink(c.text), `case ${i}`).toBe(c.kind));
  });

  it("gives the parts of a link as the web app reads them, for the calling worker", () => {
    const parts = links.cases.filter((c) => c.parts);
    expect(parts.length).toBeGreaterThan(20);
    for (const c of parts) expect(meetingTarget(c.text), c.text).toEqual(Object.fromEntries(Object.entries(c.parts!).filter(([, v]) => v !== null)));
    // the thread of a meeting in a channel goes with the post it hangs from
    const channel = "https://teams.microsoft.com/l/meetup-join/19%3aGeneral%40thread.tacv2/1700000000000?context=%7b%22Tid%22%3a%2200000000-0000-4000-8000-00000000000A%22%2c%22Oid%22%3a%2200000000-0000-4000-8000-000000000002%22%7d";
    expect(meetingTarget(channel)).toEqual({ thread: "19:General@thread.tacv2;messageid=1700000000000", tenant: "00000000-0000-4000-8000-00000000000a", organizer: "00000000-0000-4000-8000-000000000002" });
    expect(meetingTarget("https://teams.microsoft.com/meet/123")).toBeNull();
  });

  it("trims the ASCII whitespace of the grammar only, counts 2048 UTF-16 units after the trim, and refuses a port or a repeated parameter", () => {
    for (const ws of [" ", "\t", "\n", "\f", "\r", " \t\r\n\f "]) {
      expect(parseMeetingLink(ws + CODE + ws), JSON.stringify(ws)).toBe("code");
      expect(parseMeetingLink(ws + IDS + ws), JSON.stringify(ws)).toBe("ids");
    }
    for (const ws of ["\v", "\u00a0", "\u2003", "\ufeff"]) {
      expect(parseMeetingLink(ws + CODE), JSON.stringify(ws)).toBeNull();
      expect(parseMeetingLink(CODE + ws), JSON.stringify(ws)).toBeNull();
    }
    expect(parseMeetingLink("")).toBeNull();
    expect(parseMeetingLink(" \n ")).toBeNull();
    const padded = (n: number) => `${CODE}?x=`.padEnd(n, "a");
    expect(parseMeetingLink(padded(2048))).toBe("code");
    expect(parseMeetingLink(padded(2048) + "\n")).toBe("code");
    expect(parseMeetingLink(padded(2049))).toBeNull();
    // the length is the length of the string: an astral character is two units, and any non-ASCII one is refused anyway
    expect(parseMeetingLink(`${CODE}?x=\u{1f600}`)).toBeNull();
    expect(parseMeetingLink(padded(2047) + "\u00e9")).toBeNull();
    for (const port of [":443", ":8080", ":"]) expect(parseMeetingLink(CODE.replace(".com", `.com${port}`)), port).toBeNull();
    expect(parseMeetingLink(`${CODE}?p=abc123&p=abc123`)).toBeNull();
    expect(parseMeetingLink(`${CODE}?p=abc123&q=1&P=x`)).toBe("code");
    expect(parseMeetingLink(`${IDS}&context=%7b%7d`)).toBeNull();
    expect(parseMeetingLink(IDS)).toBe("ids");
  });

  it("returns the kind and no text, and the pasted link reaches one request body and nothing else", async () => {
    for (const c of cases) {
      const kind = parseMeetingLink(c.text);
      expect(kind === null || kind === "code" || kind === "ids").toBe(true);
    }
    // no timer of the flow outlives the test
    vi.useFakeTimers();
    const link = "https://teams.microsoft.com/meet/123456789012?p=abc123";
    const hidden = ["abc123", "123456789012"];
    const runs: [string, Parameters<typeof recorder>[0]][] = [
      ["joined", {}],
      ["refused by the web app", { post: () => Promise.reject(new Error("HTTP 409")) }],
      ["a request that failed with the link in its error", { post: () => Promise.reject(new Error(`failed for ${link}`)) }],
      ["a command that failed", { follow: async () => ({ status: "failed", result: { reason: "bad-link" } }) }],
      ["a link that expired", { follow: async () => ({ status: "failed", result: { reason: "expired" } }) }],
      ["no sound", { sound: false }],
    ];
    for (const [why, behavior] of runs) {
      const { fx, log } = recorder(behavior);
      await joinLink(fx, 2, link);
      const posts = log.filter((e) => e.fx === "post");
      expect(posts.length, why).toBe(behavior.sound === false ? 0 : 1);
      if (posts.length) expect(posts[0].args, why).toEqual(["/api/call/join-link", { link }, 2]);
      // every value handed to the other effects, the toast and the placing banner included, is free of the link
      for (const e of log.filter((e) => e.fx !== "post")) for (const h of hidden) expect(JSON.stringify(e.args), `${why}: ${e.fx}`).not.toContain(h);
      if (posts.length) expect(log.filter((e) => e.fx === "setPlacing").length, why).toBeGreaterThan(0);
    }
    // a link that expired says to paste it again, not to open the chat
    const { fx, log } = recorder({ follow: async () => ({ status: "failed", result: { reason: "expired" } }) });
    await joinLink(fx, 2, link);
    expect(log.filter((e) => e.fx === "toast").map((e) => e.args)).toEqual([["error", "Meeting not joined", "The link was not used in time: paste it again."]]);
    // a chat join posts its name and handle to its own path, and its expired says to open the chat again
    const chat = recorder({ follow: async () => ({ status: "failed", result: { reason: "expired" } }) });
    await joinChat(chat.fx, 2, "Weekly sync", "0123456789abcdef");
    expect(chat.log.filter((e) => e.fx === "post").map((e) => e.args)).toEqual([["/api/call/join", { name: "Weekly sync", obs: "0123456789abcdef" }, 2]]);
    expect(chat.log.filter((e) => e.fx === "toast").map((e) => e.args)).toEqual([["error", "Meeting not joined", "The meeting check expired: open the chat again."]]);
  });
});

type Entry = { fx: string; args: unknown[] };

// effects that record what they are handed
function recorder(b: { sound?: boolean; post?: () => Promise<{ id: number }>; follow?: () => Promise<{ status: string; result: unknown }> }) {
  const log: Entry[] = [];
  const fx: JoinEffects = {
    startSound: (...args) => {
      log.push({ fx: "startSound", args });
      return b.sound ?? true;
    },
    stopSound: (...args) => {
      log.push({ fx: "stopSound", args });
    },
    post: (...args) => {
      log.push({ fx: "post", args });
      return (b.post ?? (async () => ({ id: 7 })))();
    },
    follow: (...args) => {
      log.push({ fx: "follow", args });
      return (b.follow ?? (async () => ({ status: "done", result: null })))();
    },
    toast: (...args) => {
      log.push({ fx: "toast", args });
    },
    setPlacing: (...args) => {
      log.push({ fx: "setPlacing", args });
    },
  };
  return { fx, log };
}

describe("meetingLinkIn", () => {
  const link = "https://teams.microsoft.com/meet/1234567890123456?p=abc123";
  const legacy = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_ZmljdGl0aW91cw%40thread.v2/0?context=%7b%22Tid%22%3a%2200000000-0000-4000-8000-000000000001%22%2c%22Oid%22%3a%2200000000-0000-4000-8000-000000000002%22%7d";
  it.each([
    ["a link", link, link],
    ["an invitation", `Riunione di Microsoft Teams\nPartecipa: ${link}\nID riunione: 123 456 789 012 345 6\nPasscode: abc123`, link],
    ["a link between brackets", `Join <${link}>.`, link],
    ["no scheme", "teams.microsoft.com/meet/1234567890123456?p=abc123", link],
    ["http", link.replace("https", "http"), link],
    ["Safe Links", `https://eur02.safelinks.protection.outlook.com/ap/t-59584e83/?url=${encodeURIComponent(link)}&data=05%7C02&reserved=0`, link],
    ["Safe Links around a legacy link", `https://eur02.safelinks.protection.outlook.com/?url=${encodeURIComponent(legacy)}&data=x`, legacy],
    ["the page that opens the app", `https://teams.microsoft.com/dl/launcher/launcher.html?url=${encodeURIComponent(legacy.replace("https://teams.microsoft.com", "/_#"))}&type=meetup-join`, legacy],
    ["Teams web", legacy.replace(".com/l/", ".com/_#/l/"), legacy],
    ["Teams web v2", legacy.replace(".com/l/", ".com/v2/?meetingjoin=true#/l/"), legacy],
    ["the app scheme", legacy.replace("https://teams.microsoft.com/", "msteams:/"), legacy],
    ["ID and passcode of an invitation", "ID riunione: 123 456 789 012 345 6 Passcode: abc123", link],
    ["ID and passcode, German", "Besprechungs-ID: 123 456 789 012 345 6\nKennung: abc123", link],
    ["ID and passcode alone", "123 456 789 012 345 6 abc123", link],
    ["ID alone", "123 456 789 012", "https://teams.microsoft.com/meet/123456789012"],
  ])("%s", (_, text, want) => {
    expect(meetingLinkIn(text)).toBe(want);
  });
  it.each(["", "hello", "https://example.com/meet/123456789012", "https://teams.live.com/meet/9876543210123?p=abc", "https://evil.example/?url=https%3A%2F%2Fteams.microsoft.com%2Fmeet%2F123456789012", "call me at 12345"])("nothing in %j", (text) => {
    expect(meetingLinkIn(text)).toBeNull();
  });
  it("names the personal Teams", () => {
    expect(noLinkText("https://teams.live.com/meet/9876543210123")).toContain("personal");
  });
});

describe("askedMeeting", () => {
  const link = "https://teams.microsoft.com/meet/1234567890123456?p=abc123";
  it("reads the link and the account of the fragment another page wrote", () => {
    const hash = `#${new URLSearchParams({ meeting: link, account: "Anna@Contoso.example" })}`;
    expect(askedMeeting(hash)).toEqual({ link, email: "anna@contoso.example" });
    expect(askedMeeting(`#meeting=${encodeURIComponent(link)}`)).toEqual({ link, email: "" });
  });
  it.each(["", "#", "#section", "#meeting=", "#meeting=https%3A%2F%2Fevil.example%2Fmeet%2F123456789012", "#account=a@b.example"])("asks nothing with %j", (hash) => {
    expect(askedMeeting(hash)).toBeNull();
  });
});
