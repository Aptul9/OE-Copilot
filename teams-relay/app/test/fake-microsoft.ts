// Entra, Graph, SharePoint and the Teams services as a relay without a browser meets them, in this process: nothing
// reaches Microsoft. The drive keeps the size and the hash of a file, never its bytes. `hook` answers a request in its place.
import { createHash, type Hash } from "node:crypto";

export const TID = "0f8fad5b-d9cb-469f-a165-70867728950e";
export const ME = "11111111-2222-3333-4444-555555555555";
export const OTHER = "a0a0a0a0-0000-4000-8000-000000000001";
export const CLIENT = "5e3ce6c0-2b1f-4285-8d4b-75ee78787346";
export const CHAT = "Project files";
export const CONV = "19:project@thread.v2";
// a second chat, and a file somebody shared
export const CHAT2 = "Other chat";
export const CONV2 = "19:other@thread.v2";
export const SHARED = "https://contoso.sharepoint.com/sites/ops/Shared%20Documents/report.bin";
const DRIVE = "b!drive";
const UNIT = 327_680;

export const jwt = (claims: object) => `h.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.${"s".repeat(50)}`;
export const teamsToken = (o: object = {}) => jwt({ tid: TID, oid: ME, name: "Test User", upn: "test.user@contoso.example", ...o });
export const graphToken = (o: object = {}) => jwt({ tid: TID, oid: ME, appid: CLIENT, scp: "User.Read Files.ReadWrite.All", ...o });

export const lightToken = (o: object = {}) => ({ refreshToken: "secret-rt", clientId: CLIENT, tenantId: TID, region: "emea", expiresOn: Math.floor(Date.now() / 1000) + 86_400, mcas: false, ...o });

type Item = { id: string; name: string; size: number; sha256: string };
export type Seen = { method: string; url: string; kind: string; authorized: boolean; range: string; json: Record<string, never> | null };
type Session = { name: string; at: number; hash: Hash };

const reply = (status: number, json?: unknown, headers?: Record<string, string>) => new Response(json === undefined ? null : JSON.stringify(json), { status, headers });

export class FakeMicrosoft {
  members = [ME, OTHER];
  folder = false;
  items: Item[] = [];
  sessions = new Map<string, Session>();
  links = new Map<string, { item: string; people: string[] }>();
  posts: { conv: string; body: { content: string; properties: { files: string } } }[] = [];
  seen: Seen[] = [];
  graphClaims: object = {};
  teamsClaims: object = {};
  // the bytes behind SHARED
  shared: { size: number; read: (from: number, to: number) => Buffer; version: string } = { size: 0, read: () => Buffer.alloc(0), version: "v1" };
  hook: (r: Seen, body: Buffer) => Response | Error | null | Promise<Response | Error | null> = () => null;
  private count = 0;

  kinds = () => this.seen.map((s) => s.kind);

  fetch = (async (input: string, init: RequestInit = {}) => {
    init.signal?.throwIfAborted();
    const url = new URL(String(input));
    const headers = new Headers(init.headers);
    const body = init.body instanceof URLSearchParams ? Buffer.from(init.body.toString()) : Buffer.from((init.body as Buffer | string | undefined) ?? "");
    const method = init.method ?? "GET";
    let json: Seen["json"] = null;
    if (/json/.test(headers.get("content-type") ?? "")) json = JSON.parse(body.toString()) as Seen["json"];
    const path = decodeURIComponent(url.pathname);
    const r: Seen = { method, url: url.href, kind: this.kind(method, url.hostname, path), authorized: headers.has("authorization"), range: headers.get("content-range") ?? headers.get("range") ?? "", json };
    this.seen.push(r);
    const own = await this.hook(r, body);
    if (own instanceof Error) throw own;
    return own ?? this.answer(r, path, url, body);
  }) as unknown as typeof fetch;

  private kind(method: string, host: string, path: string): string {
    if (host === "login.microsoftonline.com") return "token";
    if (host === "upload.example.test") return { PUT: "range", GET: "status" }[method] ?? "cancel";
    if (host === "teams.microsoft.com") return path.includes("/api/authsvc/") ? "authz" : path.includes("/api/csa/") ? "chats" : path.includes("/api/mt/") ? "people" : method === "POST" ? "post" : path.endsWith("/messages") ? "messages" : "directory";
    if (host === "presence.teams.microsoft.com") return "presence";
    if (host === "contoso.sharepoint.com") return "bytes";
    if (host !== "graph.microsoft.com") return "stray";
    if (path === "/v1.0/me/drive") return "drive";
    if (path.endsWith("/driveItem")) return "item";
    if (/children$|Chat Files$/.test(path)) return "folder";
    if (path.endsWith(":/createUploadSession")) return "session";
    for (const k of ["createLink", "permissions", "grant"]) if (path.endsWith(`/${k}`)) return k;
    return method === "DELETE" ? "delete" : "probe";
  }

