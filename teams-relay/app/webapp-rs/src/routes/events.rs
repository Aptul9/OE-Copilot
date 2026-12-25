//! GET /api/events: one stream per open app. Every second health, chats, activity, the call log and the messages of the
//! open chat of the selected account with its last open (the account list every 5 s); every 250 ms the calls ringing
//! and in progress in every account of the user. An event goes out only for the parts whose content changed.

use crate::accounts::{JOIN_LIST_BUDGET, JoinTarget, accounts_with_join, join_sample, no_health, slot_health, up_since};
use crate::appdb::{self, Slot};
use crate::auth::{current_user, pick_slot, require_user};
use crate::route;
use crate::server::Route;
use crate::slotdb::SlotReader;
use crate::state::{call_entry, ended_entry, ringing_call};
use crate::web::{Req, Res, now_ms};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::convert::Infallible;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc;

pub fn routes() -> Vec<Route> {
    vec![route!("GET", "/api/events", events)]
}

/// An account whose browser runs now, where a call can ring.
fn runs_browser(s: &Slot) -> bool {
    s.stopped == 0 && (s.check_every == 0 || s.checking > 0) && (s.light == 0 || s.refreshing > 0)
}

/// The calls ringing and in progress in the accounts of a user, one connection per account database for the stream.
#[derive(Default)]
pub struct CallReaders {
    readers: HashMap<i64, SlotReader>,
}

impl CallReaders {
    pub fn ringing(&mut self, slots: &[Slot]) -> Value {
        let now = now_ms() as f64;
        let mut calls = vec![];
        for s in slots {
            if !(runs_browser(s) || (s.light != 0 && s.stopped == 0)) {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = self.readers.entry(s.slot) {
                match SlotReader::try_for_slot(s.slot) {
                    Ok(Some(r)) => {
                        e.insert(r);
                    }
                    _ => continue,
                }
            }
            let r = &self.readers[&s.slot];
            if let Some((caller, since)) = ringing_call(r.call().as_ref(), now) {
                calls.push(json!({ "acc": s.slot, "caller": caller, "since": since }));
            }
            if let Some(entry) = r.in_call().as_ref().and_then(|c| call_entry(s.slot, c, now)) {
                calls.push(entry);
            }
        }
        self.readers.retain(|slot, _| slots.iter().any(|s| s.slot == *slot));
        Value::Array(calls)
    }

    /// The meeting calls that ended in the last seconds in the accounts of a user, from the databases `ringing` just read.
    pub fn ended(&mut self, slots: &[Slot]) -> Value {
        let now = now_ms() as f64;
        Value::Array(slots.iter().filter_map(|s| self.readers.get(&s.slot)?.meeting_end().and_then(|n| ended_entry(s.slot, &n, now))).collect())
    }
}

/// The Join booleans of the accounts of a user as the last sample of this stream saw them.
#[derive(Default)]
struct JoinSample {
    running: bool,
    done: Option<Vec<JoinTarget>>,
}

/// One bounded sample in flight at most: it ends inside `JOIN_LIST_BUDGET` whatever the probes do, and the stream takes its
/// answer on one of its next seconds.
fn start_sample(sample: &Rc<RefCell<JoinSample>>, user_id: &str) {
    if sample.borrow().running {
        return;
    }
    let Ok(slots) = appdb::slots_of(user_id) else { return };
    sample.borrow_mut().running = true;
    let sample = sample.clone();
    tokio::task::spawn_local(async move {
        let seen = join_sample(&slots, tokio::time::Instant::now() + JOIN_LIST_BUDGET).await;
        let mut s = sample.borrow_mut();
        s.done = Some(seen);
        s.running = false;
    });
}

struct Stream {
    tx: mpsc::Sender<Bytes>,
    last: HashMap<&'static str, String>,
}

impl Stream {
    /// false once the client is gone
    async fn send(&mut self, event: &'static str, data: &Value) -> bool {
        let s = crate::js::stringify(data);
        if self.last.get(event) == Some(&s) {
            return true;
        }
        let chunk = format!("event: {event}\ndata: {s}\n\n");
        self.last.insert(event, s);
        self.tx.send(Bytes::from(chunk)).await.is_ok()
    }

