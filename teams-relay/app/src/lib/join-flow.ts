// The steps of a join from the tap: the sound, the request, the follow-up of the command and what to tell when it fails.
// The effects are given, so that the page and the tests run the same flow.

import { errorText, reasonText } from "@/lib/client";
import type { Placing } from "@/lib/meeting";

export type JoinEffects = {
  // the sound of the meeting, from the tap, before the first request; false where the browser cannot play it
  startSound(acc: number): boolean;
  stopSound(acc: number): void;
  post(path: string, body: unknown, acc: number): Promise<{ id: number }>;
  // the command until the agent confirms it or gives up
  follow(id: number, acc: number): Promise<{ status: string; result: unknown }>;
  toast(kind: "info" | "error", title: string, description?: string): void;
  // the banner of the join on its way; `from` set: clear it only while it is still that one
  setPlacing(next: Placing | null, from?: Placing): void;
};

// A join the web app queued whose call the event stream does not show gives its banner up after this long
const PLACING_FOR_MS = 10_000;

async function join(fx: JoinEffects, acc: number, name: string, entry: "chat" | "link", path: string, body: unknown): Promise<boolean> {
  if (!fx.startSound(acc)) {
    fx.toast("info", "No meeting sound in this browser", "Open the app in a recent Chrome, Edge or Safari to hear the meeting.");
    return false;
  }
  const mine: Placing = { acc, name, join: true };
  fx.setPlacing(mine);
  const failed = (description: string) => {
    fx.setPlacing(null, mine);
    fx.stopSound(acc);
    fx.toast("error", "Meeting not joined", description);
    return false;
  };
  let id: number;
  try {
    ({ id } = await fx.post(path, body, acc));
  } catch (e) {
    return failed(errorText(e, "The server could not be reached"));
  }
  const r = await fx.follow(id, acc);
  if (r.status !== "done") return failed(reasonText(r.result, entry));
  // joined: the event stream brings the call in progress within a look, and the banner of the call takes over
  setTimeout(() => fx.setPlacing(null, mine), PLACING_FOR_MS);
  return true;
}

// Join the meeting of the chat as the web app observed it (obs), from the account acc
export function joinChat(fx: JoinEffects, acc: number, name: string, obs: string): Promise<boolean> {
  return join(fx, acc, name, "chat", "/api/call/join", { name, obs });
}

// Join the meeting of a pasted link: the link is in the body of the one request and nowhere else
export function joinLink(fx: JoinEffects, acc: number, link: string): Promise<boolean> {
  return join(fx, acc, "Teams meeting", "link", "/api/call/join-link", { link });
}
