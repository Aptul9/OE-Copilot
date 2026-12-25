// A fake Microsoft for run.mjs: Outlook REST and the token endpoint on http (http://127.0.0.1:<port>/<host>/<path>, as the
// test builds of the agent and of the MCP and preload.cjs rewrite them), the sign-in page on https behind an http proxy
// for the hidden browser of the relay. Nothing leaves this computer: the proxy opens that one host only.
//   node microsoft.mjs <port> <cert.pem> <key.pem>
import fs from "node:fs";
import http from "node:http";
import https from "node:https";
import net from "node:net";

const port = Number(process.argv[2]);
const LOGIN = "login.microsoftonline.com";
const API = "/outlook.office.com/api/v2.0/";
const b64 = (o) => Buffer.from(JSON.stringify(o)).toString("base64url");
const now = () => Math.floor(Date.now() / 1000);

let serial = 0;
const log = [];
const boxes = new Map();
const box = (upn) => boxes.get(upn) ?? boxes.set(upn, { mails: [], generation: 0, refreshable: true }).get(upn);
const uploads = new Map();

// the credentials of the mailbox of the relay read SECRET..., those of the mailbox of the server SERVER...
const mark = (upn) => (upn.startsWith("server") ? "SERVER" : "SECRET");
const access = (upn) =>
  `eyJhbGciOiJub25lIn0.${b64({ upn, tid: "11111111-2222-3333-4444-555555555555", aud: "https://outlook.office.com", scp: "Calendars.ReadWrite Mail.ReadWrite Mail.Send", exp: now() + 3600, g: box(upn).generation, n: ++serial })}.${mark(upn)}SIG`;
const tokens = (upn) => ({ access_token: access(upn), refresh_token: `${mark(upn)}RT.${upn}.${++serial}`, refresh_token_expires_in: 86400, expires_in: 3600, id_token: `h.${b64({ tid: "11111111-2222-3333-4444-555555555555", preferred_username: upn })}.s` });

function mail(upn, folder, o) {
  const id = `M${++serial}`;
  const m = {
    Id: id, InternetMessageId: `<${id}@e2e>`, Subject: "", From: { EmailAddress: { Name: "Sender", Address: "sender@x.example" } }, ToRecipients: [], CcRecipients: [], BccRecipients: [],
    ReceivedDateTime: new Date().toISOString(), SentDateTime: new Date().toISOString(), ConversationId: `C${id}`, IsRead: false, IsDraft: false, HasAttachments: false,
    Body: { ContentType: "Text", Content: "" }, ...o, folder, files: [],
  };
  m.UniqueBody = m.Body;
  box(upn).mails.push(m);
  return m;
}
const shown = ({ folder: _f, files, ...m }) => ({ ...m, UniqueBody: m.Body, HasAttachments: files.length > 0 });