    /// The `callend` list goes out when it has something to say or has said something before.
    async fn send_ended(&mut self, ended: &Value) -> bool {
        if ended.as_array().is_some_and(Vec::is_empty) && !self.last.contains_key("callend") {
            return true;
        }
        self.send("callend", ended).await
    }
}

async fn events(req: Req) -> Res {
    let user = require_user(&req)?;
    let owned = appdb::slots_of(&user.id)?;
    let slot = if owned.is_empty() { 0 } else { pick_slot(&owned.iter().map(|s| s.slot).collect::<Vec<_>>(), req.query_param("a").as_deref())? };
    let chat = req.query_param("chat").unwrap_or_default();
    let told = req.query_param("told").as_deref() == Some("1");
    let cookie = req.header("cookie");
    let (tx, mut rx) = mpsc::channel::<Bytes>(64);
    tokio::task::spawn_local(async move {
        let mut st = Stream { tx, last: HashMap::new() };
        let mut reader: Option<SlotReader> = None;
        let mut calls = CallReaders::default();
        let sample: Rc<RefCell<JoinSample>> = Rc::default();
        let mut confirmed: Vec<JoinTarget> = vec![];
        let mut mine = owned;
        let mut ticks: u64 = 0;
        let mut beat = tokio::time::interval(Duration::from_millis(250));
        let mut quarter: u64 = 0;
        loop {
            beat.tick().await;
            if st.tx.is_closed() {
                return;
            }
            let full = quarter.is_multiple_of(4);
            quarter += 1;
            if full {
                ticks += 1;
                let r: Result<bool, crate::web::Error> = async {
                    mine = appdb::slots_of(&user.id)?;
                    let own = if slot != 0 { mine.iter().find(|s| s.slot == slot).cloned() } else { None };
                    if ticks.is_multiple_of(60) {
                        let check = Req {
                            method: "GET".into(),
                            path: "/api/events".into(),
                            query: String::new(),
                            headers: cookie_headers(cookie.as_deref()),
                            body: Bytes::new(),
                            params: vec![],
                            stream_id: None,
                        };
                        let still = current_user(&check)?;
                        if still.is_none() || (slot != 0 && own.is_none()) {
                            return Ok(false);
                        }
                    }
                    let fresh = sample.borrow_mut().done.take();
                    let moved = fresh.is_some_and(|f| {
                        let moved = f != confirmed;
                        confirmed = f;
                        moved
                    });
                    if (ticks % 5 == 1 || moved) && !st.send("accounts", &accounts_with_join(&user.id, &confirmed)?).await {
                        return Ok(false);
                    }
                    if ticks % 5 == 1 {
                        start_sample(&sample, &user.id);
                    }
                    if !st.send("calls", &calls.ringing(&mine)).await || !st.send_ended(&calls.ended(&mine)).await {
                        return Ok(false);
                    }
                    let Some(own) = own else { return Ok(true) };
                    if reader.is_none() {
                        reader = SlotReader::try_for_slot(slot)?;
                    }
                    let push_subs = appdb::count_push_subscriptions(&user.id)?;
                    let h = reader.as_ref().map(|r| r.health(up_since(&own))).unwrap_or_else(|| no_health(&own));
                    let mut h = slot_health(h, &own);
                    crate::js::set(&mut h, "push_subs", Some(json!(push_subs)));
                    if !st.send("health", &Value::Object(h)).await {
                        return Ok(false);
                    }
                    if let Some(r) = &reader {
                        let (chats, activity, log) =
                            (Value::Array(r.chats()), r.activity(), Value::Array(r.call_log().into_iter().map(Value::Object).collect()));
                        let open = if chat.is_empty() { None } else { Some(r.open_of(&chat).unwrap_or(Value::Null)) };
                        let msgs = if chat.is_empty() { None } else { Some(json!({ "chat": chat, "rows": r.messages(&chat), "open": open })) };
                        if !chat.is_empty() && !told && ticks % 10 == 1 {
                            r.mark_viewing(&chat)?;
                        }
                        if !st.send("chats", &chats).await || !st.send("activity", &activity).await || !st.send("calllog", &log).await {
                            return Ok(false);
                        }
                        if let Some(m) = msgs
                            && !st.send("messages", &m).await
                        {
                            return Ok(false);
                        }
                    }
                    if ticks.is_multiple_of(20) && st.tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        return Ok(false);
                    }
                    Ok(true)
                }
                .await;
                match r {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(e) => eprintln!("events: {e}"),
                }
            } else {
                let r: Result<bool, crate::web::Error> = async {
                    if !st.send("calls", &calls.ringing(&mine)).await || !st.send_ended(&calls.ended(&mine)).await {
                        return Ok(false);
                    }
                    if let Some(r) = &reader {
                        if !st.send("chats", &Value::Array(r.chats())).await {
                            return Ok(false);
                        }
                        if !chat.is_empty() {
                            let open = r.open_of(&chat).unwrap_or(Value::Null);
                            let m = json!({ "chat": chat, "rows": r.messages(&chat), "open": open });
                            if !st.send("messages", &m).await {
                                return Ok(false);
                            }
                        }
                    }
                    Ok(true)
                }
                .await;
                match r {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(e) => eprintln!("events: {e}"),
                }
            }
        }
    });
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx).map(|o| o.map(|b| Ok::<_, Infallible>(Frame::data(b)))));
    Ok(hyper::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache, no-transform")
        .header("x-accel-buffering", "no")
        .body(StreamBody::new(stream).boxed_unsync())
        .expect("response"))
}

