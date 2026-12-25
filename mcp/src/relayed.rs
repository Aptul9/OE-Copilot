//! Outlook mailboxes whose Microsoft sign-in stays on a computer with a Teams relay. TeamsRelay lists them and passes
//! each request on to that computer, which asks Outlook with its own token (GET /api/mail/accounts and POST
//! /api/mail/request at the origin of the relay address, with the same token as /mcp): this server never sees a token of
//! theirs. A mailbox the OE Copilot agent has, signed in or not, is never taken from a relay.

use crate::gateway::Gateway;
use crate::teams::Teams;
use crate::{Error, Result, http_client};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the lists are kept: a computer that goes away is seen by the request itself.
const LIST_FOR: Duration = Duration::from_secs(5);
const OWNED_FOR: Duration = Duration::from_secs(60);
const LIST_WAIT: Duration = Duration::from_secs(5);
/// TeamsRelay gives a computer 120 s.
const REQUEST_WAIT: Duration = Duration::from_secs(130);
/// The 48 MiB TeamsRelay lets through.
const MAX_ANSWER: usize = 49 * 1024 * 1024;
/// Everflow waits 90 s for all its mailboxes together: one that is slow must not spend the time of the others.
pub const READ_WAIT: Duration = Duration::from_secs(25);

#[derive(Clone, Debug, PartialEq)]
pub struct Mailbox {
    pub address: String,
    pub slot: i64,
    /// ok, or why it cannot be read now: offline, signin, failed
    pub status: String,
    pub message: String,
}

type Kept<T> = Mutex<Option<(Instant, T)>>;

pub struct Relayed {
    base: url::Url,
    token: String,
    agent: Gateway,
    list: Kept<std::result::Result<Vec<Mailbox>, ()>>,
    /// the last list TeamsRelay gave, for while it does not answer
    last: Mutex<Vec<Mailbox>>,
    owned: Kept<Vec<String>>,
}

/// What goes down to the computer of a mailbox.
pub struct Ask<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<Payload<'a>>,
}

