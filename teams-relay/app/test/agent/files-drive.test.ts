// The upload of a file to OneDrive and its sharing (src/agent/files/drive.ts, share.ts): the cases of webapp-rs
// (src/agent/files/drive.rs, share.rs) that keep a send safe.
import { createHash } from "node:crypto";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { cleanName, Made, numbered, upload } from "@/agent/files/drive";
import { FileFail } from "@/agent/files/fail";
import { currentRecipients, linkFor, recipientsOf } from "@/agent/files/share";
import { FakeMicrosoft, graphToken, ME, OTHER, type Seen } from "../fake-microsoft";

const UNIT = 327_680;
const PACE = { chunk: UNIT, backoff: [0, 0, 0] };
const THIRD = "a0a0a0a0-0000-4000-8000-000000000002";
const json = (status: number, v: unknown = {}) => new Response(JSON.stringify(v), { status });
const next = (n: number) => json(200, { nextExpectedRanges: [`${n}-`] });
const bytes = (n: number) => Buffer.from(Array.from({ length: n }, (_, i) => (i * 31) % 251));
const source = (b: Buffer) => ({ size: b.length, read: async (at: number, length: number) => b.subarray(at, at + length) });

let ms: FakeMicrosoft;
beforeEach(() => {
  ms = new FakeMicrosoft();
  ms.folder = true;
  vi.stubGlobal("fetch", ms.fetch);
});

const work = (ms = 60_000) => ({ until: Date.now() + ms, signal: new AbortController().signal });
async function up(data: Buffer, name = "a.bin", w = work()) {
  const made = new Made();
  const why = await upload(w, graphToken(), name, source(data), made, PACE).then(
    () => null,
    (e: unknown) => (e instanceof FileFail ? `${e.reason} ${e.detail}` : String(e)),
  );
  return { why, made };
}
// answers the nth request to the upload address, from 0
const onSession = (f: (s: Seen, i: number) => Response | Error | null) => {
  let i = 0;
  ms.hook = (s) => (["range", "status"].includes(s.kind) ? f(s, i++) : null);
};
const count = (kind: string) => ms.kinds().filter((k) => k === kind).length;

describe("names", () => {
  it("become ones OneDrive takes, with their extension, within 255 units and never cut in a character", () => {
    const cases: [string, string][] = [
      ["a.pdf", "a.pdf"], [' a<b>:"c".pdf. ', "a_b___c_.pdf"], ["a\u202Efdp.exe", "a_fdp.exe"], ["...", "file"], ["CON.txt", "_CON.txt"], ["com1", "_com1"],
      ["desktop.ini", "_desktop.ini"], ["~$a.docx", "__a.docx"], ["x_vti_y", "x_vti-y"], ["con sole.txt", "con sole.txt"],
    ];
    for (const [name, want] of cases) expect(cleanName(name), name).toBe(want);
    const long = cleanName(`x${"\u{1F600}".repeat(200)}.pdf`);
    expect([long.length <= 255, long.endsWith(".pdf"), long.isWellFormed()]).toEqual([true, true, true]);
    expect([numbered("a.pdf", 0), numbered("a.pdf", 2), numbered("noext", 1)]).toEqual(["a.pdf", "a 2.pdf", "noext 1"]);
    expect(numbered(`${"a".repeat(251)}.pdf`, 12)).toHaveLength(255);
  });
});

