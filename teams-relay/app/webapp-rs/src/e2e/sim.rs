//! The simulated Entra token endpoint, Graph and Teams chat service of the offline proof (`cfg(test)`): the redeems of the
//! sign-in's refresh token, the drive calls of Graph (folder, name probes, upload sessions and their ranges, links, grants,
//! permissions, content, delete) and the chat service (chat list, look-ups, messages, the image store), answered over the
//! `Net` of the light agent tests. It follows the protocol as the Learn pages cited in the design describe it and proves
//! nothing about the real service: every result it yields is mocked. A request to any other host is recorded as stray and
//! fails. Every secret it mints starts with `simsec-`, so a log search can find one.

use crate::agent::http::{Http, Request, Response};
use crate::agent::testing::{Net, Seen as Raw};
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

const LOGIN: &str = "login.microsoftonline.com";
const GRAPH: &str = "graph.microsoft.com";
const PREFIX: &str = "https://graph.microsoft.com/";
/// An access token lives this long (s).
const LIFE_S: i64 = 3599;
/// The drive, the folder Teams keeps chat files in, and the site its items live under.
const DRIVE: &str = "b!simdrive";
const CHAT_FILES: &str = "Microsoft Teams Chat Files";
const SITE: &str = "https://sim-my.sharepoint.example/personal/sim_user_example";
/// The hosts of the chat service: the aggregator and chat service, presence, and the store of inline images.
pub const CHAT_HOSTS: [&str; 3] = ["teams.microsoft.com", "presence.teams.microsoft.com", "eu-api.asm.skype.com"];
/// A range of an upload that is not the last is a multiple of this (Learn: 320 KiB).
const RANGE_UNIT: usize = 327_680;

/// The tenant and the object id of the simulated user.
pub const TENANT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
pub const OID: &str = "11111111-2222-3333-4444-555555555555";

/// A request as the proof reads it: what it was and what it carried at most as far as a range and whether it was
/// authorized, never its URL, header values or body, so a record holds no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rec {
    pub method: String,
    pub host: String,
    pub kind: &'static str,
    /// The `Content-Range` of an upload request.
    pub range: Option<String>,
    /// Whether the request carried an `Authorization` header.
    pub authz: bool,
    /// The task that made the request, as the test's `tag` says (0 when it sets none).
    pub task: u64,
}

/// A file the drive holds: what the proof compares to the bytes that were sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub etag_guid: String,
    pub web_dav_url: String,
}

/// The body of a request the simulator took.
#[derive(Clone, Debug)]
pub struct Asked {
    pub body: Value,
}

/// A message the chat service took: the conversation and the body as posted.
#[derive(Clone, Debug)]
pub struct Sent {
    pub conv: String,
    pub body: Value,
}

/// What the chat service holds when it is switched on: the account, the chats the aggregator lists, the people the
/// look-ups name (mri, display name) and the messages the account already sent (conversation, text).
pub struct ChatSetup {
    pub oid: String,
    pub name: String,
    pub upn: String,
    pub chats: Vec<Value>,
    pub people: Vec<(String, String)>,
    pub seed: Vec<(String, String)>,
}

struct Chat {
    oid: String,
    name: String,
    upn: String,
    chats: Vec<Value>,
    people: Vec<(String, String)>,
    msgs: Vec<(String, Value)>,
    sent: Vec<Sent>,
    tokens: BTreeSet<String>,
    counter: i64,
}

impl Chat {
    /// A message of the account as the chat service lists it, `id` being its arrival time (ms).
    fn message(&self, id: i64, body: &Value) -> Value {
        let when = jiff::Timestamp::from_millisecond(id).map(|t| t.to_string()).unwrap_or_default();
        json!({
            "id": id.to_string(),
            "clientmessageid": body.get("clientmessageid").cloned().unwrap_or(Value::Null),
            "messagetype": body.get("messagetype").cloned().unwrap_or(Value::Null),
            "contenttype": body.get("contenttype").cloned().unwrap_or(Value::Null),
            "content": body.get("content").cloned().unwrap_or(Value::Null),
            "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/8:orgid:{}", self.oid),
            "imdisplayname": self.name,
            "composetime": when,
            "originalarrivaltime": when,
            "properties": body.get("properties").cloned().unwrap_or_else(|| json!({})),
        })
    }

    fn knows(&self, conv: &str) -> bool {
        conv == "48:notes" || conv == "48:notifications" || self.chats.iter().any(|c| c.get("id").and_then(Value::as_str) == Some(conv))
    }
}

