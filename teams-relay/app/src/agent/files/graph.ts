import { setTimeout as wait } from "node:timers/promises";

// The requests of a file send to Microsoft Graph and to the upload addresses it gives. Nothing here logs, and what fails
// holds no address.

export const GRAPH_API = "https://graph.microsoft.com/v1.0";

// What every request of a send ends by: until (ms), and the stop of the relay
export type Work = { until: number; signal: AbortSignal };

// A request that got no answer in its time
export class Miss extends Error {
  constructor(readonly why: "deadline" | "network") {
    super(why);
  }
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- the answers of Graph, checked field by field where they are read
export type Json = any;
export type Answer = { status: number; ok: boolean; headers: Headers; json: Json };

export type Ask = { method: string; url: string; token?: string; json?: unknown; body?: Buffer; headers?: Record<string, string>; ms: number };

export const left = (w: Work) => w.until - Date.now();

// One request that ends by `ms`, the end of the send or the stop of the relay, whichever is first. Only one with a token
// carries Authorization. A redirect is an answer like any other. json: {} for a body that is none.
export async function ask(w: Work, a: Ask): Promise<Answer> {
  w.signal.throwIfAborted();
  if (left(w) <= 0) throw new Miss("deadline");
  try {
    const r = await fetch(a.url, {
      method: a.method,
      headers: { ...a.headers, ...(a.json !== undefined && { "Content-Type": "application/json" }), ...(a.token && { Authorization: `Bearer ${a.token}` }) },
      body: a.json !== undefined ? JSON.stringify(a.json) : (a.body as BodyInit | undefined),
      redirect: "manual",
      signal: AbortSignal.any([w.signal, AbortSignal.timeout(Math.max(1, Math.min(a.ms, left(w))))]),
    });
    const text = await r.text();
    let json: Json = {};
    try {
      json = JSON.parse(text) ?? {};
    } catch {
      // no JSON: every field is missing
    }
    return { status: r.status, ok: r.ok, headers: r.headers, json };
  } catch {
    w.signal.throwIfAborted();
    throw new Miss(left(w) <= 0 ? "deadline" : "network");
  }
}

// Ends with the relay; false when the send would be over first
export async function pause(w: Work, ms: number): Promise<boolean> {
  if (ms >= left(w)) return false;
  if (ms > 0) await wait(ms, undefined, { signal: w.signal });
  return true;
}

const MAX_AFTER_MS = 30_000;

// The wait a 429 or a 503 asks for, 0 for none
export function retryAfter(r: { status: number; headers: Headers }): number {
  const after = r.status === 429 || r.status === 503 ? r.headers.get("retry-after") : null;
  return after && /^\d+$/.test(after.trim()) ? Math.min(MAX_AFTER_MS, Number(after) * 1000) : 0;
}

export const passing = (status: number) => status === 429 || (status >= 500 && status < 600);

const GUID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

// A GUID in any case as lower case; anything else is none
export const guid = (v: unknown): string | null => (typeof v === "string" && GUID.test(v) ? v.toLowerCase() : null);

// An absolute https address with a host and no credentials
export function isHttps(v: unknown): v is string {
  const u = typeof v === "string" ? URL.parse(v) : null;
  return !!u && u.protocol === "https:" && !!u.hostname && !u.username && !u.password;
}

// A path segment
export const enc = (s: string) => encodeURIComponent(s).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
