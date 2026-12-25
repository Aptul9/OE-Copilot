import crypto from "node:crypto";
import type { BrowserContext, Page } from "playwright-core";
import { REACTION_EMOJI, type Reaction, type ReadBy } from "@/shared/slot-db/rows";
import { extraOf } from "../logic/messages";
import { errorText, log } from "../log";
import { perSlot } from "../slot-scope";
import type { SavedMessage } from "../store/slot-store";
import { readMsalEntries } from "./scripts/tokens";

export type TeamsAuth = {
  token: string;
  region: string;
  oid?: string;
  upn?: string;
  name?: string;
};

const USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0";
const AMS_USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) SkypeSpaces/1410/0.0.0.0";
const SERVER = "https://teams.microsoft.com";

type Claims = { tid?: string; oid?: string; upn?: string; unique_name?: string; name?: string; appid?: string; scp?: string };

export function parseJwtClaims(token: string): Claims {
  try {
    const part = token.split(".")[1];
    if (!part) return {};
    return JSON.parse(Buffer.from(part, "base64url").toString("utf8")) as Claims;
  } catch {
    return {};
  }
}

const authCache = new WeakMap<object, { auth: TeamsAuth; expiresAt: number }>();
// Tokens chatsvc refused (401): the agent takes the page's MSAL token next, else the Teams page serves the account until
// Teams renews the token.
const refusedTokens = new Set<string>();

// Behind Defender for Cloud Apps the proxy keeps the cookies of the session it serves (*.mcas.ms) in its own encoding,
// which chatsvc refuses (errorCode 911); the page's MSAL token is a plain JWT chatsvc takes (prod, 2026-11-03)
const proxied = (domain: string) => domain.endsWith(".mcas.ms");

async function chatsvc(auth: TeamsAuth, url: string, init: RequestInit): Promise<Response> {
  const resp = await fetch(url, init);
  if (resp.status === 401 && !refusedTokens.has(auth.token)) {
    refusedTokens.add(auth.token);
    log.warn("chatsvc", "token refused: back to the Teams page");
  }
  return resp;
}

// Region of the chat service: from the path of the authtoken or McasPartialCookie*authtoken cookie
// (/api/mt/part/emea-03/...), "emea" when there is none
export function regionOf(cookies: readonly { name: string; domain: string; path: string }[]): string {
  const authCookie = cookies.find(
    (c) => (c.name === "authtoken" || c.name.endsWith("authtoken")) && (c.domain.includes("teams.microsoft.com") || c.domain.includes("teams.cloud.microsoft")),
  );
  if (!authCookie?.path) return "emea";
  const parts = authCookie.path.split("/").filter(Boolean);
  const mtIdx = parts.indexOf("mt");
  if (mtIdx === -1 || mtIdx + 1 >= parts.length) return "emea";
  let r = parts[mtIdx + 1];
  if (r === "part" && mtIdx + 2 < parts.length) r = parts[mtIdx + 2];
  return r.split("-")[0] || "emea";
}

// Extract IC3 token and region from BrowserContext cookies OR page localStorage (MSAL v2 on teams.cloud.microsoft)
export async function getTeamsAuth(context: BrowserContext | null | undefined, page?: Page): Promise<TeamsAuth | null> {
  try {
    if (!context || typeof context.cookies !== "function") return null;

    const cacheKey = (page ?? context) as object;
    const cached = authCache.get(cacheKey);
    if (cached && Date.now() < cached.expiresAt && !refusedTokens.has(cached.auth.token)) return cached.auth;

    const cookies = await context.cookies();
    const region = regionOf(cookies);

    // 1. Check cookies for authtoken_asm (WebView2)
    const asm =
      cookies.find(
        (c) =>
          c.name === "authtoken_asm" &&
          !proxied(c.domain) &&
          (c.domain.includes("asyncgw.teams.microsoft.com") || c.domain.includes("teams.microsoft.com") || c.domain.includes("teams.cloud.microsoft")),
      ) ?? cookies.find((c) => c.name === "authtoken_asm" && !proxied(c.domain));

    let token = "";
    if (asm?.value) {
      token = asm.value;
      if (token.toLowerCase().startsWith("bearer%20")) token = token.slice(9);
      else if (token.toLowerCase().startsWith("bearer ")) token = token.slice(7);
      else if (token.toLowerCase().startsWith("bearer=")) token = token.slice(7);
      token = decodeURIComponent(token);
    }

    // 2. Check page localStorage for MSAL v2 ic3.teams.office.com access token (standard Teams Web on teams.cloud.microsoft),
    // encrypted or not (scripts/tokens.ts)
    if (!token || refusedTokens.has(token)) {
      const targetPage = page ?? (typeof context.pages === "function" ? context.pages()[0] : undefined);
      if (targetPage && typeof targetPage.evaluate === "function") {
        try {
          const entries = await targetPage.evaluate(readMsalEntries, ["accesstoken", "ic3.teams.office.com"]);
          const lsToken = Array.isArray(entries) ? entries.find((e) => e.secret.length > 50)?.secret : undefined;
          if (lsToken) token = lsToken;
        } catch {
          // page.evaluate might fail in mocks or during navigation
        }
      }
    }

    if (!token || refusedTokens.has(token)) return null;

    const claims = parseJwtClaims(token);
    const auth: TeamsAuth = {
      token,
      region,
      oid: claims.oid,
      upn: claims.upn || claims.unique_name,
      name: claims.name,
    };
    authCache.set(cacheKey, { auth, expiresAt: Date.now() + 60_000 });
    return auth;
  } catch (e) {
    log.warn("chatsvc", `getTeamsAuth failed: ${errorText(e)}`);
    return null;
  }
}