  private answer(r: Seen, path: string, url: URL, body: Buffer): Response {
    const id = `ITEM${++this.count}`;
    const last = path.split("/").at(-1)!;
    const session = this.sessions.get(last);
    const json = r.json as Record<string, unknown> | null;
    switch (r.kind) {
      case "token": {
        const f = new URLSearchParams(body.toString());
        const graph = f.get("scope")!.startsWith("https://graph.microsoft.com/");
        return reply(200, { access_token: graph ? graphToken(this.graphClaims) : teamsToken(this.teamsClaims), refresh_token: `rt-${id}`, expires_in: 3600 });
      }
      case "item":
        if (Buffer.from(path.split("/").at(-2)!.slice(2), "base64url").toString() !== SHARED) return reply(404, {});
        return reply(200, { id: "SHARED", name: "report.bin", size: this.shared.size, file: {}, "@microsoft.graph.downloadUrl": `https://contoso.sharepoint.com/_layouts/15/download.aspx?tempauth=${id}` });
      case "bytes": {
        const [from, to] = /^bytes=(\d+)-(\d+)$/.exec(r.range)!.slice(1).map(Number);
        if (r.authorized) return reply(401);
        const { size, read, version } = this.shared;
        return new Response(read(from, to + 1) as BodyInit, { status: 206, headers: { "content-range": `bytes ${from}-${to}/${size}`, "content-length": String(to + 1 - from), etag: version } });
      }
      case "drive":
        return reply(200, { id: DRIVE, driveType: "business", owner: { user: { id: ME } } });
      case "folder":
        if (r.method === "GET") return this.folder ? reply(200, { id: "F", folder: {} }) : reply(404, {});
        this.folder = true;
        return reply(201, {});
      case "probe":
        return this.items.some((i) => i.name === last) ? reply(200, { id }) : reply(404, {});
      case "session": {
        const name = path.split("Chat Files/")[1].replace(/:\/createUploadSession$/, "");
        this.sessions.set(id, { name, at: 0, hash: createHash("sha256") });
        return reply(200, { uploadUrl: `https://upload.example.test/s/${id}` });
      }
      case "status":
        return session ? reply(200, { nextExpectedRanges: [`${session.at}-`] }) : reply(404, {});
      case "cancel":
        return reply(this.sessions.delete(last) ? 204 : 404);
      case "range": {
        const [from, to, total] = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(r.range)!.slice(1).map(Number);
        if (!session || r.authorized) return reply(r.authorized ? 401 : 404, {});
        if (from !== session.at) return reply(416, {});
        if (body.length !== to - from + 1 || (to + 1 < total && body.length % UNIT)) return reply(400, {});
        session.hash.update(body);
        session.at = to + 1;
        if (session.at < total) return reply(202, { nextExpectedRanges: [`${session.at}-`] });
        this.sessions.delete(last);
        const item = { id, name: session.name, size: total, sha256: session.hash.digest("hex") };
        this.items.push(item);
        return reply(201, { id, name: item.name, size: total, eTag: `"{${id.replace("ITEM", "0000")}},1"`, webUrl: `https://files.example.test/${id}?web=1`, webDavUrl: `https://files.example.test/${id}`, parentReference: { driveId: DRIVE } });
      }
      case "createLink": {
        const item = path.split("/").at(-2)!;
        const link = `https://contoso-my.sharepoint.example.test/:b:/g/personal/x/${item}`;
        this.links.set(link, { item, people: [] });
        return reply(200, { id: "PERM", roles: ["read"], link: { type: json!.type, scope: json!.scope, webUrl: link } });
      }
      case "grant": {
        const link = Buffer.from(path.split("/").at(-3)!.slice(2), "base64url").toString();
        this.links.get(link)!.people = (json!.recipients as { objectId: string }[]).map((x) => x.objectId);
        return reply(200, { value: [] });
      }
      case "permissions": {
        const mine = [...this.links].filter(([, l]) => l.item === path.split("/").at(-2));
        const ours = mine.map(([webUrl, l]) => ({ id: "PERM", roles: ["read"], link: { type: "view", scope: "users", webUrl }, grantedToIdentitiesV2: l.people.map((p) => ({ user: { id: p } })) }));
        return reply(200, { value: [{ id: "OWNER", roles: ["owner"] }, ...ours] });
      }
      case "delete":
        this.items = this.items.filter((i) => i.id !== last);
        return reply(204);
      case "chats":
        return reply(200, {
          chats: [[CONV, CHAT], [CONV2, CHAT2]].map(([chat, title]) => ({
            id: chat, title, chatType: "group", members: this.members.map((m) => ({ mri: `8:orgid:${m}` })), membershipSummary: { totalMemberCount: this.members.length },
            lastMessage: { id: "1", content: "<p>hello</p>", imDisplayName: "Anna Rossi", from: `8:orgid:${OTHER}`, originalArrivalTime: "2026-01-02T10:00:00Z" },
          })),
        });
      case "authz":
        return reply(200, { tokens: { skypeToken: teamsToken() } });
      case "people":
        return reply(200, { value: [{ mri: `8:orgid:${OTHER}`, displayName: "Anna Rossi", givenName: "Anna" }] });
      case "presence":
        return reply(200, []);
      case "directory":
        return reply(200, { conversations: [{ id: CONV, threadProperties: { topic: CHAT } }] });
      case "messages":
        return reply(200, { messages: [] });
      case "post":
        this.posts.push({ conv: path.split("/").at(-2)!, body: r.json as never });
        return reply(201, { OriginalArrivalTime: 1_790_000_000_000 + this.count });
    }
    throw new Error(`no route for ${r.method} ${url.hostname}`);
  }

  // The files of the message posted last
  posted = () => JSON.parse(this.posts.at(-1)!.body.properties.files) as { id: string; fileName: string; objectUrl: string }[];
}