describe("an upload", () => {
  it("goes in ranges, in order, without the token, and keeps what Graph answers", async () => {
    const data = bytes(1_000_000);
    const { why, made } = await up(data);
    expect(why).toBeNull();
    const puts = ms.seen.filter((s) => s.kind === "range");
    expect(puts.map((s) => s.range)).toEqual(["bytes 0-327679/1000000", "bytes 327680-655359/1000000", "bytes 655360-983039/1000000", "bytes 983040-999999/1000000"]);
    expect(puts.some((s) => s.authorized)).toBe(false);
    expect(ms.items[0].sha256).toBe(createHash("sha256").update(data).digest("hex"));
    expect(made.items).toMatchObject([{ itemId: ms.items[0].id, name: "a.bin", size: 1_000_000 }]);
    expect(made.open.size).toBe(0);
    expect(ms.seen.find((s) => s.kind === "session")!.json).toEqual({ item: { "@microsoft.graph.conflictBehavior": "fail" } });
  });

  it("takes the first free number, never the place of another file", async () => {
    ms.items = ["a.pdf", "a 1.pdf"].map((name) => ({ id: name, name, size: 1, sha256: "" }));
    expect((await up(bytes(10), "a.pdf")).why).toBeNull();
    expect(ms.items.at(-1)!.name).toBe("a 2.pdf");
    ms.hook = (s) => (s.kind === "probe" ? json(200) : null);
    ms.seen = [];
    expect((await up(bytes(10), "a.pdf")).why).toBe("upload names");
    expect(ms.kinds()).toEqual(Array(50).fill("probe"));
  });

  it("goes on from what the session has after a range that got no answer", async () => {
    onSession((s, i) => (i === 1 ? new Error("reset") : null));
    expect((await up(bytes(1_000_000))).why).toBeNull();
    expect([count("status"), count("session")]).toEqual([1, 1]);
  });

  it("ends after four failures in a row and cancels its session", async () => {
    onSession((s) => (s.kind === "status" ? next(0) : new Error("reset")));
    const { why, made } = await up(bytes(1_000_000));
    expect([why, count("range"), ms.kinds().at(-1), made.open.size]).toEqual(["upload range", 4, "cancel", 0]);
  });

  it("starts again once when the session is gone, never when its last range may have been taken", async () => {
    onSession((_, i) => (i === 0 ? json(404) : null));
    expect((await up(bytes(10))).why).toBeNull();
    expect(count("session")).toBe(2);
    // the last of three ranges gets no clear answer, then the session is gone or the name is taken
    for (const lost of [new Error("reset"), json(503), json(416)]) {
      for (const after of [404, 409]) {
        ms.seen = [];
        onSession((s, i) => (i === 2 ? lost : i === 3 ? next(2 * UNIT) : i > 3 ? json(after) : null));
        const { why, made } = await up(bytes(700_000));
        expect([why, count("session"), count("cancel"), made.items, made.open.size], `${after}`).toEqual(["upload last-range", 1, 0, [], 0]);
      }
    }
  });

  it("keeps an item it cannot check for the cleanup, which deletes only that and cancels what is open", async () => {
    ms.items = [{ id: "NOT-MINE", name: "other.bin", size: 1, sha256: "" }];
    onSession((s) => (s.kind === "range" ? json(201, { id: "HALF", size: 9 }) : null));
    const { why, made } = await up(bytes(10));
    expect([why, made.items.map((i) => i.itemId)]).toEqual(["upload item", ["HALF"]]);
    made.open.add("https://upload.example.test/s/left");
    ms.seen = [];
    expect(await made.undo(work(), graphToken())).toEqual({ items: 0, sessions: 0 });
    expect(ms.seen.map((s) => [s.method, s.url, s.authorized])).toEqual([
      ["DELETE", "https://graph.microsoft.com/v1.0/me/drive/items/HALF", true],
      ["DELETE", "https://upload.example.test/s/left", false],
    ]);
    expect(ms.items).toHaveLength(1);
  });

  it("never sends a byte to an address that is not https, nor starts past its end", async () => {
    ms.hook = (s) => (s.kind === "session" ? json(200, { uploadUrl: "http://upload.example.test/s/1" }) : null);
    expect((await up(bytes(10))).why).toBe("upload session");
    expect(count("range")).toBe(0);
    ms.seen = [];
    expect((await up(bytes(10), "a.bin", work(-1))).why).toBe("upload deadline");
    expect(ms.seen).toEqual([]);
    expect((await up(Buffer.alloc(0))).why).toBe("empty empty");
  });
});

const refusal = async (f: () => unknown) => {
  try {
    await f();
  } catch (e) {
    return e instanceof FileFail ? `${e.reason} ${e.detail}` : String(e);
  }
  return "passed";
};

describe("the people of a chat", () => {
  const mri = (...ids: string[]) => ids.map((i) => `8:orgid:${i}`);
  it("are everyone but oneself, or a refusal when the list does not name them all", async () => {
    expect(recipientsOf("c", mri(THIRD, ME.toUpperCase(), OTHER, OTHER.toUpperCase()), ME)).toEqual([OTHER, THIRD]);
    expect(recipientsOf("48:notes", ["8:live:x"], ME)).toEqual([]);
    const cases: [string, string[]][] = [
      ["recipients self", mri(OTHER)], ["recipients count", mri(ME)], ["recipients member", [...mri(ME), "8:live:x"]], ["recipients member", [...mri(ME), "4:+391234567890"]],
      ["recipients count", mri(ME, ...Array.from({ length: 51 }, (_, i) => `00000000-0000-4000-8000-${String(i).padStart(12, "0")}`))],
    ];
    for (const [want, members] of cases) expect(await refusal(() => recipientsOf("c", members, ME)), want).toBe(want);
    const chat = (o: object) => async () => [{ id: "c", members: mri(ME, OTHER).map((m) => ({ mri: m })), ...o }];
    expect(await currentRecipients(chat({}), "c", ME)).toEqual([OTHER]);
    expect(await refusal(() => currentRecipients(chat({ membershipSummary: { totalMemberCount: 3 } }), "c", ME))).toBe("recipients partial");
    expect(await refusal(() => currentRecipients(chat({ membershipSummary: null }), "c", ME))).toBe("recipients partial");
    expect(await refusal(() => currentRecipients(chat({}), "another", ME))).toBe("recipients chat");
    expect(await refusal(() => currentRecipients(async () => Promise.reject(new Error("HTTP 500")), "c", ME))).toBe("recipients chat-list");
  });
});