// Cache of chat name (lowercase) -> conversation ID, and message ID -> conversation ID
const convCaches = perSlot(() => new Map<string, { id: string; expiresAt: number }>());
const midConvCaches = perSlot(() => new Map<string, string>());
const lastMsgs = perSlot(() => new Map<string, { id: string; cmid: string }>());
const idbSync = perSlot(() => ({ at: 0 }));
// Names not to look up until the time given: not found (each look-up reads the whole IndexedDB of Teams), or shared by
// two conversations (a message must not reach the wrong one). The Teams page serves those chats.
const unresolvedNames = perSlot(() => new Map<string, number>());
const UNRESOLVED_MS = 60_000;
const FORCED_SYNC_GAP_MS = 5_000;

function cacheTitle(title: string | undefined | null, id: string, ttlMs = 15 * 60_000) {
  const clean = (title || "").trim();
  if (!clean || !id) return;
  const exp = Date.now() + ttlMs;
  convCaches().set(clean, { id, expiresAt: exp });
  convCaches().set(clean.toLowerCase(), { id, expiresAt: exp });
}

// A conversation of the IndexedDB of Teams as the page gives it: its topics, the titles Teams made, the people of its
// picture
export type IdbConversation = { id: string; topics: string[]; chatTitles: string[]; people: string[] };

// The names the chat list shows for a conversation: the topic when it has one (meetings and named groups), otherwise
// the titles Teams made. The other person's name only for a 1:1 chat: a meeting with one other person shows that person
// in its picture too, and reading it for their name saved the meeting under the 1:1 chat.
export function conversationTitles(c: IdbConversation): string[] {
  if (c.topics.length) return c.topics;
  const oneToOne = c.id.endsWith("@unq.gbl.spaces") || c.id === "48:notes";
  const person = oneToOne && c.people.length === 1 ? c.people[0] : "";
  return [...c.chatTitles, ...(person ? [person] : []), ...(person && c.id === "48:notes" ? [`${person} (You)`] : [])];
}

// Read conversation title->id and mid->convId mappings directly from Teams Web IndexedDB in the browser
export async function syncIndexedDbMappings(page: Page, force = false): Promise<void> {
  if (Date.now() - idbSync().at < (force ? FORCED_SYNC_GAP_MS : 20_000)) return;
  idbSync().at = Date.now();
  try {
    const res = await page.evaluate(async () => {
      if (typeof indexedDB === "undefined" || typeof indexedDB.databases !== "function") return null;
      const dbs = await indexedDB.databases();
      const convs: IdbConversation[] = [];
      const mids: { mid: string; cid: string }[] = [];

      for (const info of dbs) {
        const dbName = info.name || "";
        if (!dbName.includes(":conversation-manager:") && !dbName.includes(":replychain-manager:")) continue;
        try {
          const db = await new Promise<IDBDatabase>((resolve, reject) => {
            const req = indexedDB.open(dbName);
            req.onsuccess = () => resolve(req.result);
            req.onerror = () => reject(req.error);
          });
          if (dbName.includes(":conversation-manager:") && db.objectStoreNames.contains("conversations")) {
            const rows = await new Promise<Array<Record<string, unknown>>>((resolve) => {
              const tx = db.transaction("conversations", "readonly");
              const req = tx.objectStore("conversations").getAll();
              req.onsuccess = () => resolve((req.result as Array<Record<string, unknown>>) || []);
              req.onerror = () => resolve([]);
            });
            const texts = (o: Record<string, unknown>, keys: string[]) =>
              keys.map((k) => (typeof o[k] === "string" ? (o[k] as string).trim() : "")).filter(Boolean);
            for (const r of rows) {
              const id = typeof r?.id === "string" ? r.id : "";
              if (!id) continue;
              const ct = (r.chatTitle || {}) as Record<string, unknown>;
              const users = Array.isArray(ct.avatarUsersInfo) ? (ct.avatarUsersInfo as Array<Record<string, unknown>>) : [];
              convs.push({
                id,
                topics: texts((r.threadProperties || {}) as Record<string, unknown>, ["topic", "spaceThreadTopic", "topicThreadTopic"]),
                chatTitles: texts(ct, ["shortTitle", "longTitle"]),
                people: users.flatMap((u) => texts(u, ["displayName"])),
              });
            }
          }
          if (dbName.includes(":replychain-manager:") && db.objectStoreNames.contains("replychains-2")) {
            const rows = await new Promise<Array<Record<string, unknown>>>((resolve) => {
              const tx = db.transaction("replychains-2", "readonly");
              const req = tx.objectStore("replychains-2").getAll();
              req.onsuccess = () => resolve((req.result as Array<Record<string, unknown>>) || []);
              req.onerror = () => resolve([]);
            });
            for (const rc of rows) {
              const map = (rc?.messageMap || {}) as Record<string, Record<string, unknown>>;
              for (const m of Object.values(map)) {
                const mid = typeof m?.id === "string" ? m.id : typeof m?.dedupeKey === "string" ? m.dedupeKey : "";
                const cid = typeof m?.conversationId === "string" ? m.conversationId : "";
                if (mid && cid) mids.push({ mid, cid });
              }
            }
          }
          db.close();
        } catch {
          // ignore individual DB errors
        }
      }
      return { convs, mids };
    });

    if (res && typeof res === "object") {
      const convs = (res.convs ?? []).map((c) => ({ id: c.id, titles: conversationTitles(c) }));
      const idsOf = new Map<string, Set<string>>();
      for (const c of convs) {
        for (const t of c.titles) {
          const low = t.trim().toLowerCase();
          idsOf.set(low, (idsOf.get(low) ?? new Set()).add(c.id));
        }
      }
      for (const c of convs) {
        for (const t of c.titles) {
          const low = t.trim().toLowerCase();
          if ((idsOf.get(low)?.size ?? 0) === 1) {
            cacheTitle(t, c.id);
          } else {
            convCaches().delete(t.trim());
            convCaches().delete(low);
            unresolvedNames().set(low, Date.now() + 15 * 60_000);
          }
        }
      }
      for (const m of res.mids ?? []) {
        midConvCaches().set(m.mid, m.cid);
      }
    }
  } catch {
    // page.evaluate may not support indexedDB in unit test mocks
  }
}

