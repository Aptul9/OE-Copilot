import fs from "node:fs";
import type { SlotStore } from "@/agent/store/slot-store";
import { CallState, InCall, inCallOf, parseState, ringingCall, STATE, type AgentHealth } from "@/shared/slot-db/state";
import type { LinkProblem } from "./server-link";

// STATE_DIR/status.json: what the relay is doing, for a program on this computer that shows it (the tray icon). Written
// whole at every change and again every HEARTBEAT_MS: a file older than a minute has no relay behind it any more.

export type RelayState = "connected" | "connecting" | "signin" | "offline" | "failed";

export type RelayStatus = {
  v: 1;
  state: RelayState;
  // short English, no secrets
  detail: string;
  account: string;
  // a call rings or is in progress: not the moment to restart the relay
  busy: boolean;
  engine: "rust" | "browser" | "node";
  pid: number;
  build: string;
  at: string;
  // when the server last took a sync, null without a server or before the first one
  lastSync: string | null;
  // when the Microsoft sign-in in use ends, null when the engine does not know (browser)
  tokenUntil: string | null;
  // the mailbox for the server (mail-link.ts), apart from the state above: ok, off (RELAY_MAIL=0 or no server), signin
  // (relay:login), failed (Outlook's sign-in or the server do not answer, or the server does not take it)
  mail: RelayMail;
};

export type RelayMail = "ok" | "off" | "signin" | "failed";

// the build of dist/relay.cjs (scripts/bundles.mjs)
export const BUILD = process.env.RELAY_BUILD || "dev";

const HEARTBEAT_MS = 20_000;
// a start, or Teams loading again, takes this long at most; a server that does not answer is offline sooner
const STARTING_S = 180;
const SERVER_GRACE_MS = 15_000;
const HEALTH_FRESH_S = 60;

export type StatusInputs = {
  now: number;
  startedAt: number;
  engine: RelayStatus["engine"];
  // the health row of relay.db, null when there is none
  health: AgentHealth | null;
  // null without a server joined
  server: { problem: LinkProblem | null } | null;
  // Rust engine: why Microsoft refused a new sign-in, when the one in use ends (Unix s, 0 without one), why the engine
  // does not stay up
  signInRefused: string;
  signInHint?: string;
  tokenUntil: number;
  // the network failed the last tries of a new sign-in
  signInFailing: boolean;
  engineDown: string;
};

export function stateOf(i: StatusInputs): { state: RelayState; detail: string } {
  const now = i.now / 1000;
  // a row of the run before this one says nothing; its time has whole seconds, those of the start included
  const h = i.health && i.health.ts >= Math.floor(i.startedAt / 1000) && now - i.health.ts < HEALTH_FRESH_S ? i.health : null;
  const starting = i.now - i.startedAt < STARTING_S * 1000;
  if (i.engineDown) return { state: "failed", detail: "The Teams engine does not start" };
  if (h?.browser === "down") return { state: "failed", detail: "The browser of the relay does not start" };
  if (i.server?.problem?.refused) return { state: "failed", detail: "The site refused the token of this relay" };
  if (i.signInRefused) {
    const left = i.tokenUntil > now ? `: messages go on until ${new Date(i.tokenUntil * 1000).toLocaleString("en-GB", { dateStyle: "short", timeStyle: "short" })}` : "";
    return { state: "signin", detail: `Microsoft asks to sign in again${left}` };
  }
  if (i.signInFailing && i.tokenUntil <= now) return { state: "offline", detail: "Microsoft sign-in is not reachable" };
  // the Rust engine without a token, or refused one: its relay is signing in again by itself
  if (h?.teams === "login") return i.engine === "browser" ? { state: "signin", detail: i.signInHint ?? "Teams asks to sign in, in the relay window" } : { state: "connecting", detail: "Signing in to Teams" };
  const p = i.server?.problem;
  if (p && i.now - p.since > SERVER_GRACE_MS) return { state: "offline", detail: "The site is not reachable" };
  if (h?.teams === "ok") return { state: "connected", detail: "Teams is connected" };
  if (starting || (h && now - (h.last_scan_ts ?? 0) < STARTING_S)) return { state: "connecting", detail: "Teams is loading" };
  return h ? { state: "offline", detail: "Teams is not reachable" } : { state: "failed", detail: "The Teams engine does not answer" };
}

// A call of the account rings, is being placed or answered from the app, or is in progress
export function inCallNow(store: Pick<SlotStore, "getState" | "callAsked">, now = Date.now()): boolean {
  return !!ringingCall(parseState(CallState, store.getState(STATE.call)), now) || !!inCallOf(parseState(InCall, store.getState(STATE.inCall)), now) || store.callAsked();
}

export const mailOf = (m: { refused: string; signedIn: boolean; serving: boolean } | null): RelayMail =>
  !m ? "off" : m.refused ? "signin" : m.signedIn && m.serving ? "ok" : "failed";

export class StatusFile {
  private written = "";
  private writtenAt = 0;

  constructor(
    private readonly file: string,
    private readonly fixed: Pick<RelayStatus, "engine">,
  ) {}

  write(s: Pick<RelayStatus, "state" | "detail" | "account" | "busy" | "lastSync" | "tokenUntil" | "mail">, now = Date.now()) {
    const { lastSync, ...rest } = s;
    // a sync every few seconds is no change
    const what = JSON.stringify([rest, !!lastSync]);
    if (what === this.written && now - this.writtenAt < HEARTBEAT_MS) return;
    const status: RelayStatus = { v: 1, ...rest, ...this.fixed, pid: process.pid, build: BUILD, at: new Date(now).toISOString(), lastSync };
    try {
      fs.writeFileSync(`${this.file}.new`, JSON.stringify(status));
      fs.renameSync(`${this.file}.new`, this.file);
      this.written = what;
      this.writtenAt = now;
    } catch {
      // held for a moment by who reads it: the next look, a second later, writes it
    }
  }

  // The relay stops: nothing to say any more
  remove() {
    fs.rmSync(this.file, { force: true });
  }
}