struct Stored {
    id: String,
    name: String,
    data: Vec<u8>,
    etag: String,
}

struct Upload {
    name: String,
    total: usize,
    data: Vec<u8>,
}

struct Link {
    item: String,
    kind: String,
    scope: String,
    url: String,
    perm: String,
    people: Vec<String>,
}

struct State {
    /// The Graph access tokens issued, each with the object id of its account.
    access: HashMap<String, String>,
    /// Graph gives this account no access to its files: no redeem, and 403 to a token still held.
    refuse_files: bool,
    items: Vec<(String, String)>,
    counter: u32,
    files: Vec<Stored>,
    uploads: HashMap<String, Upload>,
    links: Vec<Link>,
    link_asks: Vec<Asked>,
    grant_asks: Vec<Asked>,
    recs: Vec<Rec>,
    chat: Option<Chat>,
    unhandled: Vec<String>,
    ams_puts: Vec<(String, usize)>,
    ams: HashMap<String, (String, Vec<u8>)>,
}

fn graph_error(status: u16, code: &str) -> (u16, String) {
    (status, json!({ "error": { "code": code, "message": "simulated" } }).to_string())
}

const TEAMS_SCOPES: [&str; 4] =
    ["https://ic3.teams.office.com/", "https://chatsvcagg.teams.microsoft.com/", "https://api.spaces.skype.com/", "https://presence.teams.microsoft.com/"];

fn form(body: &[u8]) -> HashMap<String, String> {
    form_urlencoded::parse(body).into_owned().collect()
}

/// A path with its `%XX` escapes decoded.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let hex = if b[i] == b'%' && i + 2 < b.len() { std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) } else { None };
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn bytes_of((status, body): (u16, String)) -> (u16, Vec<u8>) {
    (status, body.into_bytes())
}

/// `bytes a-b/total`.
fn parse_range(h: &str) -> Option<(usize, usize, usize)> {
    let (span, total) = h.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = span.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?, total.parse().ok()?))
}

fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What a request was, by its host, method and path, for the proof.
fn kind_of(method: &str, host: &str, path: &str, query: &str, graph_token: bool) -> &'static str {
    let path = unescape(path);
    match host {
        LOGIN if path.ends_with("/oauth2/v2.0/token") => {
            if graph_token {
                "login.token"
            } else {
                "login.token.teams"
            }
        }
        GRAPH => {
            let folder = format!("/v1.0/me/drive/root:/{CHAT_FILES}");
            if path.starts_with("/upload/") {
                match method {
                    "PUT" => "upload.range",
                    "GET" => "upload.status",
                    _ => "upload.cancel",
                }
            } else if path == "/v1.0/me/drive" {
                "graph.drive"
            } else if path == folder || path == "/v1.0/me/drive/root/children" {
                "graph.folder"
            } else if path.starts_with(&format!("{folder}/")) && path.ends_with(":/createUploadSession") {
                "graph.session"
            } else if path.starts_with(&format!("{folder}/")) {
                "graph.probe"
            } else if path.ends_with("/createLink") {
                "graph.link"
            } else if path.ends_with("/permission/grant") {
                "graph.grant"
            } else if path.ends_with("/permissions") {
                "graph.permissions"
            } else if path.ends_with("/content") {
                "graph.content"
            } else if method == "DELETE" {
                "graph.delete"
            } else {
                "graph.other"
            }
        }
        "eu-api.asm.skype.com" => match method {
            "PUT" => "chat.ams.put",
            "GET" => "chat.ams.view",
            _ => "chat.ams.create",
        },
        "presence.teams.microsoft.com" => "chat.presence",
        "teams.microsoft.com" => {
            if path.contains("/api/csa/") {
                "chat.csa"
            } else if path.contains("/beta/users/") {
                "chat.people"
            } else if path.contains("/conversations/") && path.ends_with("/messages") {
                if method == "POST" {
                    "chat.post"
                } else if path.contains("/conversations/48:notes/") && query.split('&').any(|p| p == "pageSize=1") {
                    "chat.notes.last"
                } else {
                    "chat.messages"
                }
            } else {
                "chat.other"
            }
        }
        _ => "stray",
    }
}

