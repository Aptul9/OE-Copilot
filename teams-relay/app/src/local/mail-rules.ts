// What the server may ask of the mail of this relay (mail-link.ts), checked here whatever the server checked: mail of
// the signed-in mailbox (me/...) read and written, its calendars read only, and the ranges of an upload opened here.
// The same rules as the server (webapp-rs, src/mailhub.rs), both tested on webapp-rs/src/mail-rules.json.

export const OUTLOOK = "https://outlook.office.com";
const API = "/api/v2.0/";
export const MAX_BODY = 16 * 1024 * 1024;
const MAX_PATH = 8192;

const READ = new Set(["mailfolders", "messages", "calendars", "calendar", "calendarview", "events"]);
const UPLOAD = /^upload\/([\w-]{22})$/;

export type MailRequest = { id: number; method: string; url: string; upload: string; headers: Record<string, string>; body?: string | Buffer };

export const uploadRef = (path: string) => UPLOAD.exec(path)?.[1] ?? "";

function plain(segment: string): boolean {
  let d: string;
  try {
    d = decodeURIComponent(segment);
  } catch {
    return false;
  }
  return !!d && !/[\x00-\x1f\x7f-\x9f\\?#]/.test(d) && d.split("/").every((x) => x !== "." && x !== "..");
}

export function allowed(method: string, path: string): boolean {
  if (path.length > MAX_PATH || !/^[\x21-\x7e]+$/.test(path) || /[\\#]/.test(path)) return false;
  if (uploadRef(path)) return method === "PUT" || method === "DELETE";
  const segments = path.split("?")[0].replace(/\/$/, "").split("/");
  if (segments.length < 2 || segments[0].toLowerCase() !== "me" || !segments.every(plain)) return false;
  const what = segments[1].split("(")[0].toLowerCase();
  if (method === "GET") return READ.has(what);
  if (method === "POST") return what === "messages" || (what === "sendmail" && segments.length === 2);
  return (method === "PATCH" || method === "DELETE") && what === "messages";
}

// The request of a message of the server, null for one this relay does not run
export function readRequest(m: Record<string, unknown>): MailRequest | null {
  const { id, method, path } = m;
  if (!Number.isInteger(id) || typeof method !== "string" || typeof path !== "string" || !allowed(method, path)) return null;
  const upload = uploadRef(path);
  const headers: Record<string, string> = {};
  if (m.headers !== undefined && (typeof m.headers !== "object" || m.headers === null)) return null;
  for (const [k, v] of Object.entries(m.headers ?? {})) {
    if (typeof v !== "string" || !/^[\x20-\x7e]{0,200}$/.test(v)) return null;
    if (!(upload ? k === "content-range" && /^bytes \d{1,12}-\d{1,12}\/\d{1,12}$/.test(v) : k === "prefer")) return null;
    headers[k] = v;
  }
  const { body, bytes } = m;
  if ((body !== undefined && (typeof body !== "string" || upload)) || (bytes !== undefined && (typeof bytes !== "string" || !upload))) return null;
  if (((body ?? bytes ?? "") as string).length > MAX_BODY) return null;
  let url = "";
  if (!upload) {
    // the address is fixed here, and the URL parser must not have made another path of the one checked
    const u = new URL(`${OUTLOOK}${API}${path}`);
    if (u.origin !== OUTLOOK || u.pathname !== `${API}${path.split("?")[0]}` || u.username || u.password || u.hash) return null;
    url = u.href;
  }
  return { id: id as number, method, url, upload, headers, body: typeof bytes === "string" ? Buffer.from(bytes, "base64") : (body as string | undefined) };
}