fn cookie_headers(cookie: Option<&str>) -> hyper::HeaderMap {
    let mut h = hyper::HeaderMap::new();
    if let Some(v) = cookie.and_then(|c| hyper::header::HeaderValue::from_str(c).ok()) {
        h.insert("cookie", v);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::tests::{joinable_slot, sql, state, world};
    use crate::state::key;

    fn view() -> Value {
        json!({ "phase": "lobby", "count": 3, "waiting": 1, "people": [{ "name": "Sam", "muted": true, "lobby": false }, { "name": "Eve", "muted": false, "lobby": true }] })
    }

    #[test]
    fn the_stream_reads_the_meeting_call_and_its_end_from_the_slot_database_and_a_slot_without_one_gives_nothing() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("callreaders");
        let slot = joinable_slot(&w.user);
        let bare = crate::appdb::claim_slot(&w.user, None).expect("a second slot");
        sql(&format!("UPDATE teams_accounts SET light = 1 WHERE slot = {bare}"));
        assert!(SlotReader::try_for_slot(bare).expect("no error").is_none(), "the second slot has no database yet");
        let slots = crate::appdb::slots_of(&w.user).expect("slots");
        let now = now_ms();
        state(slot, key::CALL, &json!({ "caller": "Anna", "since": 7, "seen": now, "ringing": true }).to_string());
        state(slot, key::IN_CALL, &json!({ "caller": "Weekly sync", "since": 1234, "seen": now, "active": true, "muted": true, "meeting": view(), "extra": "dropped" }).to_string());
        state(slot, key::MEETING_END, &json!({ "caller": "Weekly sync", "since": 1234, "end": "left", "seen": now }).to_string());

        let mut readers = CallReaders::default();
        let calls = readers.ringing(&slots);
        assert_eq!(
            calls,
            json!([
                { "acc": slot, "caller": "Anna", "since": 7 },
                { "acc": slot, "caller": "Weekly sync", "since": 1234, "muted": true, "active": true, "meeting": view() },
            ]),
            "the ringing call, then the call in progress with the view of its meeting"
        );
        assert_eq!(readers.ended(&slots), json!([{ "acc": slot, "caller": "Weekly sync", "since": 1234, "end": "left" }]), "the end of the meeting call");

        // an end older than its freshness, a word outside the closed set and a phase that is not a card's
        state(slot, key::MEETING_END, &json!({ "caller": "Weekly sync", "since": 1234, "end": "left", "seen": now - 60_000 }).to_string());
        assert_eq!(readers.ended(&slots), json!([]), "a stale end is not offered");
        state(slot, key::MEETING_END, &json!({ "caller": "Weekly sync", "since": 1234, "end": "gone fishing", "seen": now }).to_string());
        assert_eq!(readers.ended(&slots), json!([]), "an end outside the closed set is not offered");
        state(slot, key::IN_CALL, &json!({ "caller": "Weekly sync", "since": 1234, "seen": now, "active": true, "meeting": { "phase": "ended", "end": "left" } }).to_string());
        let calls = readers.ringing(&slots);
        assert_eq!(calls[1], json!({ "acc": slot, "caller": "Weekly sync", "since": 1234, "active": true }), "an ended session is not a card");
    }
}
