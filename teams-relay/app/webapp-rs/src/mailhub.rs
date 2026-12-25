//! The mailboxes whose Microsoft sign-in stays on the computer of a relay. The relay (src/local/mail-link.ts) opens a
//! websocket here with the token of its account and says which mailbox it serves; the hub sends request descriptions
//! down it, the relay asks Outlook with a token of its own and only the answer comes back. No token passes here.
//!
//! The relay side is RELAY_MAIL_PATH. The other side is for the communication service on the same container network
//! (routes/mail.rs), never for a browser or the public name.
//!
//! On the socket, text frames are JSON:
//!   relay   {"hello":{"address","state"}}   state: ok, signin, failed; again at each change
//!   server  {"accepted":true} | {"refused":"why"}
//!   server  {"id","method","path","headers"?,"body"?|"bytes"?}   bytes: base64, a range of an upload
//!   relay   {"id","status","size","headers"?} then `size` bytes in binary frames: id (4 bytes, big endian), a piece
//!   relay   {"id","error","message"}        error: signin, refused, unreachable, timeout, too_large, failed
//!   server  {"ping":1}, relay {"pong":1}    a side that hears nothing for a while gives the socket up
//! Nothing of a request goes to the log: no address, path, subject or text.

use crate::appdb;
use crate::hubs::{Ws, split};
use crate::relay::{Caller, still_relay};
use crate::web::Res;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::Message;

pub const RELAY_MAIL_PATH: &str = "/api/relay/mail/socket";
/// A frame of the relay: the pieces of an answer are 256 KiB.
pub const MAX_FRAME: usize = 1024 * 1024;
/// A mail file of 35 MB comes as 47 MB of base64.
const MAX_ANSWER: usize = 48 * 1024 * 1024;
pub const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_PATH: usize = 8192;
const MAX_WAITING: usize = 32;
const PING_EVERY: Duration = Duration::from_secs(10);
const SILENT: Duration = Duration::from_secs(25);
/// The relay gives Outlook less: this one is for a relay that never answers.
const LIMIT: Duration = Duration::from_secs(120);

const READ: [&str; 6] = ["mailfolders", "messages", "calendars", "calendar", "calendarview", "events"];