function outlook(req, path, query, upn, body) {
  const b = box(upn);
  const base = `http://127.0.0.1:${port}${API}`;
  const json = body.length ? JSON.parse(body.toString("utf8")) : {};
  const list = (all) => {
    const top = Number(query.get("$top") ?? 10);
    const skip = Number(query.get("$skip") ?? 0);
    const f = query.get("$filter") ?? "";
    const since = /ReceivedDateTime ge (\S+)/.exec(f)?.[1];
    const mid = /InternetMessageId eq '([^']+)'/.exec(f)?.[1];
    const q = query.get("$search")?.replaceAll('"', "").toLowerCase();
    const hit = all
      .filter((m) => (!since || Date.parse(m.ReceivedDateTime) >= Date.parse(since)) && (!mid || m.InternetMessageId === mid) && (!/IsRead eq false/.test(f) || !m.IsRead) && (!q || `${m.Subject} ${m.Body.Content}`.toLowerCase().includes(q)))
      .reverse();
    const next = new URLSearchParams(query);
    next.set("$skip", String(skip + top));
    return [200, { value: hit.slice(skip, skip + top).map(shown), ...(hit.length > skip + top && { "@odata.nextLink": `${base}${path}?${next}` }) }];
  };
  const p = path.split("/").map(decodeURIComponent);
  const lower = p.map((x) => x.toLowerCase());
  if (lower[1] === "mailfolders") {
    const folders = ["Inbox", "SentItems", "Drafts"].map((n) => ({ Id: n, DisplayName: n, TotalItemCount: b.mails.filter((m) => m.folder === n).length, UnreadItemCount: b.mails.filter((m) => m.folder === n && !m.IsRead).length, ChildFolderCount: 0 }));
    if (p.length === 2) return [200, { value: folders }];
    if (p.length === 3) return [200, folders.find((f) => f.Id.toLowerCase() === lower[2])];
    return list(b.mails.filter((m) => m.folder.toLowerCase() === lower[2]));
  }
  if (lower[1] === "calendars" && p.length === 2) return [200, { value: [{ Id: "K1", Name: "Calendar", IsDefaultCalendar: true }] }];
  if (lower.at(-1) === "calendarview") {
    // the agent asks a day more on each side, in UTC
    const day = query.get("startDateTime").slice(0, 10);
    const at = new Date(Date.parse(day) + 2 * 86_400_000).toISOString().slice(0, 10);
    return [200, { value: [{ Id: `E-${upn}`, Subject: `Meeting of ${upn}`, Start: { DateTime: `${at}T10:00:00.0000000`, TimeZone: "Europe/Rome" }, End: { DateTime: `${at}T11:00:00.0000000`, TimeZone: "Europe/Rome" }, IsAllDay: false, IsCancelled: false, ShowAs: "Busy" }] }];
  }
  if (lower[1] !== "messages") return [404, { error: { code: "NoSuchPath", message: "no such path" } }];
  if (p.length === 2) return req.method === "GET" ? list(b.mails) : [201, shown(mail(upn, "Drafts", { ...json, IsDraft: true }))];
  const m = b.mails.find((x) => x.Id === p[2]);
  if (!m) return [404, { error: { code: "ErrorItemNotFound", message: "The specified object was not found" } }];
  if (p.length === 3) {
    if (req.method === "DELETE") return b.mails.splice(b.mails.indexOf(m), 1), [204];
    if (req.method === "PATCH") Object.assign(m, json);
    return [200, shown(m)];
  }
  if (lower[3] === "send") return Object.assign(m, { folder: "SentItems", IsDraft: false, SentDateTime: new Date().toISOString() }), [202];
  if (lower[3] === "attachments" && lower[4] === "createuploadsession") {
    const id = `U${++serial}`;
    uploads.set(id, { m, name: json.AttachmentItem.Name, bytes: [] });
    // to the relay as Outlook gives it, to the broker's mailbox on the address of the test build
    const at = req.headers["x-e2e-relay"] ? "https://outlook.office.com/api/v2.0/" : base;
    return [201, { UploadUrl: `${at}upload/${id}?authtoken=SECRETUPLOAD`, NextExpectedRanges: ["0-"] }];
  }
  if (lower[3] === "attachments") {
    if (req.method === "POST") return m.files.push({ Id: `F${++serial}`, Name: json.Name, ContentType: json.ContentType ?? "", ContentBytes: json.ContentBytes }), [201, {}];
    if (p.length === 5) return [200, m.files.find((f) => f.Id === p[4])];
    return [200, { value: m.files.map(({ ContentBytes, ...f }) => ({ ...f, Size: Buffer.byteLength(ContentBytes, "base64") })) }];
  }
  return [404, {}];
}

function control(what, o) {
  if (what === "log") return log.splice(0);
  if (what === "mail") return shown(mail(o.upn, "Inbox", { Subject: o.subject, Body: { ContentType: "Text", Content: o.text }, ...(o.at && { ReceivedDateTime: o.at }), ToRecipients: [{ EmailAddress: { Address: o.upn } }] })).Id;
  if (what === "file") return box(o.upn).mails.find((m) => m.Id === o.id).files.push({ Id: `F${++serial}`, Name: o.name, ContentType: "application/octet-stream", ContentBytes: Buffer.alloc(o.size, "z").toString("base64") });
  // the access tokens given so far stop working; with `refresh`, the refresh tokens too
  if (what === "revoke") return (box(o.upn).generation++, (box(o.upn).refreshable = !o.refresh), true);
  if (what === "box") return box(o.upn).mails.map((m) => ({ id: m.Id, folder: m.folder, subject: m.Subject, files: m.files.map((f) => [f.Name, Buffer.byteLength(f.ContentBytes, "base64")]) }));
}

