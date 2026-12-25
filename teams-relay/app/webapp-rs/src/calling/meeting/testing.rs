//! Synthetic meeting data of the tests: every id is invented, and the entries are the participants of a roster body.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub const THREAD: &str = "19:meeting_ZmljdGl0aW91cw@thread.v2";
pub const TENANT: &str = "00000000-0000-4000-8000-000000000001";
pub const ORGANIZER: &str = "00000000-0000-4000-8000-000000000002";
pub const OWN: &str = "8:orgid:synthetic-sam";

/// A participant in the meeting with one unmuted call endpoint.
pub fn member(name: &str, version: i64) -> Value {
    json!({
        "version": version,
        "state": "active",
        "details": { "displayName": name },
        "endpoints": { "ep1": { "call": { "mediaStreams": [] }, "endpointState": { "state": { "isMuted": false } } } },
    })
}

/// A participant in the meeting whose only call endpoint is muted.
pub fn muted(name: &str, version: i64) -> Value {
    json!({
        "version": version,
        "state": "active",
        "details": { "displayName": name },
        "endpoints": { "ep1": { "call": { "mediaStreams": [] }, "endpointState": { "state": { "isMuted": true } } } },
    })
}

/// A participant in the lobby only.
pub fn waiting(name: &str, version: i64) -> Value {
    json!({
        "version": version,
        "state": "active",
        "details": { "displayName": name },
        "endpoints": { "ep1": { "lobby": { "mediaStreams": [] } } },
    })
}

/// A roster body with the sequence number `seq` and these participants.
pub fn delta(seq: i64, entries: &[(&str, Value)]) -> Value {
    let participants: serde_json::Map<String, Value> = entries.iter().map(|(mri, p)| (mri.to_string(), p.clone())).collect();
    json!({ "sequenceNumber": seq, "participants": participants })
}

/// A request the local service received: its path (no query), its head and its body text.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub head: String,
    pub body: String,
}

#[derive(Default)]
struct Book {
    answers: HashMap<String, (u16, String)>,
    seen: Vec<Seen>,
    held: HashSet<String>,
}

/// A local conversation service and call controller on loopback. It answers by path with the status and body it was given
/// (404 with no body where it was given none), records every request, and keeps a held path unanswered until it is released.
/// On one path a resolve and a subscribe tell apart by the body, and an answer is set under `path#resolve` or `path#subscribe`
/// for each; a join is told by its own path. An answer under the plain path serves the kinds that have none of their own.
pub struct MeetingService {
    base: String,
    book: Arc<Mutex<Book>>,
    wake: Arc<tokio::sync::watch::Sender<u64>>,
}

/// `resolve` for a body with a `meetingData` and no thread, `subscribe` for one with a thread and no call in it, else none.
fn kind_of(body: &str) -> &'static str {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if v["meetingData"].is_object() && v["groupChat"].is_null() {
        "resolve"
    } else if v["groupChat"].is_object() && v["callInvitation"].is_null() {
        "subscribe"
    } else {
        ""
    }
}

impl MeetingService {
    pub async fn start() -> MeetingService {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let book: Arc<Mutex<Book>> = Default::default();
        let wake = Arc::new(tokio::sync::watch::channel(0u64).0);
        let (shared, bell) = (book.clone(), wake.clone());
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let (book, bell) = (shared.clone(), bell.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = tcp.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok()))
                        .unwrap_or(0);
                    while buf.len() < head_end + length {
                        let Ok(n) = tcp.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[head_end..head_end + length]).to_string();
                    let target = head.split_whitespace().nth(1).unwrap_or("/");
                    let path = target.split('?').next().unwrap_or("/").to_string();
                    book.lock().expect("book").seen.push(Seen { path: path.clone(), head, body: body.clone() });
                    let mut changes = bell.subscribe();
                    while book.lock().expect("book").held.contains(&path) {
                        if changes.changed().await.is_err() {
                            return;
                        }
                    }
                    let (status, text) = {
                        let book = book.lock().expect("book");
                        let kind = kind_of(&body);
                        let own = (!kind.is_empty()).then(|| book.answers.get(&format!("{path}#{kind}"))).flatten();
                        own.or_else(|| book.answers.get(&path)).cloned().unwrap_or((404, String::new()))
                    };
                    let _ = tcp.write_all(format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes()).await;
                });
            }
        });
        MeetingService { base, book, wake }
    }

    /// The URL of `path` on this service.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Answers `key` (a path, or `path#resolve` or `path#subscribe`) with `status` and `body`.
    pub fn answer(&self, key: &str, status: u16, body: &Value) {
        self.book.lock().expect("book").answers.insert(key.to_string(), (status, body.to_string()));
    }

    /// Keeps the requests to `path` unanswered, but recorded, until `release`.
    pub fn hold(&self, path: &str) {
        self.book.lock().expect("book").held.insert(path.to_string());
    }

    pub fn release(&self, path: &str) {
        self.book.lock().expect("book").held.remove(path);
        self.wake.send_modify(|n| *n += 1);
    }

    /// The requests received on `path`, oldest first.
    pub fn seen(&self, path: &str) -> Vec<Seen> {
        self.book.lock().expect("book").seen.iter().filter(|s| s.path == path).cloned().collect()
    }

    /// The answer to a resolve: the ids of the meeting and the links of the conversation the resolve made.
    pub fn conversation_answer(&self) -> Value {
        json!({
            "activeModalities": { "groupChat": { "threadId": THREAD } },
            "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER },
            "links": { "leave": self.url("/resolver/leave") },
        })
    }

    /// The answer to a subscribe: the controller, the links, a roster snapshot and the thread.
    pub fn subscribed_answer(&self) -> Value {
        json!({
            "conversationController": self.url("/controller"),
            "links": { "leave": self.url("/subscription/leave"), "notificationLinks": self.url("/subscription/notify") },
            "roster": delta(1, &[(ORGANIZER, member("Organizer", 1))]),
            "activeModalities": { "groupChat": { "threadId": THREAD } },
        })
    }

    /// The answer to a join: the links of the joined conversation and a roster snapshot that lists this client in the
    /// lobby or in the meeting.
    pub fn joined_answer(&self, in_lobby: bool) -> Value {
        let own = if in_lobby { waiting("Sam", 2) } else { member("Sam", 2) };
        json!({
            "links": { "leave": self.url("/joined/leave"), "updateEndpointState": self.url("/joined/state") },
            "roster": delta(2, &[(ORGANIZER, member("Organizer", 1)), (OWN, own)]),
        })
    }
}