/// The bytes behind the %XX of a path segment, None when they are not UTF-8 or the escape is broken.
fn decoded(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = b.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
            out.push(u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn upload_ref(path: &str) -> bool {
    path.strip_prefix("upload/").is_some_and(|r| r.len() == 22 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
}

/// The requests a relay may be asked for: mail of its own mailbox (`me/...`) read and written, calendars read only, and
/// the ranges of an upload the relay itself opened. The relay checks the same rules again (src/local/mail-rules.ts,
/// both against mail-rules.json).
pub fn allowed(method: &str, path: &str) -> bool {
    if path.len() > MAX_PATH || !path.bytes().all(|b| (0x21..=0x7e).contains(&b)) || path.contains(['\\', '#']) {
        return false;
    }
    if upload_ref(path) {
        return matches!(method, "PUT" | "DELETE");
    }
    let p = path.split('?').next().unwrap_or("");
    let segments: Vec<&str> = p.strip_suffix('/').unwrap_or(p).split('/').collect();
    let plain = |s: &&str| {
        decoded(s).is_some_and(|d| !d.is_empty() && !d.chars().any(|c| c.is_control() || matches!(c, '\\' | '?' | '#')) && d.split('/').all(|x| x != "." && x != ".."))
    };
    if segments.len() < 2 || !segments[0].eq_ignore_ascii_case("me") || !segments.iter().all(plain) {
        return false;
    }
    let what = segments[1].split('(').next().unwrap_or("").to_ascii_lowercase();
    match method {
        "GET" => READ.contains(&what.as_str()),
        "POST" => what == "messages" || (what == "sendmail" && segments.len() == 2),
        "PATCH" | "DELETE" => what == "messages",
        _ => false,
    }
}

/// The request headers that go down, checked: anything else the caller sends is an error, not dropped.
fn header_ok(name: &str, value: &str, upload: bool) -> bool {
    let plain = value.len() <= 200 && value.bytes().all(|b| (0x20..=0x7e).contains(&b));
    match name {
        "prefer" => plain && !upload,
        "content-range" => plain && upload && regex::Regex::new(r"^bytes \d{1,12}-\d{1,12}/\d{1,12}$").expect("fixed").is_match(value),
        _ => false,
    }
}

/// An answer of Outlook, as the relay passed it on.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub content_type: String,
    pub retry_after: String,
    pub body: Vec<u8>,
}

/// Why there is no answer: the HTTP status and code of the internal route, and a text for a person.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

fn refusal(status: u16, code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal { status, code, message: message.into() }
}

fn lost() -> Refusal {
    refusal(502, "lost", "The computer of this mailbox went away before it answered")
}

struct Waiting {
    head: Option<(Answer, usize)>,
    done: oneshot::Sender<Result<Answer, Refusal>>,
}

struct Link {
    id: u64,
    tx: mpsc::UnboundedSender<Message>,
    caller: Caller,
    /// "" until the server accepted the address of its hello
    state: String,
    heard: Instant,
    waiting: HashMap<u32, Waiting>,
}

thread_local! {
    static LINKS: RefCell<HashMap<i64, Link>> = RefCell::new(HashMap::new());
    static NEXT: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
}

/// The link of `slot`, while it is still the socket `id`.
fn with_link<T>(slot: i64, id: u64, f: impl FnOnce(&mut Link) -> T) -> Option<T> {
    LINKS.with(|l| l.borrow_mut().get_mut(&slot).filter(|x| x.id == id).map(f))
}

fn say(l: &Link, v: Value) {
    let _ = l.tx.send(Message::Text(v.to_string().into()));
}

fn drop_link(slot: i64, id: u64) {
    let gone = LINKS.with(|l| {
        let mut l = l.borrow_mut();
        if l.get(&slot).is_some_and(|x| x.id == id) { l.remove(&slot) } else { None }
    });
    if let Some(g) = gone {
        end(g);
        println!("mail {slot}: relay left");
    }
}

fn end(l: Link) {
    let _ = l.tx.send(Message::Close(None));
    for w in l.waiting.into_values() {
        let _ = w.done.send(Err(lost()));
    }
}

/// The socket of a relay, for the account of its token; a newer one of the same account replaces it.
pub fn join(caller: Caller, ws: Ws) {
    let slot = caller.slot;
    let (id, tx, mut stream) = split(ws);
    let link = Link { id, tx, caller, state: String::new(), heard: Instant::now(), waiting: HashMap::new() };
    if let Some(old) = LINKS.with(|l| l.borrow_mut().insert(slot, link)) {
        end(old);
    }
    println!("mail {slot}: relay connected");
    tokio::task::spawn_local(async move {
        let mut tick = tokio::time::interval(PING_EVERY);
        loop {
            tokio::select! {
                m = stream.next() => {
                    let on = match m {
                        Some(Ok(Message::Text(t))) => heard_text(slot, id, &t),
                        Some(Ok(Message::Binary(b))) => heard_piece(slot, id, &b),
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => false,
                        Some(Ok(_)) => true,
                    };
                    if !on || with_link(slot, id, |l| l.heard = Instant::now()).is_none() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    let on = with_link(slot, id, |l| {
                        say(l, json!({ "ping": 1 }));
                        l.heard.elapsed() < SILENT
                    });
                    if on != Some(true) {
                        break;
                    }
                }
            }
        }
        drop_link(slot, id);
    });
}

fn address_ok(a: &str) -> bool {
    let re = regex::Regex::new(r"^[a-z0-9.!#$%&'*+/=?^_`{|}~-]{1,64}@[a-z0-9-]+(\.[a-z0-9-]+)+$").expect("fixed");
    a.len() <= 254 && re.is_match(a)
}

/// False ends the socket.
fn heard_text(slot: i64, id: u64, text: &str) -> bool {
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else { return false };
    if let Some(h) = m.get("hello") {
        let s = |k: &str| h.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let state = s("state");
        return with_link(slot, id, |l| match hello(&l.caller, &s("address").to_lowercase()) {
            Ok(()) => {
                l.state = if ["ok", "signin"].contains(&state.as_str()) { state } else { "failed".into() };
                say(l, json!({ "accepted": true }));
            }
            Err(why) => {
                l.state = String::new();
                println!("mail {slot}: mailbox refused, {why}");
                say(l, json!({ "refused": why }));
            }
        })
        .is_some();
    }
    let Some(n) = m.get("id").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()) else { return true };
    if let Some(e) = m.get("error").and_then(Value::as_str) {
        finish(slot, id, n, Err(told(e)));
        return true;
    }
    let status = m.get("status").and_then(Value::as_u64).and_then(|s| u16::try_from(s).ok()).filter(|s| (200..600).contains(s));
    let size = m.get("size").and_then(Value::as_u64).and_then(|s| usize::try_from(s).ok());
    let (Some(status), Some(size)) = (status, size) else { return false };
    if size > MAX_ANSWER {
        finish(slot, id, n, Err(told("too_large")));
        return true;
    }
    let header = |k: &str| {
        let v = m.get("headers").and_then(|h| h.get(k)).and_then(Value::as_str).unwrap_or("");
        if v.len() <= 200 && v.bytes().all(|b| (0x20..=0x7e).contains(&b)) { v.to_string() } else { String::new() }
    };
    let a = Answer { status, content_type: header("content-type"), retry_after: header("retry-after"), body: vec![] };
    if size == 0 {
        finish(slot, id, n, Ok(a));
    } else {
        with_link(slot, id, |l| {
            if let Some(w) = l.waiting.get_mut(&n) {
                w.head = Some((a, size));
            }
        });
    }
    true
}

fn heard_piece(slot: i64, id: u64, b: &[u8]) -> bool {
    let Some((n, piece)) = b.split_first_chunk::<4>().map(|(n, p)| (u32::from_be_bytes(*n), p)) else { return false };
    let whole = with_link(slot, id, |l| {
        // a request given up meanwhile: its pieces go nowhere
        let Some(w) = l.waiting.get_mut(&n) else { return Some(false) };
        let (a, size) = w.head.as_mut()?;
        if a.body.len() + piece.len() > *size {
            return None;
        }
        a.body.extend_from_slice(piece);
        Some(a.body.len() == *size)
    });
    match whole {
        Some(Some(true)) => {
            if let Some(Some(w)) = with_link(slot, id, |l| l.waiting.remove(&n))
                && let Some((a, _)) = w.head
            {
                let _ = w.done.send(Ok(a));
            }
            true
        }
        Some(Some(false)) => true,
        _ => false,
    }
}

fn finish(slot: i64, id: u64, n: u32, r: Result<Answer, Refusal>) {
    if let Some(Some(w)) = with_link(slot, id, |l| l.waiting.remove(&n)) {
        let _ = w.done.send(r);
    }
}

/// The errors of a relay, in words of this side: its own text stays out.
fn told(error: &str) -> Refusal {
    match error {
        "signin" => refusal(409, "signin", "Microsoft asks to sign in again on the computer of this mailbox"),
        "refused" => refusal(400, "refused", "The relay of this mailbox does not take this request"),
        "timeout" => refusal(504, "timeout", "Outlook did not answer the computer of this mailbox in time"),
        "too_large" => refusal(413, "too_large", "The answer of Outlook is too large"),
        "unreachable" => refusal(502, "unreachable", "The computer of this mailbox does not reach Outlook"),
        _ => refusal(502, "failed", "The relay of this mailbox could not run the request"),
    }
}

/// A relay serves one mailbox, the first it named: another address, or one another account serves, is refused. A new
/// relay token of the account (Settings) lets it name one again.
fn hello(caller: &Caller, address: &str) -> Result<(), &'static str> {
    if !address_ok(address) {
        return Err("not an address");
    }
    if still_relay(caller).is_err() {
        return Err("the token of the relay was replaced");
    }
    match appdb::claim_mailbox(caller.slot, address) {
        Ok(appdb::Claim::Mine) => Ok(()),
        Ok(appdb::Claim::Another) => Err("this account serves another mailbox"),
        Ok(appdb::Claim::Taken) => Err("another account serves this mailbox"),
        Err(e) => {
            eprintln!("mail {}: {e}", caller.slot);
            Err("the server could not save it")
        }
    }
}