impl State {
    fn new() -> State {
        State {
            access: HashMap::new(),
            refuse_files: false,
            items: vec![],
            counter: 0,
            files: vec![],
            uploads: HashMap::new(),
            links: vec![],
            link_asks: vec![],
            grant_asks: vec![],
            recs: vec![],
            chat: None,
            unhandled: vec![],
            ams_puts: vec![],
            ams: HashMap::new(),
        }
    }

    fn mint(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("simsec-{kind}-{}", self.counter)
    }

    /// The redeem of the refresh token of the sign-in, as Teams web makes it: no client secret; for a Teams audience a
    /// token that names the account, for Graph one that also holds the file scope.
    fn token(&mut self, now: i64, tenant: &str, body: &[u8]) -> (u16, String) {
        let f = form(body);
        let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
        let refused = |error: &str| (400, json!({ "error": error }).to_string());
        if get("grant_type") != "refresh_token" || f.contains_key("client_secret") {
            return refused("invalid_request");
        }
        if TEAMS_SCOPES.iter().any(|p| get("scope").starts_with(p)) {
            return self.chat_token(now);
        }
        if !get("scope").starts_with(PREFIX) {
            return refused("invalid_scope");
        }
        let Some(oid) = self.chat.as_ref().map(|c| c.oid.clone()) else { return refused("invalid_request") };
        if self.refuse_files {
            return refused("interaction_required");
        }
        let claims = json!({ "tid": tenant, "appid": get("client_id"), "oid": oid, "scp": "Files.ReadWrite" });
        let token = format!("e30.{}.{}", crate::js::base64_url(claims.to_string().as_bytes()), self.mint("at"));
        self.access.insert(token.clone(), oid);
        (200, json!({ "access_token": token, "expires_in": LIFE_S, "token_type": "Bearer" }).to_string())
    }

    /// The object id behind the bearer of a Graph request: files allowed, and a token issued here.
    fn graph_access(&self, auth: &str) -> Result<String, (u16, String)> {
        if self.refuse_files {
            return Err(graph_error(403, "accessDenied"));
        }
        auth.strip_prefix("Bearer ").and_then(|t| self.access.get(t)).cloned().ok_or_else(|| graph_error(401, "InvalidAuthenticationToken"))
    }

    fn graph(&mut self, method: &str, path: &str, auth: &str, body: &[u8]) -> (u16, String) {
        let oid = match self.graph_access(auth) {
            Ok(oid) => oid,
            Err(e) => return e,
        };
        let path = path.replace("%20", " ");
        match (method, path.as_str()) {
            ("GET", "/v1.0/me/drive") => (200, json!({ "id": DRIVE, "driveType": "business", "owner": { "user": { "id": oid } } }).to_string()),
            ("GET", p) if p.starts_with("/v1.0/me/drive/root:/") => {
                let name = &p["/v1.0/me/drive/root:/".len()..];
                match self.items.iter().find(|(_, n)| n == name) {
                    Some((id, n)) => (200, json!({ "id": id, "name": n, "folder": { "childCount": 0 } }).to_string()),
                    None => graph_error(404, "itemNotFound"),
                }
            }
            ("POST", "/v1.0/me/drive/root/children") => {
                let j: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                let name = j.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if name.is_empty() {
                    return graph_error(400, "invalidRequest");
                }
                if self.items.iter().any(|(_, n)| *n == name) {
                    return graph_error(409, "nameAlreadyExists");
                }
                let id = self.mint("item");
                self.items.push((id.clone(), name.clone()));
                (201, json!({ "id": id, "name": name, "folder": { "childCount": 0 } }).to_string())
            }
            ("DELETE", p) if p.starts_with("/v1.0/me/drive/items/") => {
                let id = &p["/v1.0/me/drive/items/".len()..];
                match self.items.iter().position(|(i, _)| i == id) {
                    Some(at) => {
                        self.items.remove(at);
                        (204, String::new())
                    }
                    None => graph_error(404, "itemNotFound"),
                }
            }
            _ => graph_error(404, "itemNotFound"),
        }
    }
}

