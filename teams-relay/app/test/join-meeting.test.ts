// The two controls that start a join, closed as they first show, and the words for a join that did not start.
import fs from "node:fs";
import path from "node:path";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { JoinLink } from "@/components/JoinLink";
import { JoinMeeting } from "@/components/JoinMeeting";
import { reasonText } from "@/lib/client";
import { JOIN_REASONS } from "@/shared/slot-db/commands";

type Phone = Record<string, string | { chat: string; link: string }>;
const replies = JSON.parse(fs.readFileSync(path.join(__dirname, "../webapp-rs/src/routes/meeting-replies.json"), "utf8")) as { reason_texts_phone_side: Phone };
const phone = replies.reason_texts_phone_side;

describe("the Join controls", () => {
  it("puts a button named after the chat in the header of a meeting chat, with its confirmation closed", () => {
    const html = renderToStaticMarkup(createElement(JoinMeeting, { chat: "Weekly sync", onJoin: () => undefined }));
    expect(html).toContain('aria-label="Join Weekly sync"');
    expect(html).toContain("<button");
    expect(html).not.toContain("Audio only");
    expect(html).not.toContain("alertdialog");
  });

  it("puts a Join a meeting button in the sidebar header, with its dialog closed", () => {
    const html = renderToStaticMarkup(createElement(JoinLink, { acc: 2, accountName: "Contoso Srl", onJoin: async () => true }));
    expect(html).toContain('aria-label="Join a meeting"');
    expect(html).toContain("<button");
    expect(html).not.toContain("Paste a Teams link");
    expect(html).not.toContain("Audio only");
  });

  it("has a text for every reason a join may fail with, by the entry that was used, and the old default for any other", () => {
    expect(JOIN_REASONS.length).toBe(8);
    const words = Object.keys(phone).filter((k) => k !== "note");
    expect([...words].sort()).toEqual([...JOIN_REASONS].sort());
    for (const reason of JOIN_REASONS) {
      const want = phone[reason];
      for (const entry of ["chat", "link"] as const) {
        expect(reasonText({ reason }, entry), `${reason} by ${entry}`).toBe(typeof want === "string" ? want : want[entry]);
      }
    }
    expect(reasonText({ reason: "expired" }, "chat")).toBe("The meeting check expired: open the chat again.");
    expect(reasonText({ reason: "expired" }, "link")).toBe("The link was not used in time: paste it again.");
    for (const none of [null, {}, { reason: "other" }, { reason: "expired-ish" }, "busy"]) {
      expect(reasonText(none, "chat")).toBe("Teams did not get to it in time.");
      expect(reasonText(none, "link")).toBe("Teams did not get to it in time.");
    }
    // a call reason keeps its text, and a join reason has its own
    expect(reasonText({ reason: "not-one" })).toBe("Only a 1:1 chat can be called.");
    expect(reasonText({ reason: "unsupported" })).toBe("This account cannot join meetings.");
  });
});