fn state_of(slot: i64) -> String {
    LINKS.with(|l| l.borrow().get(&slot).map(|x| x.state.clone()).unwrap_or_default())
}

/// The mailboxes of `user` served by a relay, connected or not: an account stopped or removed serves none.
pub fn mailboxes(user: &str) -> Res<Vec<Value>> {
    Ok(appdb::relay_mailboxes(user)?
        .into_iter()
        .map(|(slot, address)| {
            let state = state_of(slot);
            let (status, message) = match state.as_str() {
                "ok" => ("ok", ""),
                "signin" => ("signin", "Microsoft asks to sign in again on its computer"),
                "failed" => ("failed", "Its computer has no working sign-in for the mail"),
                _ => ("offline", "Its computer is off or not connected"),
            };
            json!({ "address": address, "slot": slot, "online": !state.is_empty(), "status": status, "message": message })
        })
        .collect())
}

/// Takes the request off the list when its caller goes away.
struct Gone(i64, u64, u32);

impl Drop for Gone {
    fn drop(&mut self) {
        with_link(self.0, self.1, |l| l.waiting.remove(&self.2));
    }
}

/// One request to the mailbox `address` of `user`: {"method","path","headers"?,"body"?|"bytes"?}.
pub async fn request(user: &str, address: &str, r: &Map<String, Value>) -> Res<Result<Answer, Refusal>> {
    let s = |k: &str| r.get(k).and_then(Value::as_str);
    let (method, path) = (s("method").unwrap_or(""), s("path").unwrap_or(""));
    let headers = r.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
    let upload = upload_ref(path);
    let headers_ok = headers.iter().all(|(k, v)| v.as_str().is_some_and(|v| header_ok(k, v, upload)));
    let known = r.keys().all(|k| ["account", "method", "path", "headers", "body", "bytes"].contains(&k.as_str()));
    if !allowed(method, path) || !headers_ok || !known || (r.contains_key("bytes") && !upload) {
        return Ok(Err(refusal(400, "refused", "Not a request a relay takes")));
    }
    if ["body", "bytes"].iter().any(|k| s(k).map_or(0, str::len) > MAX_BODY) {
        return Ok(Err(refusal(413, "too_large", "The request is too large")));
    }
    let Some((slot, _)) = appdb::relay_mailboxes(user)?.into_iter().find(|(_, a)| a == &address.to_lowercase()) else {
        return Ok(Err(refusal(404, "unknown", "No relay serves this mailbox")));
    };
    let offline = || Ok(Err(refusal(503, "offline", "The computer of this mailbox is off or not connected")));
    let Some((id, caller)) = LINKS.with(|l| l.borrow().get(&slot).map(|x| (x.id, x.caller.clone()))) else { return offline() };
    if still_relay(&caller).is_err() {
        drop_link(slot, id);
        return offline();
    }
    let n = NEXT.with(|n| n.replace(n.get().wrapping_add(1)));
    let (done, answer) = oneshot::channel();
    let sent = with_link(slot, id, |l| {
        match l.state.as_str() {
            "" => return Err(refusal(503, "offline", "The computer of this mailbox is not ready")),
            "signin" => return Err(told("signin")),
            _ => {}
        }
        if l.waiting.len() >= MAX_WAITING {
            return Err(refusal(429, "busy", "Too many requests wait for this mailbox"));
        }
        let mut m = Map::new();
        m.insert("id".into(), json!(n));
        for k in ["method", "path", "headers", "body", "bytes"] {
            if let Some(v) = r.get(k).filter(|v| !v.is_null()) {
                m.insert(k.into(), v.clone());
            }
        }
        l.waiting.insert(n, Waiting { head: None, done });
        say(l, Value::Object(m));
        Ok(())
    });
    match sent {
        None => return offline(),
        Some(Err(e)) => return Ok(Err(e)),
        Some(Ok(())) => {}
    }
    let _gone = Gone(slot, id, n);
    Ok(match tokio::time::timeout(LIMIT, answer).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(lost()),
        Err(_) => Err(refusal(504, "timeout", "The computer of this mailbox did not answer in time")),
    })
}

#[cfg(test)]
mod tests;