fn web_dav(name: &str) -> String {
    format!("{SITE}/Documents/{}/{}", CHAT_FILES.replace(' ', "%20"), name.replace(' ', "%20"))
}

impl State {
    fn item_json(&self, f: &Stored) -> Value {
        json!({
            "id": f.id, "name": f.name, "size": f.data.len(), "eTag": f.etag, "cTag": f.etag,
            "webUrl": format!("{}?web=1", web_dav(&f.name)), "webDavUrl": web_dav(&f.name),
            "parentReference": { "driveId": DRIVE }, "file": {},
        })
    }

    fn link_json(l: &Link) -> Value {
        json!({
            "id": l.perm, "roles": ["read"], "link": { "scope": l.scope, "type": l.kind, "webUrl": l.url },
            "grantedToIdentitiesV2": l.people.iter().map(|p| json!({ "user": { "id": p } })).collect::<Vec<_>>(),
        })
    }

    fn remove_file(&mut self, at: usize) {
        let gone = self.files.remove(at);
        self.links.retain(|l| l.item != gone.id);
    }

    /// The drive calls of the upload and the share: name probes, upload sessions, the ranges of an upload URL (which no
    /// token goes to), links, grants, permissions, content and delete. None for a route of the folder calls of `graph`.
    fn drive(&mut self, r: &Raw, path: &str) -> Option<(u16, Vec<u8>)> {
        let m = r.method.as_str();
        let path = unescape(path);
        if let Some(id) = path.strip_prefix("/upload/") {
            return Some(self.upload(m, id, r));
        }
        let folder = format!("/v1.0/me/drive/root:/{CHAT_FILES}/");
        let in_folder = path.strip_prefix(&folder).map(str::to_string);
        let on_item = path.strip_prefix("/v1.0/drives/").and_then(|p| p.split_once("/items/")).map(|(d, t)| (d.to_string(), t.to_string()));
        let on_share = path.strip_prefix("/v1.0/shares/").map(str::to_string);
        let on_own = path.strip_prefix("/v1.0/me/drive/items/").filter(|id| self.files.iter().any(|f| f.id == *id)).map(str::to_string);
        if in_folder.is_none() && on_item.is_none() && on_share.is_none() && on_own.is_none() {
            return None;
        }
        let oid = match self.graph_access(r.header("Authorization").unwrap_or("")) {
            Ok(oid) => oid,
            Err(e) => return Some(bytes_of(e)),
        };
        let denied = || bytes_of(graph_error(403, "accessDenied"));
        let missing = || bytes_of(graph_error(404, "itemNotFound"));
        if let Some(rest) = in_folder {
            if m == "GET" {
                return Some(match self.files.iter().find(|f| f.name == rest) {
                    Some(f) => bytes_of((200, json!({ "id": f.id, "name": f.name }).to_string())),
                    None => missing(),
                });
            }
            let Some(name) = rest.strip_suffix(":/createUploadSession").filter(|_| m == "POST") else { return Some(missing()) };
            if !self.items.iter().any(|(_, n)| n == CHAT_FILES) {
                return Some(missing());
            }
            if self.files.iter().any(|f| f.name == name) {
                return Some(bytes_of(graph_error(409, "nameAlreadyExists")));
            }
            self.counter += 1;
            let sid = format!("sess{}", self.counter);
            self.uploads.insert(sid.clone(), Upload { name: name.to_string(), total: 0, data: vec![] });
            let url = format!("https://{GRAPH}/upload/{sid}");
            return Some(bytes_of((200, json!({ "uploadUrl": url, "expirationDateTime": "2099-01-01T00:00:00Z" }).to_string())));
        }
        if let Some((drive, tail)) = on_item {
            let (id, op) = match tail.split_once('/') {
                Some((i, o)) => (i.to_string(), Some(o.to_string())),
                None => (tail.clone(), None),
            };
            let at = self.files.iter().position(|f| f.id == id);
            let (Some(at), true) = (at, drive == DRIVE) else { return Some(missing()) };
            return Some(match (m, op.as_deref()) {
                ("DELETE", None) => {
                    self.remove_file(at);
                    (204, vec![])
                }
                ("GET", Some("content")) => (200, self.files[at].data.clone()),
                ("GET", Some("permissions")) => {
                    let mut value = vec![json!({ "id": "perm-owner", "roles": ["owner"], "grantedToV2": { "user": { "id": oid } } })];
                    value.extend(self.links.iter().filter(|l| l.item == id).map(State::link_json));
                    bytes_of((200, json!({ "value": value }).to_string()))
                }
                ("POST", Some("createLink")) => {
                    let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
                    self.link_asks.push(Asked { body: v.clone() });
                    let (kind, scope) = (v["type"].as_str().unwrap_or("").to_string(), v["scope"].as_str().unwrap_or("").to_string());
                    if kind != "view" || !matches!(scope.as_str(), "users" | "organization" | "anonymous") {
                        return Some(bytes_of(graph_error(400, "invalidRequest")));
                    }
                    let known = self.links.iter().position(|l| l.item == id && l.kind == kind && l.scope == scope);
                    let found = match known {
                        Some(i) => i,
                        None => {
                            self.counter += 1;
                            let n = self.counter;
                            let url = format!("https://sim-my.sharepoint.example/:b:/g/personal/sim_user_example/E{n}");
                            self.links.push(Link { item: id.clone(), kind, scope, url, perm: format!("perm-{n}"), people: vec![] });
                            self.links.len() - 1
                        }
                    };
                    let l = &self.links[found];
                    bytes_of((200, json!({ "id": l.perm, "roles": ["read"], "link": { "scope": l.scope, "type": l.kind, "webUrl": l.url } }).to_string()))
                }
                (_, Some("content" | "permissions" | "createLink")) | (_, None) => denied(),
                _ => missing(),
            });
        }
        if let Some(rest) = on_share {
            let Some(share) = rest.strip_suffix("/permission/grant").filter(|_| m == "POST") else { return Some(missing()) };
            let Some(at) = self.links.iter().position(|l| crate::agent::files::share::share_id(&l.url) == share) else { return Some(missing()) };
            let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            self.grant_asks.push(Asked { body: v.clone() });
            if v["roles"] != json!(["read"]) {
                return Some(bytes_of(graph_error(400, "invalidRequest")));
            }
            for p in v["recipients"].as_array().into_iter().flatten() {
                if let Some(o) = p["objectId"].as_str()
                    && !self.links[at].people.iter().any(|x| x == o)
                {
                    self.links[at].people.push(o.to_string());
                }
            }
            return Some(bytes_of((200, json!({ "value": [State::link_json(&self.links[at])] }).to_string())));
        }
        let Some(id) = on_own else { return Some(missing()) };
        let at = self.files.iter().position(|f| f.id == id)?;
        self.remove_file(at);
        Some((204, vec![]))
    }