describe("the link of a file", () => {
  const LINK = "https://contoso-my.sharepoint.example.test/:b:/g/personal/x/I";
  const item = { driveId: "b!D", itemId: "I", name: "a", webUrl: "https://x.test/a", webDavUrl: "", etagGuid: "g", size: 1 };
  const user = (id: string) => ({ user: { id } });
  const ours = (o: object = {}) => ({ id: "PERM", roles: ["read"], link: { type: "view", scope: "users", webUrl: LINK }, grantedToIdentitiesV2: [user(OTHER), user(THIRD)], ...o });
  const owner = { id: "OWNER", roles: ["owner"] };
  const link = () => refusal(() => linkFor(work(), graphToken(), item, [OTHER, THIRD]));

  it("is a view link for exactly those people, read back", async () => {
    expect(await linkFor(work(), graphToken(), item, [THIRD, OTHER])).toBe(LINK);
    expect(ms.seen.map((s) => [s.kind, s.json])).toEqual([
      ["createLink", { type: "view", scope: "users" }],
      ["grant", { recipients: [{ objectId: OTHER }, { objectId: THIRD }], roles: ["read"] }],
      ["permissions", null],
    ]);
    expect(ms.seen[0].url).toBe("https://graph.microsoft.com/v1.0/drives/b!D/items/I/createLink");
  });

  it("is never one of another scope or type", async () => {
    for (const [scope, type, why] of [["anonymous", "view", "scope"], ["organization", "view", "scope"], ["users", "edit", "type"]]) {
      ms.seen = [];
      ms.hook = (s) => (s.kind === "createLink" ? json(200, { id: "P", link: { scope, type, webUrl: LINK } }) : null);
      expect([await link(), ms.kinds()]).toEqual([`share-denied ${why}`, ["createLink"]]);
    }
  });

  it("is refused when the permissions of the item show anything but it, those people and the owner", async () => {
    const foreign = (scope: string) => ({ id: "P2", roles: ["read"], link: { type: "view", scope, webUrl: `${LINK}2` } });
    const cases: [string, unknown[]][] = [
      ["passed", [owner, ours()]],
      ["recipients missing", [owner, ours({ grantedToIdentitiesV2: [user(OTHER)] })]],
      ["share-denied extra", [owner, ours({ grantedToIdentitiesV2: [user(OTHER), user(THIRD), user(ME)] })]],
      ["share-denied duplicate", [owner, ours({ grantedToIdentitiesV2: [user(OTHER), user(OTHER.toUpperCase())] })]],
      ["share-denied identity", [owner, ours({ grantedToIdentitiesV2: [user(OTHER), { group: { id: THIRD } }] })]],
      ["share-denied identity", [owner, ours({ grantedToIdentitiesV2: [{ ...user(OTHER), group: { id: THIRD } }] })]],
      ["share-denied identities", [owner, ours({ grantedToIdentitiesV2: undefined })]],
      ["share-denied scope", [owner, ours(), foreign("organization")]],
      ["share-denied link", [owner, ours(), foreign("users")]],
      ["share-denied link", [owner, ours(), ours()]],
      ["share-denied link", [owner]],
      ["share-denied inherited", [owner, ours({ inheritedFrom: { id: "F" } })]],
      ["share-denied type", [owner, ours({ roles: ["write"] })]],
      ["share-denied permission", [owner, ours(), { id: "P3", roles: ["read"], grantedToV2: user(ME) }]],
    ];
    for (const [want, value] of cases) {
      ms.hook = (s) => (s.kind === "permissions" ? json(200, { value }) : null);
      expect(await link(), JSON.stringify(value)).toBe(want);
    }
    ms.hook = (s) => (s.kind === "permissions" ? json(200, { value: [owner, ours()], "@odata.nextLink": "x" }) : null);
    expect(await link()).toBe("share-denied partial");
    ms.hook = (s) => (s.kind === "grant" ? json(403) : null);
    expect(await link()).toBe("share-denied status 403");
  });
});