// The conversation of a chat name already known, without asking Teams; null otherwise
export function cachedConversationId(chat: string): string | null {
  const hit = convCaches().get(chat) ?? convCaches().get(chat.trim().toLowerCase());
  return hit && Date.now() < hit.expiresAt ? hit.id : null;
}

export async function resolveConversationId(auth: TeamsAuth, page: Page, chat: string, mid?: string): Promise<string | null> {
  // 1. Direct ID or self-chat
  if (chat.startsWith("19:") || chat.startsWith("48:")) return chat;
  if (/\(You\)$/i.test(chat.trim())) return "48:notes";

  // 2. Known mid -> convId
  if (mid && midConvCaches().has(mid)) {
    const cid = midConvCaches().get(mid)!;
    cacheTitle(chat, cid);
    return cid;
  }

  // 3. Cache lookup (case-insensitive)
  const hit = convCaches().get(chat) ?? convCaches().get(chat.trim().toLowerCase());
  if (hit && Date.now() < hit.expiresAt) return hit.id;

  const low = chat.trim().toLowerCase();
  if ((unresolvedNames().get(low) ?? 0) > Date.now()) return null;

  // 4. Sync IndexedDB mappings from the browser
  await syncIndexedDbMappings(page);
  if (mid && midConvCaches().has(mid)) {
    const cid = midConvCaches().get(mid)!;
    cacheTitle(chat, cid);
    return cid;
  }
  const hitAfterIdb = convCaches().get(chat) ?? convCaches().get(chat.trim().toLowerCase());
  if (hitAfterIdb && Date.now() < hitAfterIdb.expiresAt) return hitAfterIdb.id;

  // 5. Force re-sync IndexedDB once if not found (in case a new chat just appeared)
  await syncIndexedDbMappings(page, true);
  if ((unresolvedNames().get(low) ?? 0) > Date.now()) return null;
  const hitForceIdb = convCaches().get(chat) ?? convCaches().get(low);
  if (hitForceIdb && Date.now() < hitForceIdb.expiresAt) return hitForceIdb.id;

  // 6. API directory lookup (matches group/meeting topics + 1:1 lastMessage sender names)
  try {
    const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations?view=msnp24Equivalent&pageSize=200&startTime=0`;
    const resp = await chatsvc(auth, url, {
      headers: {
        Accept: "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      signal: AbortSignal.timeout(10_000),
    });
    if (resp.ok) {
      const data = (await resp.json()) as {
        conversations?: Array<{
          id?: string;
          threadProperties?: { topic?: string; spaceThreadTopic?: string; threadTopic?: string };
          lastMessage?: { imdisplayname?: string; fromDisplayNameInToken?: string; from?: string };
        }>;
      };
      let matched: string | null = null;
      for (const c of data.conversations ?? []) {
        if (!c.id) continue;
        const tp = c.threadProperties ?? {};
        const title = tp.topic || tp.spaceThreadTopic || tp.threadTopic;
        if (title) {
          cacheTitle(title, c.id);
          if (title.trim().toLowerCase() === low) matched ??= c.id;
        } else if (c.id.includes("@unq.gbl.spaces") && c.lastMessage) {
          const sender = (c.lastMessage.imdisplayname || c.lastMessage.fromDisplayNameInToken || "").trim();
          const from = c.lastMessage.from || "";
          const isMe = Boolean(auth.oid && from.toLowerCase().includes(auth.oid.toLowerCase()));
          if (sender && !isMe) {
            cacheTitle(sender, c.id);
            if (sender.toLowerCase() === low) matched ??= c.id;
          }
        }
      }
      if (matched) return matched;
    }
  } catch (e) {
    log.warn("chatsvc", `resolveConversationId failed: ${errorText(e)}`, { chat });
  }

  unresolvedNames().set(low, Date.now() + UNRESOLVED_MS);
  return null;
}

// The properties of a conversation, those of its thread over its own: where Teams says that a meeting is on. Null when the
// service does not give them.
export async function conversationProperties(auth: TeamsAuth, convId: string): Promise<Record<string, unknown> | null> {
  try {
    const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}?view=msnp24Equivalent`;
    const resp = await chatsvc(auth, url, {
      headers: { Accept: "application/json", "User-Agent": USER_AGENT, Origin: SERVER, Referer: `${SERVER}/v2/`, Authorization: `Bearer ${auth.token}` },
      signal: AbortSignal.timeout(10_000),
    });
    if (!resp.ok) return null;
    const data = (await resp.json()) as { properties?: object; threadProperties?: object };
    return { ...data.properties, ...data.threadProperties };
  } catch (e) {
    log.warn("chatsvc", `conversationProperties failed: ${errorText(e)}`);
    return null;
  }
}

function escapeHtml(s: string): string {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c] || c);
}

function unescapeHtml(s: string): string {
  return s
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, '"')
    .replace(/&#39;/gi, "'");
}

function toParagraphs(text: string): string {
  const lines = text.split("\n");
  return lines.map((line) => `<p>${line.trim() ? escapeHtml(line) : "&nbsp;"}</p>`).join("");
}