    /// An upload URL: no token goes to it, ranges come in order and a last one that is not a multiple of the unit ends the
    /// file; the item is made by the answer to the last range.
    fn upload(&mut self, m: &str, id: &str, r: &Raw) -> (u16, Vec<u8>) {
        if r.header("Authorization").is_some() {
            return bytes_of(graph_error(401, "InvalidAuthenticationToken"));
        }
        let Some(up) = self.uploads.get_mut(id) else { return bytes_of(graph_error(404, "itemNotFound")) };
        let next = |n: usize| json!({ "expirationDateTime": "2099-01-01T00:00:00Z", "nextExpectedRanges": [format!("{n}-")] }).to_string();
        match m {
            "DELETE" => {
                self.uploads.remove(id);
                (204, vec![])
            }
            "GET" => bytes_of((200, next(up.data.len()))),
            "PUT" => {
                let Some((a, b, total)) = r.header("Content-Range").and_then(parse_range) else { return bytes_of(graph_error(400, "invalidRange")) };
                if b < a || b >= total || r.body.len() != b - a + 1 || (up.total != 0 && up.total != total) {
                    return bytes_of(graph_error(400, "invalidRange"));
                }
                up.total = total;
                // one allocation: a file of any size then costs its own size, which the memory check of the large one counts on
                up.data.reserve_exact(total - up.data.len());
                if a != up.data.len() {
                    return bytes_of((416, next(up.data.len())));
                }
                if b + 1 < total && !r.body.len().is_multiple_of(RANGE_UNIT) {
                    return bytes_of(graph_error(400, "invalidRange"));
                }
                up.data.extend_from_slice(&r.body);
                if up.data.len() < total {
                    return bytes_of((202, next(up.data.len())));
                }
                let Some(Upload { name, data, .. }) = self.uploads.remove(id) else { return bytes_of(graph_error(404, "itemNotFound")) };
                if self.files.iter().any(|f| f.name == name) {
                    return bytes_of(graph_error(409, "nameAlreadyExists"));
                }
                self.counter += 1;
                let n = self.counter;
                let guid = format!("{n:08x}-0000-4000-8000-{n:012x}");
                let f = Stored { id: format!("sim-item-{n}"), name, data, etag: format!("\"{{{guid}}},1\"") };
                let body = self.item_json(&f);
                self.files.push(f);
                bytes_of((201, body.to_string()))
            }
            _ => bytes_of(graph_error(405, "methodNotAllowed")),
        }
    }