pub enum Payload<'a> {
    Json(&'a Value),
    Bytes(&'a [u8]),
}

fn kept<T: Clone>(k: &Kept<T>, age: Duration) -> Option<T> {
    k.lock().expect("kept").as_ref().filter(|(at, _)| at.elapsed() < age).map(|(_, v)| v.clone())
}

fn keep<T>(k: &Kept<T>, v: T) {
    *k.lock().expect("kept") = Some((Instant::now(), v));
}

impl Relayed {
    pub fn new(teams: &Teams, agent: Gateway) -> Self {
        Relayed { base: teams.url.clone(), token: teams.token.clone(), agent, list: Default::default(), last: Default::default(), owned: Default::default() }
    }

    /// The key of the agent, which reads calendars through here (http.rs).
    pub fn agent_key(&self) -> &str {
        self.agent.key()
    }

    /// The addresses the agent has: asked every minute, the last known ones while it does not answer.
    async fn owned(&self) -> Result<Vec<String>> {
        if let Some(l) = kept(&self.owned, OWNED_FOR) {
            return Ok(l);
        }
        let r = self.agent.call("/api/communication/accounts", None).await;
        let list = r.as_ref().ok().and_then(|v| v.get("accounts")).and_then(Value::as_array);
        if let Some(l) = list {
            let l: Vec<String> = l.iter().filter_map(|a| a.get("upn").and_then(Value::as_str)).map(str::to_lowercase).collect();
            keep(&self.owned, l.clone());
            return Ok(l);
        }
        let old = self.owned.lock().expect("kept").as_ref().map(|(_, l)| l.clone());
        old.ok_or_else(|| Error::comm("PROVIDER_ERROR", "The OE Copilot agent does not answer: the mailboxes of the relays cannot be told from its own"))
    }

    /// Err: TeamsRelay does not answer. One without this route has no such mailbox.
    async fn fetch(&self) -> std::result::Result<Vec<Mailbox>, ()> {
        let url = self.base.join("/api/mail/accounts").map_err(|_| ())?;
        let r = http_client().get(url).header("Authorization", format!("Bearer {}", self.token)).timeout(LIST_WAIT).send().await.map_err(|_| ())?;
        match r.status().as_u16() {
            200 => {}
            404 => return Ok(vec![]),
            _ => return Err(()),
        }
        let v = crate::json_body(r).await.ok_or(())?;
        let text = |a: &Value, k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let list = v.get("accounts").and_then(Value::as_array).ok_or(())?;
        Ok(list
            .iter()
            .map(|a| Mailbox {
                address: text(a, "address").to_lowercase(),
                slot: a.get("slot").and_then(Value::as_i64).unwrap_or(0),
                status: text(a, "status"),
                message: text(a, "message"),
            })
            .filter(|m| m.address.contains('@'))
            .collect())
    }

    /// The mailboxes, those whose computer is off included. While TeamsRelay does not answer: the ones it had, all failed;
    /// an error when it never said.
    pub async fn mailboxes(&self) -> Result<Vec<Mailbox>> {
        let list = match kept(&self.list, LIST_FOR) {
            Some(l) => l,
            None => {
                let l = self.fetch().await;
                keep(&self.list, l.clone());
                if let Ok(l) = &l {
                    *self.last.lock().expect("last") = l.clone();
                }
                l
            }
        };
        let list = match list {
            Ok(l) => l,
            Err(()) => {
                let last = self.last.lock().expect("last").clone();
                if last.is_empty() {
                    return Err(Error::comm("PROVIDER_ERROR", "TeamsRelay does not answer: the mailboxes of the relays are not known"));
                }
                last.into_iter().map(|m| Mailbox { status: "failed".into(), message: "TeamsRelay does not answer".into(), ..m }).collect()
            }
        };
        if list.is_empty() {
            return Ok(list);
        }
        let owned = self.owned().await?;
        Ok(list.into_iter().filter(|m| !owned.contains(&m.address)).collect())
    }

    pub async fn find(&self, address: &str) -> Result<Option<Mailbox>> {
        Ok(self.mailboxes().await?.into_iter().find(|m| m.address.eq_ignore_ascii_case(address)))
    }

    /// Outlook's status and body; an error when it was not asked or nobody knows what it said.
    pub async fn request(&self, m: &Mailbox, a: &Ask<'_>) -> Result<(u16, String)> {
        let mut o = json!({"account": m.address, "method": a.method, "path": a.path});
        if !a.headers.is_empty() {
            o["headers"] = a.headers.iter().map(|(k, v)| (k.to_lowercase(), json!(v))).collect::<serde_json::Map<_, _>>().into();
        }
        match &a.body {
            Some(Payload::Json(v)) => o["body"] = json!(v.to_string()),
            Some(Payload::Bytes(b)) => {
                use base64::Engine;
                o["bytes"] = json!(base64::engine::general_purpose::STANDARD.encode(b));
            }
            None => {}
        }
        let unknown = |what: &str| Error::comm("PROVIDER_ERROR", format!("{}: {what}; write outcome may be unknown", m.address));
        let url = self.base.join("/api/mail/request").map_err(|_| Error::provider("url"))?;
        let r = http_client()
            .post(url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .timeout(REQUEST_WAIT)
            .body(o.to_string())
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    Error::comm("MAILBOX_OFFLINE", format!("{}: TeamsRelay does not answer. Outlook was not asked", m.address))
                } else {
                    unknown("TeamsRelay gave no answer")
                }
            })?;
        let status = r.status().as_u16();
        let outlook = r.headers().get("x-mail-status").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u16>().ok());
        if let (200, Some(outlook)) = (status, outlook) {
            let body = crate::text_body(r, MAX_ANSWER).await.map_err(|_| unknown("the answer was cut off"))?;
            return Ok((outlook, body));
        }
        let e = crate::json_body(r).await.unwrap_or(Value::Null);
        let text = e.get("error").and_then(Value::as_str).unwrap_or("no reason given");
        Err(match e.get("code").and_then(Value::as_str).unwrap_or("") {
            "offline" | "unknown" => Error::comm(
                "MAILBOX_OFFLINE",
                format!("{}: its computer (Teams account {}) is off or not connected, and its sign-in is only there. Outlook was not asked", m.address, m.slot),
            ),
            "signin" => Error::comm(
                "MAILBOX_SIGN_IN",
                format!("{}: Microsoft asks to sign in again on its computer (Teams account {}). Outlook was not asked", m.address, m.slot),
            ),
            "busy" | "refused" => Error::comm("PROVIDER_ERROR", format!("{}: {text}. Outlook was not asked", m.address)),
            "too_large" if status == 413 => Error::comm("PROVIDER_ERROR", format!("{}: {text}", m.address)),
            _ => unknown(text),
        })
    }

    /// One read in the shape of the agent's /api/communication/read, for Everflow and for the agent's calendars: the JSON
    /// of Outlook, or its status and error code only.
    pub async fn read(&self, m: &Mailbox, body: &Value) -> (u16, String) {
        let fail = |status: u16, why: String| (status, json!({ "errore": why }).to_string());
        let known = body.as_object().is_some_and(|o| o.keys().all(|k| ["account", "path", "prefer"].contains(&k.as_str())));
        let Some(path) = body.get("path").and_then(Value::as_str).filter(|_| known) else { return fail(400, "serve {\"account\": ..., \"path\": ...}".into()) };
        let prefer = body.get("prefer").filter(|p| !p.is_null());
        let headers: Vec<(&str, &str)> = match prefer.map(Value::as_str) {
            None => vec![],
            Some(Some(p)) if p.starts_with("outlook.timezone=\"") => vec![("prefer", p)],
            Some(_) => return fail(400, "prefer ammette solo outlook.timezone=\"Zona\"".into()),
        };
        let ask = Ask { method: "GET", path, headers: &headers, body: None };
        match tokio::time::timeout(READ_WAIT, self.request(m, &ask)).await {
            Err(_) => fail(504, "il PC della casella non ha risposto in tempo".into()),
            Ok(Err(Error::Comm { code: "MAILBOX_OFFLINE", .. })) => fail(503, "il PC della casella è spento o non collegato".into()),
            Ok(Err(Error::Comm { code: "MAILBOX_SIGN_IN", .. })) => fail(409, "accesso Microsoft da rifare sul PC della casella".into()),
            Ok(Err(_)) => fail(502, "Outlook non raggiungibile dal PC della casella".into()),
            Ok(Ok((200..300, text))) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(_)) => (200, text),
                _ => fail(502, "Outlook ha risposto senza un oggetto JSON".into()),
            },
            Ok(Ok((status, text))) => {
                let code = serde_json::from_str::<Value>(&text).ok().and_then(|v| v.pointer("/error/code").and_then(Value::as_str).map(String::from));
                let code = code.filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')).map(|c| format!(" ({c})"));
                fail(if [400, 403, 404, 429].contains(&status) { status } else { 502 }, format!("Outlook HTTP {status}{}", code.unwrap_or_default()))
            }
        }
    }
}