function clientMessageId(): string {
  return `${Date.now()}${crypto.randomInt(100, 999)}`;
}

// Optimistic cache of recently sent/edited/deleted messages so immediate reads see them with zero eventual-consistency lag
type OptimisticPatch = {
  added: Map<string, { msg: SavedMessage; expiresAt: number }>;
  edited: Map<string, { text: string; html: string; expiresAt: number }>;
  deleted: Map<string, number>;
};
const optimisticPatches = perSlot(() => new Map<string, OptimisticPatch>());

function getOptimistic(convId: string): OptimisticPatch {
  let p = optimisticPatches().get(convId);
  if (!p) {
    p = { added: new Map(), edited: new Map(), deleted: new Map() };
    optimisticPatches().set(convId, p);
  }
  return p;
}

// Convert raw Teams message HTML into { quote, text, html, images } matching readMessages DOM output
export function parseTeamsMessageHtml(
  rawContent: string,
  myName?: string,
): {
  quote?: { author: string; text: string };
  text: string;
  html: string;
  images: { url: string; w: number; h: number }[];
  mentionsMe: boolean;
} {
  let content = rawContent || "";
  let quote: { author: string; text: string } | undefined;

  const quoteMatch = content.match(/<blockquote[^>]*schema\.skype\.com\/Reply[^>]*>([\s\S]*?)<\/blockquote>/i);
  if (quoteMatch) {
    const inner = quoteMatch[1] || "";
    const whoMatch = inner.match(/<strong[^>]*>([\s\S]*?)<\/strong>/i);
    const prevMatch = inner.match(/<p[^>]*itemprop=["']preview["'][^>]*>([\s\S]*?)<\/p>/i);
    const author = unescapeHtml((whoMatch?.[1] || "").replace(/<[^>]+>/g, "")).trim().slice(0, 60);
    const qText = unescapeHtml((prevMatch?.[1] || "").replace(/<[^>]+>/g, "")).trim().slice(0, 300);
    if (author || qText) quote = { author, text: qText };
    content = content.replace(quoteMatch[0], "");
  }

  const images: { url: string; w: number; h: number }[] = [];
  let mentionsMe = false;

  // Replace emoji <img> with their alt character, collect non-emoji images
  const withEmojis = content.replace(/<img\b[^>]*>/gi, (tag) => {
    const altMatch = tag.match(/\balt=["']([^"']*)["']/i);
    const alt = altMatch ? unescapeHtml(altMatch[1] || "") : "";
    if (/schema\.skype\.com\/Emoji/i.test(tag) || /emoticon/i.test(tag)) {
      return alt;
    }
    const srcMatch = tag.match(/\bsrc=["']([^"']+)["']/i);
    const src = srcMatch ? unescapeHtml(srcMatch[1] || "") : "";
    if (src && !/avatar/i.test(tag)) {
      const wMatch = tag.match(/\bwidth=["'](\d+(?:\.\d+)?)["']/i);
      const hMatch = tag.match(/\bheight=["'](\d+(?:\.\d+)?)["']/i);
      images.push({
        url: src,
        w: wMatch ? Math.round(Number(wMatch[1])) : 0,
        h: hMatch ? Math.round(Number(hMatch[1])) : 0,
      });
    }
    return "";
  });

  // Format mentions
  const withMentions = withEmojis.replace(/<span\b[^>]*schema\.skype\.com\/Mention[^>]*>([\s\S]*?)<\/span>/gi, (_full, innerText: string) => {
    const clean = unescapeHtml(innerText.replace(/<[^>]+>/g, "")).trim();
    const isMe = Boolean(myName && clean.toLowerCase() === myName.toLowerCase());
    if (isMe) mentionsMe = true;
    return `<span class="mn${isMe ? " me" : ""}">${escapeHtml(clean)}</span>`;
  });

  // Plain text extraction
  const textRaw = withEmojis
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(p|div|li|tr|h[1-6]|pre|blockquote)>/gi, "\n")
    .replace(/<[^>]+>/g, "");
  const text = unescapeHtml(textRaw)
    .replace(/\u00a0/g, " ")
    .replace(/[ \t]+\n/g, "\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim()
    .slice(0, 20000);

  // Clean HTML keeping safe tags
  const html = withMentions
    .replace(/^(\s|<div>|<p>[\s\u00a0&nbsp;]*<\/p>)+/i, "")
    .replace(/(<p>[\s\u00a0&nbsp;]*<\/p>|\s)+$/i, "")
    .trim()
    .slice(0, 20000);

  return { quote, text, html, images, mentionsMe };
}

type RawTeamsMessage = {
  id?: string;
  clientmessageid?: string;
  messagetype?: string;
  content?: string;
  imdisplayname?: string;
  fromDisplayNameInToken?: string;
  from?: string;
  originalarrivaltime?: string;
  composetime?: string;
  properties?: {
    edittime?: number | string;
    deletetime?: number | string;
    files?: string;
    subject?: string;
    emotions?: Array<{ key?: string; users?: Array<{ mri?: string }> }> | string;
  };
};

// Fetch the recent messages of a conversation via chatsvc API and convert them to SavedMessage[]
export async function fetchChatMessages(
  auth: TeamsAuth,
  convId: string,
  readByCache?: (mids: readonly string[]) => Map<string, ReadBy>,
): Promise<SavedMessage[] | null> {
  try {
    const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages?view=msnp24Equivalent&pageSize=50`;
    const resp = await chatsvc(auth, url, {
      headers: {
        Accept: "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      signal: AbortSignal.timeout(12_000),
    });
    if (!resp.ok) return null;
    const data = (await resp.json()) as { messages?: RawTeamsMessage[] };
    const rawList = (data.messages ?? []).filter((m) => {
      const mt = String(m.messagetype || "");
      return !mt.startsWith("ThreadActivity") && mt !== "RichText/Media_CallTranscript";
    });

    // Sort oldest to newest, take last 40
    rawList.sort((a, b) => {
      const ta = Number(a.id) || Date.parse(a.originalarrivaltime || a.composetime || "") || 0;
      const tb = Number(b.id) || Date.parse(b.originalarrivaltime || b.composetime || "") || 0;
      return ta - tb;
    });
    const recent = rawList.slice(-40);
    const lastRaw = recent.at(-1);
    if (lastRaw?.id) {
      lastMsgs().set(convId, { id: String(lastRaw.id), cmid: String(lastRaw.clientmessageid || lastRaw.id) });
    }

    const myMids: string[] = [];
    for (const m of recent) {
      const mid = String(m.id || m.clientmessageid || "");
      if (mid) midConvCaches().set(mid, convId);
      const mine = convId === "48:notes" || Boolean(auth.oid && String(m.from || "").toLowerCase().includes(auth.oid.toLowerCase()));
      if (mine && mid) myMids.push(mid);
    }
    const readBy = readByCache ? readByCache(myMids) : new Map<string, ReadBy>();
    const opt = getOptimistic(convId);
    const now = Date.now();

    const out: SavedMessage[] = [];
    for (const m of recent) {
      const mid = String(m.id || m.clientmessageid || "");
      const mine = convId === "48:notes" || Boolean(auth.oid && String(m.from || "").toLowerCase().includes(auth.oid.toLowerCase()));
      const author = mine ? "" : String(m.imdisplayname || m.fromDisplayNameInToken || "").trim().slice(0, 60);
      const props = m.properties ?? {};
      const optDel = opt.deleted.get(mid);
      const deleted = Boolean(props.deletetime) || Boolean(optDel && now < optDel);
      const optEdit = opt.edited.get(mid);
      const edited = Boolean(props.edittime) || Boolean(optEdit && now < optEdit.expiresAt);

      const parsed = deleted
        ? { quote: undefined, text: "", html: "", images: [], mentionsMe: false }
        : optEdit && now < optEdit.expiresAt
          ? { quote: undefined, text: optEdit.text, html: optEdit.html, images: [], mentionsMe: false }
          : parseTeamsMessageHtml(m.content || "", auth.name);

      // Parse files
      const files: { name: string; url: string }[] = [];
      if (!deleted && typeof props.files === "string" && props.files.startsWith("[")) {
        try {
          const parsedFiles = JSON.parse(props.files) as Array<Record<string, unknown>>;
          for (const f of parsedFiles) {
            const name = String(f.fileName || f.title || "").trim().slice(0, 160);
            const info = (f.fileInfo || {}) as Record<string, unknown>;
            const fileUrl = String(f.objectUrl || info.shareUrl || info.siteUrl || "").trim();
            if (name && !files.some((x) => x.url === fileUrl)) files.push({ name, url: fileUrl });
          }
        } catch {
          // ignore malformed files JSON
        }
      }

      // Parse reactions
      const reactions: Reaction[] = [];
      const rawEmotions = typeof props.emotions === "string" ? (() => { try { return JSON.parse(props.emotions); } catch { return []; } })() : props.emotions;
      if (Array.isArray(rawEmotions)) {
        for (const em of rawEmotions) {
          const key = String(em?.key || "").toLowerCase();
          const emoji = REACTION_EMOJI[key === "sad" ? "cry" : key];
          const users = Array.isArray(em?.users) ? em.users : [];
          if (emoji && users.length > 0) {
            const isMine = Boolean(auth.oid && users.some((u: { mri?: string }) => String(u?.mri || "").toLowerCase().includes(auth.oid!.toLowerCase())));
            reactions.push({ e: emoji, n: users.length, mine: isMine });
          }
        }
      }
      const reacts = reactions.map((r) => r.e + (r.n > 1 ? r.n : "")).join(" ");

      const extra = extraOf({
        quote: parsed.quote,
        images: parsed.images,
        files,
        reactions,
        status: mine ? "Sent" : "",
        edited,
        readby: readBy.get(mid),
        html: parsed.html,
        mentionsMe: parsed.mentionsMe,
        deleted,
      });

      out.push({
        mid,
        author,
        text: parsed.text,
        mine,
        reacts,
        extra,
      });
    }

    // Append any newly sent optimistic messages not yet returned by the server
    for (const [mid, item] of opt.added) {
      if (now >= item.expiresAt) {
        opt.added.delete(mid);
        continue;
      }
      if (!out.some((x) => x.mid === mid)) {
        out.push(item.msg);
      }
    }

    return out;
  } catch (e) {
    log.warn("chatsvc", `fetchChatMessages failed: ${errorText(e)}`, { convId });
    return null;
  }
}

export async function sendTextMessage(auth: TeamsAuth, convId: string, text: string): Promise<{ ok: boolean; id?: string }> {
  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages`;
  const htmlBody = toParagraphs(text);
  const body = JSON.stringify({
    content: htmlBody,
    messagetype: "RichText/Html",
    contenttype: "Text",
    clientmessageid: clientMessageId(),
  });

  const resp = await chatsvc(auth, url, {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    body,
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `sendTextMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId });
    return { ok: false };
  }

  const json = (await resp.json().catch(() => ({}))) as { OriginalArrivalTime?: number };
  const id = json.OriginalArrivalTime ? String(json.OriginalArrivalTime) : String(Date.now());
  midConvCaches().set(id, convId);
  getOptimistic(convId).added.set(id, {
    msg: {
      mid: id,
      author: "",
      text,
      mine: true,
      reacts: "",
      extra: extraOf({ status: "Sent", html: htmlBody }),
    },
    expiresAt: Date.now() + 8_000,
  });
  return { ok: true, id };
}

// A message with people tagged: text parts as paragraphs of text, each mention as the Mention span Teams writes, its
// person named in properties.mentions by mri, as Teams stores a mention it received (prod, 2026-11-03). A mention whose
// person is unknown goes as plain "@Name".
export async function sendMentionsMessage(
  auth: TeamsAuth,
  convId: string,
  parts: readonly ({ text: string } | { mention: string })[],
  mriOf: (name: string) => string | undefined,
): Promise<{ ok: boolean; id?: string }> {
  const mentions: { itemid: number; mri: string; mentionType: string; displayName: string }[] = [];
  let html = "";
  let plain = "";
  for (const p of parts) {
    if ("text" in p) {
      html += escapeHtml(p.text).replace(/\n/g, "<br>");
      plain += p.text;
      continue;
    }
    const mri = mriOf(p.mention);
    if (!mri) {
      html += escapeHtml(`@${p.mention}`);
      plain += `@${p.mention}`;
      continue;
    }
    const itemid = mentions.length;
    mentions.push({ itemid, mri, mentionType: "person", displayName: p.mention });
    html += `<span itemtype="http://schema.skype.com/Mention" itemscope="" itemid="${itemid}">${escapeHtml(p.mention)}</span>`;
    plain += p.mention;
  }
  if (!plain.trim()) return { ok: false };
  const htmlBody = `<p>${html}</p>`;
  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages`;
  const resp = await chatsvc(auth, url, {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    body: JSON.stringify({
      content: htmlBody,
      messagetype: "RichText/Html",
      contenttype: "Text",
      clientmessageid: clientMessageId(),
      ...(mentions.length && { properties: { mentions: JSON.stringify(mentions) } }),
    }),
    signal: AbortSignal.timeout(15_000),
  });
  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `sendMentionsMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId });
    return { ok: false };
  }
  const json = (await resp.json().catch(() => ({}))) as { OriginalArrivalTime?: number };
  const id = json.OriginalArrivalTime ? String(json.OriginalArrivalTime) : String(Date.now());
  midConvCaches().set(id, convId);
  return { ok: true, id };
}

export async function getMessage(auth: TeamsAuth, convId: string, mid: string): Promise<{ author: string; preview: string; mri: string } | null> {
  try {
    const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages/${mid}`;
    const resp = await chatsvc(auth, url, {
      headers: {
        Accept: "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      signal: AbortSignal.timeout(10_000),
    });
    if (!resp.ok) return null;
    const m = (await resp.json()) as { imdisplayname?: string; fromDisplayNameInToken?: string; from?: string; content?: string };
    const author = m.imdisplayname || m.fromDisplayNameInToken || "?";
    const fromUrl = m.from || "";
    const mri = fromUrl.includes("/contacts/") ? fromUrl.split("/contacts/").pop() || "" : "";
    const rawPreview = (m.content || "").replace(/<[^>]+>/g, "").trim().slice(0, 150);
    return { author, preview: rawPreview, mri };
  } catch {
    return null;
  }
}

export async function replyTextMessage(auth: TeamsAuth, convId: string, mid: string, text: string): Promise<{ ok: boolean; id?: string }> {
  const parent = (await getMessage(auth, convId, mid)) ?? { author: "?", preview: "", mri: "" };
  const quoteHtml = `<blockquote itemscope itemtype="http://schema.skype.com/Reply" itemid="${mid}"><strong itemprop="mri" itemid="${escapeHtml(parent.mri)}">${escapeHtml(parent.author)}</strong><span itemprop="time" itemid="${mid}"></span><p itemprop="preview">${escapeHtml(parent.preview)}</p></blockquote>`;
  const textHtml = toParagraphs(text);
  const bodyHtml = `${quoteHtml}${textHtml}`;

  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages`;
  const body = JSON.stringify({
    content: bodyHtml,
    messagetype: "RichText/Html",
    contenttype: "Text",
    clientmessageid: clientMessageId(),
    properties: {
      qtdMsgs: [
        {
          messageId: Number(mid) || mid,
          sender: parent.mri,
          time: Number(mid) || mid,
          message: null,
          validationResult: "Valid",
          sharedRefId: null,
          replyChainId: null,
        },
      ],
    },
  });

  const resp = await chatsvc(auth, url, {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    body,
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `replyTextMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId, mid });
    return { ok: false };
  }

  const json = (await resp.json().catch(() => ({}))) as { OriginalArrivalTime?: number };
  const id = json.OriginalArrivalTime ? String(json.OriginalArrivalTime) : String(Date.now());
  midConvCaches().set(id, convId);
  getOptimistic(convId).added.set(id, {
    msg: {
      mid: id,
      author: "",
      text,
      mine: true,
      reacts: "",
      extra: extraOf({
        quote: { author: parent.author, text: parent.preview },
        status: "Sent",
        html: textHtml,
      }),
    },
    expiresAt: Date.now() + 8_000,
  });
  return { ok: true, id };
}

export async function editTextMessage(auth: TeamsAuth, convId: string, mid: string, text: string): Promise<boolean> {
  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages/${mid}`;
  const htmlBody = toParagraphs(text);
  const body = JSON.stringify({
    content: htmlBody,
    messagetype: "RichText/Html",
    contenttype: "Text",
  });

  const resp = await chatsvc(auth, url, {
    method: "PUT",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    body,
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `editTextMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId, mid });
    return false;
  }
  getOptimistic(convId).edited.set(mid, { text, html: htmlBody, expiresAt: Date.now() + 8_000 });
  return true;
}

export async function deleteRemoteMessage(auth: TeamsAuth, convId: string, mid: string): Promise<boolean> {
  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages/${mid}`;
  const resp = await chatsvc(auth, url, {
    method: "DELETE",
    headers: {
      Accept: "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `deleteRemoteMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId, mid });
    return false;
  }
  getOptimistic(convId).deleted.set(mid, Date.now() + 8_000);
  return true;
}