    /// An image of the media store read back by its view address, with the chat token, as the agent reads the images of a
    /// message; None for anything else.
    fn ams_view(&self, r: &Raw, path: &str) -> Option<Response> {
        let c = self.chat.as_ref()?;
        let path = unescape(path);
        let id = path.strip_prefix("/v1/objects/")?.strip_suffix("/views/imgo")?;
        let bearer = r.header("Authorization").and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("");
        if !c.tokens.contains(bearer) {
            return Some(Response { status: 401, headers: vec![], body: b"{}".to_vec() });
        }
        let (mime, data) = self.ams.get(id)?;
        Some(Response { status: 200, headers: vec![("content-type".to_string(), mime.clone())], body: data.clone() })
    }

    /// The redeem of a refresh token for Teams: an access token that names the account, as Teams web gets one.
    fn chat_token(&mut self, now: i64) -> (u16, String) {
        let Some(c) = self.chat.as_mut() else { return (404, "{}".to_string()) };
        c.counter += 1;
        let claims = json!({ "oid": c.oid, "name": c.name, "upn": c.upn, "iat": now, "exp": now + 3600 });
        let token = format!("e30.{}.sig{}", crate::js::base64_url(claims.to_string().as_bytes()), c.counter);
        c.tokens.insert(token.clone());
        (200, json!({ "access_token": token, "expires_in": 3600, "token_type": "Bearer" }).to_string())
    }

    /// The chat service: the chat list, the look-ups of people, presence, the messages of a conversation and the store of
    /// inline images. A request it has no route for answers 404 and is counted.
    fn chat_call(&mut self, now: i64, r: &Raw, host: &str, path: &str, query: &str) -> (u16, String) {
        let path = unescape(path);
        let Some(c) = self.chat.as_mut() else { return (404, "{}".to_string()) };
        let bearer = r.header("Authorization").and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("");
        if !c.tokens.contains(bearer) {
            return (401, json!({ "error": "unauthorized" }).to_string());
        }
        let m = r.method.as_str();
        let ok = |v: Value| (200, v.to_string());
        let out: Option<(u16, String)> = match host {
            "presence.teams.microsoft.com" => match (m, path.as_str()) {
                ("POST", "/v1/presence/getpresence/") => {
                    let asked: Vec<Value> = serde_json::from_slice(&r.body).unwrap_or_default();
                    let list = asked.iter().map(|x| json!({ "mri": x["mri"], "presence": { "availability": "Available", "activity": "Available" } }));
                    Some(ok(Value::Array(list.collect())))
                }
                ("PUT", "/v1/me/endpoints/") | ("POST", "/v1/me/reportmyactivity/") => Some((200, String::new())),
                _ => None,
            },
            "eu-api.asm.skype.com" => {
                if m == "POST" && path == "/v1/objects" {
                    c.counter += 1;
                    Some((201, json!({ "id": format!("0-eu-d1-{:032x}", c.counter) }).to_string()))
                } else if m == "PUT" && path.starts_with("/v1/objects/") && path.ends_with("/content/imgpsh") {
                    let mime = r.header("Content-Type").unwrap_or("").to_string();
                    self.ams_puts.push((mime.clone(), r.body.len()));
                    let id = path.trim_start_matches("/v1/objects/").trim_end_matches("/content/imgpsh").to_string();
                    self.ams.insert(id, (mime, r.body.clone()));
                    Some((201, String::new()))
                } else {
                    None
                }
            }
            _ => {
                if m == "GET" && path.contains("/api/csa/") {
                    Some(ok(json!({ "chats": c.chats })))
                } else if m == "POST" && path.contains("/api/mt/") && (path.ends_with("/fetchShortProfile") || path.ends_with("/fetchFederated")) {
                    let asked: Vec<String> = serde_json::from_slice(&r.body).unwrap_or_default();
                    let found = asked.iter().filter_map(|mri| c.people.iter().find(|p| p.0 == *mri));
                    let value: Vec<Value> = if path.ends_with("/fetchFederated") {
                        vec![]
                    } else {
                        found.map(|(mri, name)| json!({ "mri": mri, "displayName": name, "givenName": name.split(' ').next().unwrap_or(name) })).collect()
                    };
                    Some(ok(json!({ "value": value })))
                } else if let Some((conv, what)) = path.split("/conversations/").nth(1).and_then(|t| t.split_once('/')).filter(|(conv, _)| c.knows(conv)) {
                    match (m, what) {
                        ("GET", "messages") => {
                            let mut list: Vec<Value> = c.msgs.iter().filter(|(k, _)| k == conv).map(|(_, v)| v.clone()).collect();
                            list.reverse();
                            if query.split('&').any(|p| p == "pageSize=1") {
                                list.truncate(1);
                            }
                            Some(ok(json!({ "messages": list })))
                        }
                        ("POST", "messages") => {
                            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
                            c.counter += 1;
                            let id = now * 1000 + c.counter;
                            let message = c.message(id, &body);
                            c.msgs.push((conv.to_string(), message));
                            c.sent.push(Sent { conv: conv.to_string(), body });
                            Some((201, json!({ "OriginalArrivalTime": id }).to_string()))
                        }
                        ("PUT", "properties") => Some((200, String::new())),
                        _ => None,
                    }
                } else {
                    None
                }
            }
        };
        out.unwrap_or_else(|| {
            self.unhandled.push(format!("{m} {host} {path}"));
            (404, "{}".to_string())
        })
    }
}