const plain = http.createServer(async (req, res) => {
  const parts = [];
  for await (const c of req) parts.push(c);
  const body = Buffer.concat(parts);
  const url = new URL(req.url, `http://127.0.0.1:${port}`);
  const say = (status, v) => (res.writeHead(status, { "content-type": "application/json", "set-cookie": "SECRETCOOKIE=1" }), res.end(v === undefined ? undefined : JSON.stringify(v)));
  if (url.pathname === "/") return say(200, {});
  if (url.pathname.startsWith("/control/")) return say(200, control(url.pathname.slice(9), body.length ? JSON.parse(body) : {}) ?? null);
  const via = req.headers["x-e2e-relay"] ? "relay" : "server";
  if (url.pathname.startsWith(`/${LOGIN}/`)) {
    const b = new URLSearchParams(body.toString());
    const upn = (b.get("refresh_token") ?? b.get("code") ?? "").replace(/^SE(CRET|RVER)(RT|CODE)\./, "").replace(/\.\d+$/, "");
    log.push({ via, host: LOGIN, grant: b.get("grant_type"), upn });
    if (b.get("grant_type") === "authorization_code") box(upn).refreshable = true;
    else if (!box(upn).refreshable) return say(400, { error: "invalid_grant" });
    return say(200, tokens(upn));
  }
  if (!url.pathname.startsWith(API)) return say(404, {});
  const path = url.pathname.slice(API.length);
  if (path.startsWith("upload/")) {
    const u = uploads.get(path.slice(7));
    log.push({ via, method: req.method, path: "upload", range: req.headers["content-range"], auth: !!req.headers.authorization });
    if (!u || url.searchParams.get("authtoken") !== "SECRETUPLOAD") return say(403, {});
    u.bytes.push(body);
    const [, end, total] = /bytes \d+-(\d+)\/(\d+)/.exec(req.headers["content-range"]).map(Number);
    if (end + 1 < total) return say(200, { NextExpectedRanges: [`${end + 1}-`] });
    u.m.files.push({ Id: `F${++serial}`, Name: u.name, ContentType: "", ContentBytes: Buffer.concat(u.bytes).toString("base64") });
    return say(201);
  }
  const token = (req.headers.authorization ?? "").replace("Bearer ", "");
  let c = {};
  try {
    c = JSON.parse(Buffer.from(token.split(".")[1], "base64url"));
  } catch {
    // no token
  }
  const ok = c.upn && c.exp > now() && c.g === box(c.upn).generation;
  const [status, v] = ok ? outlook(req, path, url.searchParams, c.upn, body) : [401];
  log.push({ via, method: req.method, path: path.split("?")[0], upn: c.upn, status });
  say(status, v);
});

const page = https.createServer({ cert: fs.readFileSync(process.argv[3]), key: fs.readFileSync(process.argv[4]) }, (req, res) => {
  const url = new URL(req.url, `https://${LOGIN}`);
  if (!url.pathname.endsWith("/authorize")) return res.writeHead(404).end();
  const upn = url.searchParams.get("login_hint");
  log.push({ via: "browser", host: LOGIN, client: url.searchParams.get("client_id"), prompt: url.searchParams.get("prompt"), upn });
  const back = new URL(url.searchParams.get("redirect_uri"));
  back.search = new URLSearchParams({ code: `SECRETCODE.${upn}.${++serial}`, state: url.searchParams.get("state") }).toString();
  res.writeHead(302, { location: back.href }).end();
});

plain.on("connect", (req, socket) => {
  socket.on("error", () => undefined);
  if (req.url !== `${LOGIN}:443`) return socket.end("HTTP/1.1 403 Forbidden\r\n\r\n");
  const to = net.connect(port + 1, "127.0.0.1", () => {
    socket.write("HTTP/1.1 200 OK\r\n\r\n");
    socket.pipe(to).pipe(socket);
  });
  to.on("error", () => socket.destroy());
});
page.listen(port + 1, "127.0.0.1", () => plain.listen(port, "127.0.0.1", () => console.log("ready")));