// Undo of a delete, as Teams does it: the deletetime property of the message goes, the message comes back as it was
export async function undeleteRemoteMessage(auth: TeamsAuth, convId: string, mid: string): Promise<boolean> {
  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages/${mid}/properties?name=deletetime`;
  const resp = await chatsvc(auth, url, {
    method: "DELETE",
    headers: {
      Accept: "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) {
    const errText = await resp.text().catch(() => "");
    log.warn("chatsvc", `undeleteRemoteMessage HTTP ${resp.status}`, { error: errText.slice(0, 200), convId, mid });
    return false;
  }
  getOptimistic(convId).deleted.delete(mid);
  return true;
}

const EMOJI_TO_KEY: Record<string, string> = {
  like: "like",
  "👍": "like",
  heart: "heart",
  "❤️": "heart",
  "❤": "heart",
  laugh: "laugh",
  "😆": "laugh",
  surprised: "surprised",
  "😮": "surprised",
  cry: "sad",
  sad: "sad",
  "😢": "sad",
  angry: "angry",
  "😠": "angry",
};

export async function toggleMessageReaction(auth: TeamsAuth, convId: string, mid: string, emojiOrName: string): Promise<boolean> {
  const key = EMOJI_TO_KEY[emojiOrName.trim().toLowerCase()] ?? EMOJI_TO_KEY[emojiOrName.trim()];
  if (!key || !auth.oid) return false;

  try {
    const msgUrl = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages/${mid}`;
    const getResp = await chatsvc(auth, msgUrl, {
      headers: {
        Accept: "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      signal: AbortSignal.timeout(10_000),
    });
    if (!getResp.ok) return false;
    const msg = (await getResp.json()) as RawTeamsMessage;
    const rawEmotions = typeof msg.properties?.emotions === "string"
      ? (() => { try { return JSON.parse(msg.properties!.emotions as string); } catch { return []; } })()
      : msg.properties?.emotions;
    const emotions = Array.isArray(rawEmotions) ? rawEmotions : [];
    const entry = emotions.find((e: { key?: string }) => String(e?.key || "").toLowerCase() === key);
    const users = Array.isArray(entry?.users) ? entry.users : [];
    const alreadyMine = users.some((u: { mri?: string }) => String(u?.mri || "").toLowerCase().includes(auth.oid!.toLowerCase()));

    const propUrl = `${msgUrl}/properties?name=emotions`;
    const method = alreadyMine ? "DELETE" : "PUT";
    const body = alreadyMine
      ? JSON.stringify({ emotions: { key } })
      : JSON.stringify({ emotions: { key, value: Date.now() } });

    const resp = await chatsvc(auth, propUrl, {
      method,
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      body,
      signal: AbortSignal.timeout(12_000),
    });
    return resp.ok;
  } catch (e) {
    log.warn("chatsvc", `toggleMessageReaction failed: ${errorText(e)}`, { convId, mid, key });
    return false;
  }
}