/// The simulated Entra, Graph and chat service, on a `Net` of its own.
pub struct Sim {
    http: Http,
    st: Rc<RefCell<State>>,
    stray: Rc<Cell<usize>>,
    tag: Rc<Cell<u64>>,
}

impl Sim {
    /// One user and one business drive; the chat service answers once `chat` is called.
    pub fn new() -> Sim {
        let st = Rc::new(RefCell::new(State::new()));
        let net = Net::new();
        {
            let st = st.clone();
            net.script(move |r: &Raw| {
                let Ok(u) = url::Url::parse(&r.url) else { return Ok(Response { status: 400, headers: vec![], body: b"{}".to_vec() }) };
                let (path, query, host) = (u.path().to_string(), u.query().unwrap_or("").to_string(), u.host_str().unwrap_or("").to_string());
                let tenant = path.split('/').nth(1).unwrap_or("").to_string();
                let mut st = st.borrow_mut();
                let now = crate::web::now_s();
                let (status, body) = match host.as_str() {
                    LOGIN if path.ends_with("/oauth2/v2.0/token") => bytes_of(st.token(now, &tenant, &r.body)),
                    GRAPH => match st.drive(r, &path) {
                        Some(done) => done,
                        None => bytes_of(st.graph(&r.method, &path, r.header("Authorization").unwrap_or(""), &r.body)),
                    },
                    h if CHAT_HOSTS.contains(&h) => match st.ams_view(r, &path).filter(|_| r.method == "GET" && h == "eu-api.asm.skype.com") {
                        Some(view) => return Ok(view),
                        None => bytes_of(st.chat_call(now, r, &host, &path, &query)),
                    },
                    _ => (404, b"{}".to_vec()),
                };
                Ok(Response { status, headers: vec![], body })
            });
        }
        let (stray, tag) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0u64)));
        let http: Http = {
            let (stray, st, tag, call, net) = (stray.clone(), st.clone(), tag.clone(), net.http(), net.clone());
            Rc::new(move |r: Request| -> LocalBoxFuture<'static, Result<Response, String>> {
                let parsed = url::Url::parse(&r.url).ok();
                let host = parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("").to_string();
                let path = parsed.as_ref().map(|u| u.path().to_string()).unwrap_or_default();
                let query = parsed.as_ref().and_then(|u| u.query()).unwrap_or("").to_string();
                let header = |name: &str| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
                let graph_token = host == LOGIN && form(&r.body).get("scope").is_some_and(|s| s.starts_with(PREFIX));
                let rec = Rec {
                    method: r.method.to_string(),
                    host: host.clone(),
                    kind: kind_of(r.method, &host, &path, &query, graph_token),
                    range: header("Content-Range"),
                    authz: header("Authorization").is_some(),
                    task: tag.get(),
                };
                st.borrow_mut().recs.push(rec);
                if !(host == LOGIN || host == GRAPH || CHAT_HOSTS.contains(&host.as_str())) {
                    stray.set(stray.get() + 1);
                    return Box::pin(async { Err("simulated: no such host".to_string()) });
                }
                // the fake network logs every request, which nothing here reads: with its bodies, a second copy of each file
                let sent = call(r);
                net.clear();
                sent
            })
        };
        Sim { http, st, stray, tag }
    }

    /// The network of the light agent: every request goes through the recording and the stray check.
    pub fn http(&self) -> Http {
        self.http.clone()
    }

    /// The source the next request is recorded under: a test that wraps `http()` sets it from the task that calls.
    pub fn tag(&self) -> Rc<Cell<u64>> {
        self.tag.clone()
    }

    /// From now on Graph gives this account no access to its files.
    pub fn refuse_files(&self, on: bool) {
        self.st.borrow_mut().refuse_files = on;
    }

    pub fn stray(&self) -> usize {
        self.stray.get()
    }

    /// Switches the chat service on: the Teams redeem and the chat hosts are answered here from now on.
    pub fn chat(&self, setup: ChatSetup) {
        let ChatSetup { oid, name, upn, chats, people, seed } = setup;
        let mut c = Chat { oid, name, upn, chats, people, msgs: vec![], sent: vec![], tokens: BTreeSet::new(), counter: 0 };
        for (i, (conv, text)) in seed.into_iter().enumerate() {
            let body =
                json!({ "clientmessageid": format!("seed{i}"), "messagetype": "RichText/Html", "contenttype": "Text", "content": format!("<p>{text}</p>") });
            let message = c.message(1_700_000_000_000 + i as i64, &body);
            c.msgs.push((conv, message));
        }
        self.st.borrow_mut().chat = Some(c);
    }

    /// Every request the simulator took, as kind, range and authorization.
    pub fn recs(&self) -> Vec<Rec> {
        self.st.borrow().recs.clone()
    }

    /// The files the drive holds, in the order they were completed.
    pub fn files(&self) -> Vec<Item> {
        let st = self.st.borrow();
        st.files
            .iter()
            .map(|f| Item {
                id: f.id.clone(),
                name: f.name.clone(),
                size: f.data.len(),
                sha256: hex_of(&Sha256::digest(&f.data)),
                etag_guid: crate::agent::files::drive::etag_guid(&f.etag).unwrap_or_default(),
                web_dav_url: web_dav(&f.name),
            })
            .collect()
    }

    /// The links made: item id, type, scope, URL and the object ids granted.
    pub fn links(&self) -> Vec<(String, String, String, String, Vec<String>)> {
        self.st.borrow().links.iter().map(|l| (l.item.clone(), l.kind.clone(), l.scope.clone(), l.url.clone(), l.people.clone())).collect()
    }

    pub fn link_asks(&self) -> Vec<Asked> {
        self.st.borrow().link_asks.clone()
    }

    pub fn grant_asks(&self) -> Vec<Asked> {
        self.st.borrow().grant_asks.clone()
    }

    /// The messages the chat service took, in order.
    pub fn sent(&self) -> Vec<Sent> {
        self.st.borrow().chat.as_ref().map(|c| c.sent.clone()).unwrap_or_default()
    }

    /// The type and size of every inline image the store took.
    pub fn images(&self) -> Vec<(String, usize)> {
        self.st.borrow().ams_puts.clone()
    }

    /// Requests of the chat hosts the simulator has no route for.
    pub fn unhandled(&self) -> Vec<String> {
        self.st.borrow().unhandled.clone()
    }

    /// Upload sessions still open.
    pub fn open_uploads(&self) -> usize {
        self.st.borrow().uploads.len()
    }
}
