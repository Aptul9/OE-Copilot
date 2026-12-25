import type { CsaChat } from "../light/api";
import type { Uploaded } from "./drive";
import { FileFail, type Detail } from "./fail";
import { ask, enc, GRAPH_API, guid, isHttps, Miss, type Json, type Work } from "./graph";

// The people a chat file is shared with and the link that shares it, as the light agent does it (webapp-rs,
// src/agent/files/share.rs). The members are read from Teams at send time; the link is a "users" view link granted to
// exactly them, and the permissions of the item are read back and must show that link, those members and nothing broader.

// The most people a file is shared with
const MAX_RECIPIENTS = 50;
export const NOTES = "48:notes";
const ORGID = /^8:orgid:/i;
const CALL_MS = 15_000;

const recipients = (detail: Detail) => new FileFail("recipients", detail);
const denied = (detail: Detail) => new FileFail("share-denied", detail);

// The object ids (lower case, sorted) of the other people of a chat; none for the chat with oneself. A member that is not
// 8:orgid:<guid>, a list that lacks the account itself (a truncated list is not the whole chat), no other member, or too
// many of them is a refusal.
export function recipientsOf(chatId: string, members: readonly string[], me: string): string[] {
  if (chatId === NOTES) return [];
  const self = guid(me);
  if (!self) throw recipients("account");
  const all = new Set<string>();
  for (const m of members) {
    const oid = ORGID.test(m) ? guid(m.replace(ORGID, "")) : null;
    if (!oid) throw recipients("member");
    all.add(oid);
  }
  if (!all.delete(self)) throw recipients("self");
  if (!all.size || all.size > MAX_RECIPIENTS) throw recipients("count");
  return [...all].sort();
}

// The recipients of a chat now, from a chat list read for this; a member count of the chat must agree with its list
export async function currentRecipients(chats: () => Promise<CsaChat[]>, chatId: string, me: string): Promise<string[]> {
  if (chatId === NOTES) return [];
  const list = await chats().catch(() => Promise.reject(recipients("chat-list")));
  const found = list.filter((c) => c.id === chatId);
  if (found.length !== 1) throw recipients("chat");
  const [c] = found;
  if (!Array.isArray(c.members) || c.members.some((m) => typeof m?.mri !== "string")) throw recipients("members");
  if (c.membershipSummary !== undefined && c.membershipSummary?.totalMemberCount !== c.members.length) throw recipients("partial");
  return recipientsOf(chatId, c.members.map((m) => m.mri), me);
}

// The id of a sharing address in the /shares path
export const shareId = (url: string) => `u!${Buffer.from(url).toString("base64url")}`;

async function call(w: Work, token: string, method: string, url: string, json?: unknown): Promise<Json> {
  const r = await ask(w, { method, url, token, json, headers: { Accept: "application/json" }, ms: CALL_MS }).catch((e: unknown) =>
    Promise.reject(e instanceof Miss ? denied(e.why) : e),
  );
  if (!r.ok) throw denied(`status ${r.status}`);
  return r.json;
}

const only = (roles: unknown, role: string) => Array.isArray(roles) && roles.length === 1 && roles[0] === role;
const isObject = (v: unknown): v is Record<string, Json> => !!v && typeof v === "object" && !Array.isArray(v);

// The link createLink made: its address and the id of its permission when the answer gave one
function linkMade(j: Json): { url: string; id: string } {
  if (!isObject(j.link)) throw denied("shape");
  if (j.link.scope !== "users") throw denied("scope");
  if (j.link.type !== "view" || (j.roles !== undefined && !only(j.roles, "read"))) throw denied("type");
  if (!isHttps(j.link.webUrl)) throw denied("link");
  return { url: j.link.webUrl, id: typeof j.id === "string" ? j.id : "" };
}

// The grant answer must hold no link of another scope than users
function grantOk(j: Json) {
  if (!isObject(j) || (j.value !== undefined && !Array.isArray(j.value))) throw denied("shape");
  for (const p of [j, ...((j.value as Json[] | undefined) ?? [])]) if (p?.link && p.link.scope !== "users") throw denied("scope");
}

// The permissions of the item must hold the link that was made, read access for exactly `want`, and nothing else but the
// owner. A missing recipient is "recipients"; an extra identity, another or broader link, an inherited one, a partial page
// or a shape that cannot be read is "share-denied".
function readback(j: Json, made: { url: string; id: string }, want: ReadonlySet<string>) {
  if (!isObject(j)) throw denied("shape");
  if (j["@odata.nextLink"] !== undefined) throw denied("partial");
  if (!Array.isArray(j.value)) throw denied("shape");
  let ours: Json = null;
  for (const p of j.value as Json[]) {
    if (!p?.link) {
      if (!only(p?.roles, "owner")) throw denied("permission");
      continue;
    }
    if (p.link.scope !== "users") throw denied("scope");
    if (p.link.webUrl !== made.url || (made.id && p.id !== made.id) || ours) throw denied("link");
    ours = p;
  }
  if (!ours) throw denied("link");
  if (ours.inheritedFrom) throw denied("inherited");
  if (ours.link.type !== "view" || !only(ours.roles, "read")) throw denied("type");
  if (!Array.isArray(ours.grantedToIdentitiesV2)) throw denied("identities");
  const got = new Set<string>();
  for (const i of ours.grantedToIdentitiesV2 as Json[]) {
    const id = isObject(i) && Object.keys(i).length === 1 ? guid(i.user?.id) : null;
    if (!id) throw denied("identity");
    if (got.has(id)) throw denied("duplicate");
    got.add(id);
  }
  if ([...got].some((id) => !want.has(id))) throw denied("extra");
  if ([...want].some((id) => !got.has(id))) throw recipients("missing");
}

// A "users" view link to the item that holds read access for `people` and nobody else: made, granted and read back from
// the permissions of the item. Nothing is widened to make a send pass. A failure leaves the item to the caller's cleanup.
export async function linkFor(w: Work, token: string, item: Uploaded, people: readonly string[]): Promise<string> {
  const want = new Set(people);
  if (!want.size || want.size > MAX_RECIPIENTS) throw recipients("count");
  if (!item.driveId || !item.itemId) throw denied("item");
  // a drive id has a "!", which Graph shows as it is
  const base = `${GRAPH_API}/drives/${enc(item.driveId).replaceAll("%21", "!")}/items/${enc(item.itemId).replaceAll("%21", "!")}`;
  const link = linkMade(await call(w, token, "POST", `${base}/createLink`, { type: "view", scope: "users" }));
  const grant = { recipients: [...want].sort().map((objectId) => ({ objectId })), roles: ["read"] };
  grantOk(await call(w, token, "POST", `${GRAPH_API}/shares/${shareId(link.url)}/permission/grant`, grant));
  readback(await call(w, token, "GET", `${base}/permissions`), link, want);
  return link.url;
}