export async function uploadAmsImage(auth: TeamsAuth, imageBuffer: Buffer, mimeType = "image/png"): Promise<string | null> {
  try {
    const metaResp = await fetch("https://eu-api.asm.skype.com/v1/objects", {
      method: "POST",
      headers: {
        "User-Agent": AMS_USER_AGENT,
        Authorization: `Bearer ${auth.token}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ type: "pish/image", permissions: { "users/ME": ["read"] } }),
      signal: AbortSignal.timeout(15_000),
    });
    if (!metaResp.ok) return null;
    const { id: objId } = (await metaResp.json()) as { id: string };

    const putResp = await fetch(`https://eu-api.asm.skype.com/v1/objects/${objId}/content/imgpsh`, {
      method: "PUT",
      headers: {
        "User-Agent": AMS_USER_AGENT,
        Authorization: `Bearer ${auth.token}`,
        "Content-Type": mimeType,
      },
      body: new Uint8Array(imageBuffer),
      signal: AbortSignal.timeout(30_000),
    });
    if (!putResp.ok) return null;
    return objId;
  } catch (e) {
    log.warn("chatsvc", `uploadAmsImage failed: ${errorText(e)}`);
    return null;
  }
}

export async function sendImageMessage(auth: TeamsAuth, convId: string, imageBuffer: Buffer, mimeType = "image/png", caption = ""): Promise<{ ok: boolean; id?: string }> {
  const objId = await uploadAmsImage(auth, imageBuffer, mimeType);
  if (!objId) return { ok: false };

  const ext = mimeType.split("/").pop() || "png";
  const imgHtml = `<p><img src="https://eu-api.asm.skype.com/v1/objects/${objId}/views/imgo" itemtype="http://schema.skype.com/AMSImage" itemscope="${ext}" alt="immagine" id="x_${objId}" itemid="${objId}"></p>`;
  const captionHtml = caption.trim() ? toParagraphs(caption) : "";
  const fullHtml = `${imgHtml}${captionHtml}`;

  const url = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages`;
  const body = JSON.stringify({
    content: fullHtml,
    messagetype: "RichText/Html",
    contenttype: "Text",
    clientmessageid: clientMessageId(),
    amsreferences: [objId],
  });

  const resp = await chatsvc(auth, url, {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": USER_AGENT,
      Origin: SERVER,
      Referer: `${SERVER}/v2/`,
      Authorization: `Bearer ${auth.token}`,
    },
    body,
    signal: AbortSignal.timeout(15_000),
  });

  if (!resp.ok) return { ok: false };
  const json = (await resp.json().catch(() => ({}))) as { OriginalArrivalTime?: number };
  const id = json.OriginalArrivalTime ? String(json.OriginalArrivalTime) : undefined;
  if (id) midConvCaches().set(id, convId);
  return { ok: true, id };
}

// A OneDrive file as a message names it: the GUID of the item's eTag, its name and the URL the message opens
export type FileRef = { id: string; name: string; url: string };

// How the one POST of a message with files ended. unknown: it may be out, with a fixed word (status N, timeout, network)
export type Posted = { sent: string } | { rejected: number } | { unknown: "timeout" | "network" | `status ${number}` };

const FILE_ITEMTYPE = "http://schema.skype.com/File";

// https://tenant-my.sharepoint.com/personal/ann/ for a URL under that site, also a sharing link that has a path in front
// of it; "" when the URL names none
function siteUrl(url: string): string {
  const u = URL.parse(url);
  const site = u?.protocol === "https:" ? /\/(?:personal|sites)\/[^/]+\//.exec(u.pathname)?.[0] : "";
  return site ? u!.origin + site : "";
}

// The files property Teams writes for a shared OneDrive file, in the order given
const filesProperty = (files: readonly FileRef[]) =>
  files.map((f) => {
    const ext = f.name.includes(".") ? f.name.slice(f.name.lastIndexOf(".") + 1).toLowerCase() : "";
    const site = siteUrl(f.url);
    return {
      "@type": FILE_ITEMTYPE,
      version: 2,
      id: f.id,
      itemid: f.id,
      baseUrl: site,
      type: ext,
      fileType: ext,
      title: f.name,
      fileName: f.name,
      state: "active",
      objectUrl: f.url,
      fileInfo: { itemId: null, fileUrl: f.url, siteUrl: site, serverRelativeUrl: "", shareUrl: null, shareId: null },
      fileChicletState: { serviceName: "p2p", state: "active" },
      permissionScope: "users",
    };
  });

// One message that references the files, with the caption as its only text. A single POST, never repeated: a 4xx but 408
// is a refusal, so nothing exists; any other failure may have been posted. Only a sent message is shown at once, with the
// names of its files.
export async function sendFilesMessage(auth: TeamsAuth, convId: string, files: readonly FileRef[], caption: string): Promise<Posted> {
  const html = caption.trim() ? toParagraphs(caption) : "";
  let resp: Response;
  try {
    resp = await chatsvc(auth, `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages`, {
      method: "POST",
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      body: JSON.stringify({
        content: html,
        messagetype: "RichText/Html",
        contenttype: "Text",
        clientmessageid: clientMessageId(),
        properties: { files: JSON.stringify(filesProperty(files)) },
      }),
      redirect: "manual",
      signal: AbortSignal.timeout(15_000),
    });
  } catch (e) {
    return { unknown: e instanceof Error && e.name === "TimeoutError" ? "timeout" : "network" };
  }
  if (!resp.ok) return resp.status >= 400 && resp.status < 500 && resp.status !== 408 ? { rejected: resp.status } : { unknown: `status ${resp.status}` };
  const json = (await resp.json().catch(() => ({}))) as { OriginalArrivalTime?: number };
  const id = String(json.OriginalArrivalTime || Date.now());
  midConvCaches().set(id, convId);
  getOptimistic(convId).added.set(id, {
    msg: { mid: id, author: "", text: caption, mine: true, reacts: "", extra: extraOf({ files: files.map((f) => ({ name: f.name, url: "" })), status: "Sent", html }) },
    expiresAt: Date.now() + 8_000,
  });
  return { sent: id };
}

export async function markConversationRead(auth: TeamsAuth, convId: string, fallbackMid?: string): Promise<boolean> {
  try {
    let last = lastMsgs().get(convId);
    if (!last) {
      const getUrl = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/messages?view=msnp24Equivalent&pageSize=1`;
      const getResp = await chatsvc(auth, getUrl, {
        headers: {
          Accept: "application/json",
          "User-Agent": USER_AGENT,
          Origin: SERVER,
          Referer: `${SERVER}/v2/`,
          Authorization: `Bearer ${auth.token}`,
        },
        signal: AbortSignal.timeout(10_000),
      });
      if (getResp.ok) {
        const j = (await getResp.json()) as { messages?: RawTeamsMessage[] };
        const m0 = j.messages?.[0];
        if (m0?.id) last = { id: String(m0.id), cmid: String(m0.clientmessageid || m0.id) };
      }
    }
    const mid = last?.id || fallbackMid || String(Date.now());
    const cmid = last?.cmid || mid;
    const horizon = `${mid};${Date.now()};${cmid}`;

    const putUrl = `${SERVER}/api/chatsvc/${auth.region}/v1/users/ME/conversations/${encodeURIComponent(convId)}/properties?name=consumptionhorizon`;
    const resp = await chatsvc(auth, putUrl, {
      method: "PUT",
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        "User-Agent": USER_AGENT,
        Origin: SERVER,
        Referer: `${SERVER}/v2/`,
        Authorization: `Bearer ${auth.token}`,
      },
      body: JSON.stringify({ consumptionhorizon: horizon }),
      signal: AbortSignal.timeout(10_000),
    });
    return resp.ok;
  } catch (e) {
    log.warn("chatsvc", `markConversationRead failed: ${errorText(e)}`, { convId });
    return false;
  }
}
