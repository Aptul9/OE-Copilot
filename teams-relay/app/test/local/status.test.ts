import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { SlotStore } from "@/agent/store/slot-store";
import { inCallNow, mailOf, stateOf, StatusFile, type StatusInputs } from "@/local/status";
import { STATE, type AgentHealth } from "@/shared/slot-db/state";
import { tempDir } from "../helpers";

const NOW = 1_800_000_000_000;
const health = (h: Partial<AgentHealth> = {}, ago = 5): AgentHealth => ({ cdp: "ok", ts: NOW / 1000 - ago, teams: "ok", overall: "green", last_scan_ts: NOW / 1000 - ago, ...h });
const at = (o: Partial<StatusInputs> = {}) =>
  stateOf({ now: NOW, startedAt: NOW - 3_600_000, engine: "rust", health: health(), server: { problem: null }, signInRefused: "", tokenUntil: NOW / 1000 + 7200, signInFailing: false, engineDown: "", ...o });
const problem = (ago: number, refused = false) => ({ problem: { text: "fetch failed", since: NOW - ago, refused } });

describe("state of the relay", () => {
  it("is connected while Teams and the site answer", () => {
    expect(at()).toEqual({ state: "connected", detail: "Teams is connected" });
    expect(at({ server: null }).state).toBe("connected");
    // a hiccup of the site is not an outage
    expect(at({ server: problem(5_000) }).state).toBe("connected");
  });

  it("is connecting after a start, whatever the run before left", () => {
    expect(at({ startedAt: NOW - 1000 })).toEqual({ state: "connecting", detail: "Teams is loading" });
    expect(at({ health: null, startedAt: NOW - 1000 }).state).toBe("connecting");
    // its own first row, of the second it started in
    expect(at({ startedAt: NOW - 100, now: NOW + 500, health: health({}, 1) }).state).toBe("connected");
    expect(at({ health: health({ teams: "login" }) })).toEqual({ state: "connecting", detail: "Signing in to Teams" });
  });

  it("asks for a sign-in when Microsoft refused one, and says until when messages go on", () => {
    expect(at({ signInRefused: "login_required" })).toMatchObject({ state: "signin", detail: expect.stringMatching(/^Microsoft asks to sign in again: messages go on until \d/) });
    expect(at({ signInRefused: "login_required", tokenUntil: 0 }).detail).toBe("Microsoft asks to sign in again");
    expect(at({ engine: "browser", health: health({ teams: "login" }) }).state).toBe("signin");
  });

  it("is offline when the site, Teams or Microsoft do not answer", () => {
    expect(at({ server: problem(60_000) })).toEqual({ state: "offline", detail: "The site is not reachable" });
    expect(at({ health: health({ teams: "err", last_scan_ts: NOW / 1000 - 600 }) })).toEqual({ state: "offline", detail: "Teams is not reachable" });
    expect(at({ health: health({ teams: "login" }), signInFailing: true, tokenUntil: 0 }).state).toBe("offline");
  });

  it("failed when something here has to be fixed", () => {
    expect(at({ engineDown: "ENOENT" }).state).toBe("failed");
    expect(at({ server: problem(0, true) })).toEqual({ state: "failed", detail: "The site refused the token of this relay" });
    expect(at({ engine: "browser", health: health({ browser: "down", teams: "err" }) }).state).toBe("failed");
    expect(at({ health: health({}, 90) }).state).toBe("failed");
  });
});

describe("busy", () => {
  it("while a call rings, is placed or answered from the app, or is in progress", () => {
    const store = SlotStore.open(path.join(tempDir(), "relay.db"));
    const now = Date.now();
    expect(inCallNow(store)).toBe(false);
    store.setState(STATE.call, JSON.stringify({ caller: "Anna Rossi", since: now, seen: now, ringing: true }));
    expect(inCallNow(store)).toBe(true);
    // nobody saw it ring for a while: its agent stopped
    expect(inCallNow(store, now + 11_000)).toBe(false);
    store.setState(STATE.call, JSON.stringify({ caller: "Anna Rossi", since: now, seen: now, ringing: false }));
    const id = store.enqueue("answer", "Anna Rossi", "{}");
    expect(inCallNow(store)).toBe(true);
    store.finishCommand(id, "done");
    expect(inCallNow(store)).toBe(false);
    store.setState(STATE.inCall, JSON.stringify({ caller: "Anna Rossi", since: now, seen: now, active: true }));
    expect(inCallNow(store)).toBe(true);
    store.close();
  });
});

describe("mail", () => {
  it("has a state of its own", () => {
    expect(mailOf(null)).toBe("off");
    expect(mailOf({ refused: "", signedIn: true, serving: true })).toBe("ok");
    expect(mailOf({ refused: "login_required", signedIn: true, serving: true })).toBe("signin");
    expect(mailOf({ refused: "", signedIn: true, serving: false })).toBe("failed");
    expect(mailOf({ refused: "", signedIn: false, serving: false })).toBe("failed");
  });
});

describe("status.json", () => {
  const some = { state: "connected", detail: "Teams is connected", account: "me@contoso.example", busy: false, tokenUntil: null, mail: "ok" } as const;
  const iso = (ms: number) => new Date(ms).toISOString();

  it("is written whole at every change, and again within 30 s", () => {
    const file = path.join(tempDir(), "status.json");
    const s = new StatusFile(file, { engine: "rust" });
    const read = () => JSON.parse(fs.readFileSync(file, "utf8")) as Record<string, unknown>;
    s.write({ ...some, lastSync: null }, NOW);
    expect(read()).toEqual({ v: 1, ...some, engine: "rust", pid: process.pid, build: expect.any(String), at: iso(NOW), lastSync: null });
    s.write({ ...some, lastSync: null }, NOW + 1000);
    expect(read().at).toBe(iso(NOW));
    s.write({ ...some, state: "offline", lastSync: iso(NOW) }, NOW + 2000);
    expect(read()).toMatchObject({ state: "offline", at: iso(NOW + 2000), lastSync: iso(NOW) });
    s.write({ ...some, state: "offline", lastSync: iso(NOW + 21_000) }, NOW + 23_000);
    expect(read()).toMatchObject({ at: iso(NOW + 23_000), lastSync: iso(NOW + 21_000) });
    expect(fs.readdirSync(path.dirname(file))).toEqual(["status.json"]);
    s.remove();
    expect(fs.existsSync(file)).toBe(false);
  });
});
