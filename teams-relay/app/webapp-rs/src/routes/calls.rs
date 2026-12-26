//! /api/call/*: answer, hang up, mute and place Teams calls from the app, and who may open the socket of their sound.

use crate::accounts::{JoinTarget, join_confirmed, join_target};
use crate::appdb;
use crate::auth::{SessionUser, require_slot, require_user};
use crate::calling::meeting::{MeetingNote, Target, parse_link};
use crate::commands::{chat_name, queue, queue_once};
use crate::control::InputError;
use crate::route;
use crate::server::Route;
use crate::slotdb::{SlotReader, with_slot, with_slot_or};
use crate::state::{in_call_of, key, meeting_key, ringing_call};
use crate::web::{Req, Res, err, json, now_ms};
use serde_json::{Map, Value, json};

pub fn routes() -> Vec<Route> {
    vec![
        route!("POST", "/api/call/answer", answer),
        route!("GET", "/api/call/audio", audio),
        route!("POST", "/api/call/join", join),
        route!("POST", "/api/call/join-link", join_link),
        route!("POST", "/api/call/hangup", hangup),
        route!("POST", "/api/call/mute", mute),
        route!("POST", "/api/call/start", start),
        route!("POST", "/api/meeting", meeting),
    ]
}

const UNAVAILABLE: &str = "This account cannot join meetings.";
const BUSY: &str = "A call rings or is on in this account.";
const EXPIRED: &str = "The meeting check expired: open the chat again.";
const NOT_MEETING: &str = "This chat is not a meeting.";
const NOT_LIVE: &str = "The meeting is not live now.";
const NO_TARGET: &str = "Teams gave no meeting to join from this chat. Paste its link instead.";
const PENDING: &str = "A join is already on its way.";
const NOT_A_LINK: &str = "This is not a Teams meeting link.";
const REBOUND: &str = "The account changed: select it again.";
const CAP: &str = "Too many links are waiting: try again in a minute.";
const MALFORMED: &str = "The link could not be handed over: try again.";
const NO_ANSWER: &str = "The meeting service did not answer: try again.";
const GONE: &str = "The account stopped: try again when it is running.";
const UNREACHABLE: &str = "The meeting service is not reachable.";

/// The status and the fixed text of a refusal.
type Refusal = (u16, &'static str);

fn refusal((status, text): Refusal) -> crate::web::Error {
    err(status, text)
}

/// The guard of the three meeting routes: `a` must be present and an account of the user above 0, else 400. It never falls
/// back on the first account, as `require_slot` does: a join from the wrong account is not a default to offer.
fn explicit_slot(req: &Req) -> Res<(SessionUser, i64)> {
    let u = require_user(req)?;
    let named = req.query_param("a").filter(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit())).and_then(|a| a.parse::<i64>().ok()).filter(|n| *n > 0);
    match named {
        Some(n) if appdb::slots_of(&u.id)?.iter().any(|s| s.slot == n) => Ok((u, n)),
        _ => Err(err(400, "Missing or invalid account")),
    }
}

/// The account when its row lets a worker join and its database says Join is on.
fn join_target_of(slot: i64) -> Res<Option<JoinTarget>> {
    Ok(appdb::slot_row(slot)?.as_ref().and_then(join_target))
}

/// What the routes read of an account before they decide.
struct Read {
    busy: bool,
    kind: String,
    note: MeetingNote,
    pending: Vec<Map<String, Value>>,
}

/// The joins that are queued or running on the account.
fn pending_joins(r: &SlotReader) -> Vec<Map<String, Value>> {
    r.all("SELECT id, type, arg1, arg2, status FROM commands WHERE type IN ('join', 'joinlink') AND status IN ('pending', 'running') ORDER BY id", [])
}

/// A call rings or is on in the account.
fn busy_at(r: &SlotReader, now_ms: f64) -> bool {
    ringing_call(r.call().as_ref(), now_ms).is_some() || in_call_of(r.in_call().as_ref(), now_ms).is_some()
}

fn read(slot: i64, chat: Option<&str>, now_ms: f64) -> Res<Read> {
    let empty = Read { busy: false, kind: String::new(), note: MeetingNote::parse(None), pending: vec![] };
    with_slot_or(
        slot,
        |r| {
            let busy = busy_at(r, now_ms);
            let kind = chat
                .and_then(|name| r.chats().into_iter().find(|c| c.get("name").and_then(Value::as_str) == Some(name)))
                .and_then(|c| c.get("kind").and_then(Value::as_str).map(String::from))
                .unwrap_or_default();
            let note = MeetingNote::parse(chat.and_then(|c| r.raw(&meeting_key(c))).as_deref());
            Ok(Read { busy, kind, note, pending: pending_joins(r) })
        },
        empty,
    )
}

/// The first thing that is wrong with a join of a chat, in this order: the account, the chat, a call on, the note (fresh,
/// live, with a target) and the handle. A handle the fresh note issued for an account that can no longer join is expired.
fn join_check(row: Option<&JoinTarget>, kind: &str, busy: bool, note: &MeetingNote, obs: &str, now_s: f64) -> Result<(), Refusal> {
    if row.is_none() {
        let issued = note.fresh(now_s) && !obs.is_empty() && note.obs == obs;
        return Err((409, if issued { EXPIRED } else { UNAVAILABLE }));
    }
    if kind != "meeting" {
        return Err((409, NOT_MEETING));
    }
    if busy {
        return Err((409, BUSY));
    }
    if !note.fresh(now_s) {
        return Err((409, EXPIRED));
    }
    if !note.live {
        return Err((409, NOT_LIVE));
    }
    if !note.ok {
        return Err((409, NO_TARGET));
    }
    if obs.is_empty() || note.obs != obs {
        return Err((409, EXPIRED));
    }
    Ok(())
}

/// The first thing that is wrong with a join by link: the account, a call on, a join on its way, then the grammar (400).
fn link_check(row: Option<&JoinTarget>, busy: bool, pending: bool, link: &str) -> Result<Target, Refusal> {
    if row.is_none() {
        return Err((409, UNAVAILABLE));
    }
    if busy {
        return Err((409, BUSY));
    }
    if pending {
        return Err((409, PENDING));
    }
    parse_link(link).ok_or((400, NOT_A_LINK))
}

/// Ok(Some(id)) when the one join on its way is this very join (as `queue_once` would answer), Ok(None) when none is, a 409
/// when another is.
fn pending_verdict(pending: &[Map<String, Value>], kind: &str, arg1: &str, arg2: &str) -> Res<Option<i64>> {
    let same = |p: &Map<String, Value>| {
        let text = |k: &str| p.get(k).and_then(Value::as_str);
        text("type") == Some(kind) && text("arg1") == Some(arg1) && text("arg2") == Some(arg2) && text("status") == Some("pending")
    };
    match pending {
        [] => Ok(None),
        [one] if kind == "join" && same(one) => Ok(one.get("id").and_then(Value::as_i64)),
        _ => Err(err(409, PENDING)),
    }
}

fn queued(id: i64) -> Res {
    json(json!({ "ok": true, "id": id, "desktop": Value::Null }))
}

/// {name}: the observation of a meeting chat. The account must be able to join now, which only its host can say: the row of
/// the chat is answered as it is, and one read is queued when it is due and none is on its way.
async fn meeting(req: Req) -> Res {
    let (_, slot) = explicit_slot(&req)?;
    let b = req.json()?;
    let name = chat_name(b.get("name"))?;
    let now = now_ms() as f64;
    let row = join_target_of(slot)?;
    let seen = read(slot, Some(&name), now)?;
    let Some(row) = row else { return Err(err(409, UNAVAILABLE)) };
    if seen.busy {
        return Err(err(409, BUSY));
    }
    if !join_confirmed(&row).await {
        return Err(err(409, UNAVAILABLE));
    }
    let now_s = now / 1000.0;
    if seen.note.due(now_s) && with_slot(slot, |r| Ok(r.pending_command("meeting", &name)))? == 0 {
        queue_once(slot, "meeting", &name, "")?;
    }
    json(seen.note.public(now_s))
}

/// {name, obs}: joins the meeting of a chat the phone showed with this handle.
async fn join(req: Req) -> Res {
    let (_, slot) = explicit_slot(&req)?;
    let b = req.json()?;
    let name = chat_name(b.get("name"))?;
    let Some(Value::String(obs)) = b.get("obs") else { return Err(err(400, "Missing obs")) };
    let now = now_ms() as f64;
    let row = join_target_of(slot)?;
    let seen = read(slot, Some(&name), now)?;
    join_check(row.as_ref(), &seen.kind, seen.busy, &seen.note, obs, now / 1000.0).map_err(refusal)?;
    let Some(row) = row else { return Err(err(409, UNAVAILABLE)) };
    let args = crate::js::stringify(&json!({ "obs": obs, "owner": row.owner, "epoch": row.epoch }));
    if let Some(id) = pending_verdict(&seen.pending, "join", &name, &args)? {
        return queued(id);
    }
    if !join_confirmed(&row).await {
        return Err(err(409, EXPIRED));
    }
    // no await between the look at the call and the joins on their way and the queue: nobody can slip one in
    let id = match with_slot(slot, |r| {
        if busy_at(r, now_ms() as f64) {
            return Err(err(409, BUSY));
        }
        pending_verdict(&pending_joins(r), "join", &name, &args)
    })? {
        Some(id) => id,
        None => queue_once(slot, "join", &name, &args)?,
    };
    queued(id)
}

/// The refusal of a handoff as a reply: a fixed text for each reason, and nothing of the body or the socket.
fn input_refusal(e: InputError) -> crate::web::Error {
    match e {
        InputError::Refused("rebound") => err(409, REBOUND),
        InputError::Refused("cap") => err(409, CAP),
        InputError::Refused("malformed") | InputError::Malformed => err(409, MALFORMED),
        InputError::Refused("timeout") => err(409, NO_ANSWER),
        InputError::Refused("gone") => err(409, GONE),
        InputError::Refused(_) => err(409, UNAVAILABLE),
        InputError::Transport(_) => err(503, UNREACHABLE),
    }
}

/// Hands the link to the host through the supervisor, and only once the host accepted it queues `joinlink` with the id of
/// the input. For an account on another computer the link stays here, for its relay to fetch. When the queue fails, or a
/// call or another join got there first, the input is revoked.
async fn queue_link_join(slot: i64, link: &str) -> Res<i64> {
    let target = join_target_of(slot)?.ok_or_else(|| err(409, UNAVAILABLE))?;
    let (id, req) = (crate::control::hex(16), crate::control::hex(8));
    if target.relay {
        if !join_confirmed(&target).await {
            return Err(err(409, UNAVAILABLE));
        }
        crate::relay_join::hold(slot, &target.owner, target.epoch, &id, link);
    } else {
        crate::control::join_input(slot, &id, &req, link, &target.owner, target.epoch).await.map_err(input_refusal)?;
    }
    let queued = (|| -> Res<i64> {
        let seen = read(slot, None, now_ms() as f64)?;
        if seen.busy {
            return Err(err(409, BUSY));
        }
        if !seen.pending.is_empty() {
            return Err(err(409, PENDING));
        }
        queue(slot, "joinlink", "", &crate::js::stringify(&json!({ "input": id, "owner": target.owner, "epoch": target.epoch })))
    })();
    if queued.is_err() {
        if target.relay {
            crate::relay_join::revoke(slot, &id);
        } else {
            crate::control::join_revoke(slot, &id, &req).await;
        }
    }
    queued
}

/// {link}: joins a meeting by its pasted link; the link goes to the supervisor in the body of one request and nowhere else.
async fn join_link(req: Req) -> Res {
    let (_, slot) = explicit_slot(&req)?;
    let b = req.json()?;
    let Some(Value::String(link)) = b.get("link") else { return Err(err(400, "Missing link")) };
    let now = now_ms() as f64;
    let row = join_target_of(slot)?;
    let seen = read(slot, None, now)?;
    link_check(row.as_ref(), seen.busy, !seen.pending.is_empty(), link).map_err(refusal)?;
    queued(queue_link_join(slot, link).await?)
}

fn call_audio(slot: i64) -> Res<bool> {
    with_slot(slot, |r| Ok(r.state(key::CALL_AUDIO, json!(0)) == json!(1)))
}

/// The sound goes to the app: an account on another computer, or a light account whose relay of the sound runs.
fn audio_to_app(slot: i64) -> Res<bool> {
    Ok(appdb::slot_row(slot)?.is_some_and(|s| s.relay != 0) || call_audio(slot)?)
}

/// {since}: the call ringing now, by when it started ringing.
async fn answer(req: Req) -> Res {
    let (_, slot) = require_slot(&req)?;
    let b = req.json()?;
    let since = b
        .get("since")
        .and_then(Value::as_f64)
        .filter(|s| s.fract() == 0.0 && *s > 0.0 && *s <= 9_007_199_254_740_991.0)
        .ok_or_else(|| err(400, "Missing call"))?;
    let ringing = with_slot(slot, |r| Ok(ringing_call(r.call().as_ref(), now_ms() as f64)))?;
    let Some((caller, ring_since)) = ringing.filter(|(_, s)| s.as_f64() == Some(since)) else { return Err(err(409, "Call no longer ringing")) };
    let relay = audio_to_app(slot)?;
    let args = if relay && b.get("audio") == Some(&Value::Bool(true)) { json!({ "since": ring_since, "audio": true }) } else { json!({ "since": ring_since }) };
    let id = queue_once(slot, "answer", &caller, &crate::js::stringify(&args))?;
    json(json!({ "ok": true, "id": id, "desktop": if relay { Value::Null } else { json!(crate::config::desktop_url_of(slot)) } }))
}

/// Who may open the socket of the sound of a call: the relay by its token, or the page of the owner by its session from
/// the site of the app only. (slot, side)
pub fn audio_side(req: &Req) -> Res<(i64, &'static str)> {
    if req.headers.contains_key("authorization") {
        let a = req.query_param("a").unwrap_or_default();
        let slot = crate::js::number(Some(&Value::String(a.clone())));
        let slot = if req.query_param("a").is_none() { 0.0 } else { slot };
        if slot.fract() == 0.0 && slot > 0.0 && slot <= 9_007_199_254_740_991.0 && !req.headers.contains_key("origin") {
            let slot = slot as i64;
            if let Some(row) = appdb::slot_row(slot)?
                && row.light != 0
                && row.stopped == 0
                && call_audio(slot)?
            {
                let file = crate::config::data_dir().join(slot.to_string()).join("calling-audio-token");
                if let Ok(expected) = std::fs::read_to_string(file) {
                    let expected = expected.trim();
                    let auth = req.header("authorization").unwrap_or_default();
                    let got = auth.strip_prefix("Bearer ").unwrap_or(&auth);
                    if expected.len() >= 32 && got.len() == expected.len() && got.bytes().zip(expected.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0 {
                        return Ok((slot, "relay"));
                    }
                }
            }
        }
        return Ok((crate::relay::require_relay(req)?.slot, "relay"));
    }
    let app = url::Url::parse(&crate::config::app_url()).map(|u| u.origin().ascii_serialization()).unwrap_or_default();
    if req.header("origin").as_deref() != Some(app.as_str()) {
        return Err(err(403, "Not from the app"));
    }
    let (_, slot) = require_slot(req)?;
    if !audio_to_app(slot)? {
        return Err(err(409, "The sound of this account goes through its remote desktop"));
    }
    Ok((slot, "app"))
}

async fn audio(req: Req) -> Res {
    let (slot, side) = audio_side(&req)?;
    json(json!({ "slot": slot, "side": side }))
}

async fn hangup(req: Req) -> Res {
    let (_, slot) = require_slot(&req)?;
    let call = with_slot(slot, |r| Ok(in_call_of(r.in_call().as_ref(), now_ms() as f64)))?;
    let Some((caller, _, _)) = call else { return Err(err(409, "No call in progress")) };
    json(json!({ "ok": true, "id": queue_once(slot, "hangup", &caller, "")? }))
}

/// {on}: Teams' own mute of the call in progress.
async fn mute(req: Req) -> Res {
    let (_, slot) = require_slot(&req)?;
    let b = req.json()?;
    let Some(on) = b.get("on").and_then(Value::as_bool) else { return Err(err(400, "Missing mute state")) };
    let call = with_slot(slot, |r| Ok(in_call_of(r.in_call().as_ref(), now_ms() as f64)))?;
    let Some((caller, _, _)) = call else { return Err(err(409, "No call in progress")) };
    json(json!({ "ok": true, "id": queue_once(slot, "mute", &caller, &crate::js::stringify(&json!({ "on": on })))? }))
}

/// {name}: a Teams audio call to the person of that 1:1 chat, while no call rings or runs on the account.
async fn start(req: Req) -> Res {
    let (_, slot) = require_slot(&req)?;
    let b = req.json()?;
    let name = chat_name(b.get("name"))?;
    let now = now_ms() as f64;
    let (busy, kind) = with_slot(slot, |r| {
        let busy = ringing_call(r.call().as_ref(), now).is_some() || in_call_of(r.in_call().as_ref(), now).is_some();
        let kind = r
            .chats()
            .into_iter()
            .find(|c| c.get("name").and_then(Value::as_str) == Some(name.as_str()))
            .and_then(|c| c.get("kind").and_then(Value::as_str).map(String::from))
            .unwrap_or_default();
        Ok((busy, kind))
    })?;
    if busy {
        return Err(err(409, "A call is on: end it first"));
    }
    if kind != "one" || name.to_lowercase().contains("(you)") {
        return Err(err(409, "Only a 1:1 chat can be called"));
    }
    let relay = audio_to_app(slot)?;
    let arg2 = if relay && b.get("audio") == Some(&Value::Bool(true)) { crate::js::stringify(&json!({ "audio": true })) } else { String::new() };
    let id = queue_once(slot, "call", &name, &arg2)?;
    json(json!({ "ok": true, "id": id, "desktop": if relay { Value::Null } else { json!(crate::config::desktop_url_of(slot)) } }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::tests::{Answer, Standin, World, accept, joinable_slot, refuse, reply, request, restore_slot, set_env, slot_sql, sql, state, world, Reply};
    use crate::agent::testing::run;
    use crate::slotdb::{open_store, slot_db_path};
    use crate::state::meeting_key;
    use serde_json::Map;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    const LINK: &str = "https://teams.microsoft.com/meet/123456789012?p=abc123";
    const CHAT: &str = "Weekly sync";
    const OBS: &str = "0123456789abcdef";
    const OTHER_OBS: &str = "fedcba9876543210";
    const MARKER: &str = "LeakMarker77Zq";

    fn fixture() -> Value {
        serde_json::from_str(include_str!("meeting-replies.json")).expect("fixture")
    }

    /// The status and the body of a row of the fixture, by its id.
    fn row(f: &Value, id: &str) -> (u16, Value) {
        for route in f["routes"].as_object().expect("routes").values() {
            for list in ["success", "refusals"] {
                if let Some(r) = route[list].as_array().expect("rows").iter().find(|r| r["id"] == id) {
                    return (r["status"].as_u64().expect("status") as u16, r["body"].clone());
                }
            }
        }
        panic!("no row {id}");
    }

    /// The `detail` of a refusal row.
    fn detail(f: &Value, id: &str) -> String {
        row(f, id).1["detail"].as_str().expect("detail").to_string()
    }

    fn same(r: &Reply, f: &Value, id: &str) {
        let (status, body) = row(f, id);
        assert_eq!((r.status, &r.body), (status, &body), "{id}");
    }

    fn boxed<'a>(f: impl Fn() + 'a) -> Box<dyn Fn() + 'a> {
        Box::new(f)
    }

    fn owned(r: Result<(), Refusal>) -> Result<(), (u16, String)> {
        r.map_err(|(status, text)| (status, text.to_string()))
    }

    /// The text of any reply, error or marker the fixture lists as forbidden.
    fn clean(r: &Reply, f: &Value) {
        let text = format!("{} {}", r.body, r.error);
        for n in f["must_not_contain"].as_array().expect("list").iter().map(|v| v.as_str().expect("text")).chain([MARKER]) {
            assert!(!text.contains(n), "{n} is in {text}");
        }
    }

    /// Where in the database file or its `-wal` any of the texts is.
    fn db_holds(slot: i64, needles: &[&str]) -> Vec<String> {
        let main = slot_db_path(slot);
        let wal = PathBuf::from(format!("{}-wal", main.display()));
        let app = PathBuf::from(crate::config::app_db());
        let mut hits = vec![];
        for file in [main, wal, app] {
            let Ok(bytes) = std::fs::read(&file) else { continue };
            for n in needles {
                if bytes.windows(n.len()).any(|x| x == n.as_bytes()) {
                    hits.push(format!("{}: {n}", file.display()));
                }
            }
        }
        hits
    }

    /// One account that can join, behind a supervisor stand-in.
    struct Env<'a> {
        w: &'a World,
        s: Standin,
        slot: i64,
        sock: String,
    }

    impl<'a> Env<'a> {
        fn new(w: &'a World) -> Env<'a> {
            let sock = crate::config::control_socket();
            let s = Standin::start(Path::new(&sock), accept());
            let slot = joinable_slot(&w.user);
            let env = Env { w, s, slot, sock };
            env.reset();
            env
        }

        /// The account as `joinable_slot` made it, no command, no call, a meeting chat and a fresh note of it, the
        /// next command id 4242, the supervisor accepting everything.
        fn reset(&self) {
            set_env("CONTROL_SOCKET", &self.sock);
            restore_slot(&self.w.user, self.slot);
            state(self.slot, key::CALL_AUDIO, "1");
            self.s.answer_with(accept());
            self.s.heard.borrow_mut().clear();
            slot_sql(
                self.slot,
                &format!(
                    "DELETE FROM commands; DELETE FROM sqlite_sequence WHERE name = 'commands'; \
                     INSERT INTO commands(id, ts, type, arg1, arg2) VALUES (4241, 0, 'seed', '', ''); DELETE FROM commands; \
                     DELETE FROM chats; INSERT INTO chats(name, preview, pos, tm, unread, mention, muted, kind) \
                     VALUES ('{CHAT}', '', 0, '', 0, 0, 0, 'meeting'), ('Anna Rossi', '', 1, '', 0, 0, 0, 'one'); \
                     DELETE FROM state WHERE k IN ('call', 'in_call', 'meeting:{CHAT}')"
                ),
            );
            self.note(5, true, true, OBS);
        }

        /// The note of the chat as the host wrote it `age` seconds ago; its time.
        fn note(&self, age: i64, live: bool, ok: bool, obs: &str) -> i64 {
            let ts = crate::web::now_s() - age;
            state(self.slot, &meeting_key(CHAT), &json!({ "ts": ts, "live": live, "ok": ok, "obs": obs }).to_string());
            ts
        }

        fn commands(&self) -> Vec<Map<String, Value>> {
            let db = open_store(&slot_db_path(self.slot)).unwrap();
            crate::slotdb::rows(&db, "SELECT id, type, arg1, arg2, status FROM commands ORDER BY id", []).unwrap()
        }

        fn call_on(&self) {
            let now = crate::web::now_ms();
            state(self.slot, key::IN_CALL, &json!({ "caller": "Anna Rossi", "since": now, "seen": now, "active": true }).to_string());
        }

        fn pending(&self, kind: &str, arg1: &str, arg2: &str) {
            slot_sql(self.slot, &format!("INSERT INTO commands(ts, type, arg1, arg2) VALUES (0, '{kind}', '{arg1}', '{arg2}')"));
        }

        fn epoch(&self) -> i64 {
            appdb::slot_row(self.slot).unwrap().expect("row").added
        }

        fn a(&self) -> String {
            format!("a={}", self.slot)
        }

        async fn post(&self, route: &str, query: &str, body: &str) -> Reply {
            let req = request(self.w, &format!("/api/{route}"), query, body);
            reply(match route {
                "meeting" => meeting(req).await,
                "call/join" => join(req).await,
                _ => join_link(req).await,
            })
            .await
        }

        async fn read(&self, body: Value) -> Reply {
            self.post("meeting", &self.a(), &body.to_string()).await
        }

        async fn join(&self, name: &str, obs: &str) -> Reply {
            self.post("call/join", &self.a(), &json!({ "name": name, "obs": obs }).to_string()).await
        }

        async fn link(&self, link: &str) -> Reply {
            self.post("call/join-link", &self.a(), &json!({ "link": link }).to_string()).await
        }

        /// Posts while the supervisor holds its answer to the first request of `kind` (`put` or `probe`), runs `during` once
        /// that request is held, then lets the answer go.
        async fn held(&self, kind: &'static str, during: impl FnOnce(), route: &str, body: &str) -> Reply {
            let gate = Rc::new(tokio::sync::Notify::new());
            let g = gate.clone();
            self.s.answer_with(Rc::new(move |_: i64, b: &Value| {
                let held = (kind == "put" && b.get("link").is_some()) || (kind == "probe" && b.get("probe") == Some(&json!(true)));
                if held { Answer::Held(g.clone(), 204, "") } else { Answer::Status(204, "") }
            }));
            let before = self.s.heard.borrow().len();
            let query = self.a();
            let (r, ()) = tokio::join!(self.post(route, &query, body), async {
                self.s.until(before + 1).await;
                during();
                gate.notify_one();
            });
            r
        }

        fn kinds(&self) -> Vec<&'static str> {
            self.s.heard.borrow().iter().map(|h| h.kind()).collect()
        }
    }

    #[test]
    fn the_new_routes_need_an_explicit_owned_account_above_zero() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("explicit");
        run(async {
            let env = Env::new(&w);
            let second = joinable_slot(&w.user);
            let foreign = joinable_slot("someone-else");
            let f = fixture();
            let bodies = [
                ("meeting", "M-R1", json!({ "name": CHAT }).to_string()),
                ("call/join", "J-R1", json!({ "name": CHAT, "obs": OBS }).to_string()),
                ("call/join-link", "L-R1", json!({ "link": LINK }).to_string()),
            ];
            let queries = [
                ("no a", String::new()),
                ("zero", "a=0".to_string()),
                ("foreign", format!("a={foreign}")),
                ("word", format!("a={MARKER}")),
                ("negative", "a=-1".to_string()),
                ("empty", "a=".to_string()),
                ("plus", format!("a=+{}", env.slot)),
                ("space", format!("a=%20{}", env.slot)),
                ("decimal", format!("a={}.0", env.slot)),
                ("unknown", "a=99".to_string()),
                ("two", format!("x=1&a=0&a={}", env.slot)),
            ];
            for (route, id, body) in &bodies {
                let (status, want) = row(&f, id);
                for (label, query) in &queries {
                    let r = env.post(route, query, body).await;
                    assert_eq!((r.status, &r.body), (status, &want), "{route} {label}");
                    clean(&r, &f);
                }
            }
            assert!(env.s.heard.borrow().is_empty(), "nothing reached the supervisor");
            for slot in [env.slot, second, foreign] {
                let db = open_store(&slot_db_path(slot)).unwrap();
                assert!(crate::slotdb::rows(&db, "SELECT id FROM commands", []).unwrap().is_empty(), "nothing queued in slot {slot}");
            }
            // the guard itself: an owned slot above 0 is the account, and no `a` is not the first slot
            let ask = |query: &str| request(&w, "/api/meeting", query, "{}");
            assert_eq!(explicit_slot(&ask(&format!("a={second}"))).expect("owned").1, second);
            assert_eq!(explicit_slot(&ask(&env.a())).expect("owned").1, env.slot);
            let none = ask("");
            match explicit_slot(&none) {
                Err(crate::web::Error::Http(400, text, _)) => assert_eq!(text, detail(&f, "M-R1")),
                other => panic!("{other:?}"),
            }
            assert_eq!(require_slot(&none).expect("first").1, env.slot, "the other guard falls back to the first slot");
            // a request that is not signed in is not an account question
            let mut unsigned = ask(&env.a());
            unsigned.headers.clear();
            assert!(matches!(explicit_slot(&unsigned), Err(crate::web::Error::Http(401, _, _))));
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_chat_join_is_refused_with_the_text_of_the_first_thing_that_is_wrong() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("chatjoin");
        run(async {
            let f = fixture();
            // the cases of join_check, in order
            let target = JoinTarget { slot: 1, owner: "u1".into(), epoch: 5, relay: false };
            let now = 1_800_000_000.0;
            let note = |age: f64, live: bool, ok: bool, obs: &str| MeetingNote { ts: now - age, live, ok, obs: obs.into() };
            let fresh = note(5.0, true, true, OBS);
            let wrong = |id: &str| Err((row(&f, id).0, detail(&f, id)));
            let check = |row: Option<&JoinTarget>, kind: &str, busy: bool, n: &MeetingNote, obs: &str| owned(join_check(row, kind, busy, n, obs, now));
            assert_eq!(check(None, "meeting", false, &fresh, OTHER_OBS), wrong("J-R2"), "an account that cannot join");
            assert_eq!(check(None, "meeting", false, &fresh, ""), wrong("J-R2"), "an empty obs is no handle");
            assert_eq!(check(None, "meeting", false, &note(200.0, true, true, OBS), OBS), wrong("J-R2"), "a handle that is not fresh");
            assert_eq!(check(None, "meeting", false, &note(5.0, true, false, ""), ""), wrong("J-R2"));
            assert_eq!(check(None, "meeting", false, &fresh, OBS), wrong("J-R3"), "a handle held, and the account can no longer join");
            assert_eq!(check(None, "one", true, &fresh, OBS), wrong("J-R3"));
            assert_eq!(check(Some(&target), "one", false, &fresh, OBS), wrong("J-R5"));
            assert_eq!(check(Some(&target), "", false, &fresh, OBS), wrong("J-R5"));
            assert_eq!(check(Some(&target), "one", true, &fresh, OBS), wrong("J-R5"), "the chat before the call");
            assert_eq!(check(Some(&target), "meeting", true, &fresh, OBS), wrong("J-R4"));
            assert_eq!(check(Some(&target), "meeting", true, &note(500.0, false, false, ""), ""), wrong("J-R4"));
            let none = MeetingNote { ts: 0.0, live: false, ok: false, obs: String::new() };
            assert_eq!(check(Some(&target), "meeting", false, &none, OBS), wrong("J-R6c"));
            assert_eq!(check(Some(&target), "meeting", false, &note(121.0, true, true, OBS), OBS), wrong("J-R6c"));
            assert_eq!(check(Some(&target), "meeting", false, &note(120.0, true, true, OBS), OBS), Ok(()), "two minutes still count");
            assert_eq!(check(Some(&target), "meeting", false, &note(5.0, false, true, OBS), OBS), wrong("J-R6a"));
            assert_eq!(check(Some(&target), "meeting", false, &note(5.0, false, false, ""), OTHER_OBS), wrong("J-R6a"));
            assert_eq!(check(Some(&target), "meeting", false, &note(5.0, true, false, ""), OBS), wrong("J-R6b"));
            assert_eq!(check(Some(&target), "meeting", false, &fresh, ""), wrong("J-R7b"));
            assert_eq!(check(Some(&target), "meeting", false, &fresh, OTHER_OBS), wrong("J-R7b"));
            assert_eq!(check(Some(&target), "meeting", false, &fresh, "0123456789ABCDEF"), wrong("J-R7b"));
            assert_eq!(check(Some(&target), "meeting", false, &fresh, OBS), Ok(()));
            assert_eq!(check(Some(&target), "meeting", false, &note(0.0, true, true, OBS), OBS), Ok(()), "an unchanged refresh keeps the obs with a later time");
            // an empty obs never matches, even an empty one the note holds
            assert_eq!(check(Some(&target), "meeting", false, &note(5.0, true, true, ""), ""), wrong("J-R7b"));

            // through the route: a malformed request is a 400, a refusal of the state a 409, the body is {detail: text}
            let env = Env::new(&w);
            let name_too_long = "n".repeat(201);
            let malformed = [
                ("J-R10", "{".to_string()),
                ("J-R10", "[1]".to_string()),
                ("J-R10", String::new()),
                ("J-R11", json!({ "obs": OBS }).to_string()),
                ("J-R11", json!({ "name": 5, "obs": OBS }).to_string()),
                ("J-R11", json!({ "name": "  ", "obs": OBS }).to_string()),
                ("J-R11", json!({ "name": name_too_long, "obs": OBS }).to_string()),
                ("J-R7a", json!({ "name": CHAT }).to_string()),
                ("J-R7a", json!({ "name": CHAT, "obs": 5 }).to_string()),
                ("J-R7a", json!({ "name": CHAT, "obs": null }).to_string()),
            ];
            for (id, body) in &malformed {
                let r = env.post("call/join", &env.a(), body).await;
                same(&r, &f, id);
                assert_eq!(r.status, 400);
                assert_eq!(r.body.as_object().expect("body").keys().collect::<Vec<_>>(), ["detail"]);
            }
            assert!(env.commands().is_empty() && env.s.heard.borrow().is_empty());

            let refused = [
                ("J-R5", boxed(|| ()), "Anna Rossi", OBS),
                ("J-R4", boxed(|| env.call_on()), CHAT, OBS),
                ("J-R6a", boxed(|| {
                    env.note(5, false, false, "");
                }), CHAT, OBS),
                ("J-R6b", boxed(|| {
                    env.note(5, true, false, "");
                }), CHAT, OBS),
                ("J-R6c", boxed(|| slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'")), CHAT, OBS),
                ("J-R7b", boxed(|| ()), CHAT, OTHER_OBS),
                ("J-R7b", boxed(|| ()), CHAT, ""),
                ("J-R2", boxed(|| sql(&format!("UPDATE teams_accounts SET shared_account = 'acct' WHERE slot = {}", env.slot))), CHAT, OTHER_OBS),
            ];
            for (id, setup, name, obs) in refused {
                env.reset();
                setup();
                let r = env.join(name, obs).await;
                same(&r, &f, id);
                assert_eq!(r.status, 409);
                assert!(env.commands().is_empty(), "{id}: nothing queued");
                assert!(env.s.heard.borrow().is_empty(), "{id}: no probe before the checks pass");
            }

            // a live probe that fails, for a handle the note issued
            env.reset();
            env.s.answer_with(refuse("unsupported"));
            let r = env.join(CHAT, OBS).await;
            same(&r, &f, "J-R3");
            assert!(env.commands().is_empty());
            assert_eq!(env.kinds(), ["probe"]);

            // a cold row answers the empty note and queues one read; asked again it queues no second one
            env.reset();
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            for _ in 0..2 {
                let r = env.read(json!({ "name": CHAT })).await;
                assert_eq!((r.status, r.body), (200, json!({ "live": false, "ok": false, "ts": 0, "obs": "" })));
            }
            let queued = env.commands();
            assert_eq!(queued.len(), 1);
            assert_eq!((queued[0]["type"].as_str(), queued[0]["arg1"].as_str()), (Some("meeting"), Some(CHAT)));
            // a read that is running is a read on its way: asked again, there is still one row
            slot_sql(env.slot, "UPDATE commands SET status = 'running'");
            let r = env.read(json!({ "name": CHAT })).await;
            assert_eq!((r.status, r.body), (200, json!({ "live": false, "ok": false, "ts": 0, "obs": "" })));
            assert_eq!(env.commands().len(), 1);

            // the obs of the row joins, and keeps joining after an unchanged refresh with a later time
            env.reset();
            env.note(40, true, true, OBS);
            let first = env.join(CHAT, OBS).await;
            assert_eq!((first.status, &first.body), (200, &json!({ "ok": true, "id": 4242, "desktop": null })));
            let queued = env.commands();
            assert_eq!(queued.len(), 1);
            assert_eq!((queued[0]["type"].as_str(), queued[0]["arg1"].as_str()), (Some("join"), Some(CHAT)));
            assert_eq!(queued[0]["arg2"].as_str(), Some(format!(r#"{{"obs":"{OBS}","owner":"{}","epoch":{}}}"#, w.user, env.epoch()).as_str()));
            env.note(1, true, true, OBS);
            let again = env.join(CHAT, OBS).await;
            assert_eq!((again.status, &again.body), (200, &json!({ "ok": true, "id": 4242, "desktop": null })), "the same command, as answer and hangup do");
            assert_eq!(env.commands().len(), 1);

            // a different join on its way
            for (kind, arg2) in [("join", format!(r#"{{"obs":"{OTHER_OBS}","owner":"x","epoch":1}}"#)), ("joinlink", r#"{"input":"abc","owner":"x","epoch":1}"#.to_string())] {
                env.reset();
                env.pending(kind, if kind == "join" { CHAT } else { "" }, &arg2);
                let r = env.join(CHAT, OBS).await;
                same(&r, &f, "J-R8");
                assert_eq!(env.commands().len(), 1, "{kind}: nothing added");
            }

            // the identical join that is already running is a join on its way, not the pending command that answers with its id
            env.reset();
            assert_eq!(env.join(CHAT, OBS).await.status, 200);
            slot_sql(env.slot, "UPDATE commands SET status = 'running'");
            let r = env.join(CHAT, OBS).await;
            same(&r, &f, "J-R8");
            assert_eq!(env.commands().len(), 1);

            // a call that starts while the probe is held is seen when the join is queued
            env.reset();
            let r = env.held("probe", || env.call_on(), "call/join", &json!({ "name": CHAT, "obs": OBS }).to_string()).await;
            same(&r, &f, "J-R4");
            assert!(env.commands().is_empty());
            assert_eq!(env.kinds(), ["probe"]);
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_link_join_is_refused_with_the_text_of_the_first_thing_that_is_wrong_and_never_echoes_the_input() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("linkjoin");
        run(async {
            let f = fixture();
            let target = JoinTarget { slot: 1, owner: "u1".into(), epoch: 5, relay: false };
            let wrong = |id: &str| Err((row(&f, id).0, detail(&f, id)));
            let check = |row: Option<&JoinTarget>, busy: bool, pending: bool, link: &str| link_check(row, busy, pending, link).map(drop).map_err(|(s, t)| (s, t.to_string()));
            let bad = format!("https://example.invalid/{MARKER}");
            assert_eq!(check(None, true, true, &bad), wrong("L-R2"));
            assert_eq!(check(None, false, false, LINK), wrong("L-R2"));
            assert_eq!(check(Some(&target), true, true, &bad), wrong("L-R5"));
            assert_eq!(check(Some(&target), false, true, &bad), wrong("L-R6"));
            assert_eq!(check(Some(&target), false, false, &bad), wrong("L-R4"));
            assert_eq!(check(Some(&target), false, false, ""), wrong("L-R4"));
            assert_eq!(check(Some(&target), false, false, LINK), Ok(()));
            assert!(link_check(Some(&target), false, false, LINK).is_ok_and(|t| format!("{t:?}") == "Target(code)"));
            assert_eq!(row(&f, "L-R4").0, 400);
            for id in ["L-R2", "L-R5", "L-R6"] {
                assert_eq!(row(&f, id).0, 409);
            }

            // through the route
            let env = Env::new(&w);
            let malformed = [
                ("L-R14", "{".to_string()),
                ("L-R14", format!("not json {MARKER}")),
                ("L-R14", "[1]".to_string()),
                ("L-R15", "{}".to_string()),
                ("L-R15", json!({ "link": 5, "x": MARKER }).to_string()),
                ("L-R15", json!({ "link": null }).to_string()),
                ("L-R15", json!({ "link": [LINK] }).to_string()),
            ];
            for (id, body) in &malformed {
                let r = env.post("call/join-link", &env.a(), body).await;
                same(&r, &f, id);
                clean(&r, &f);
            }
            // a link the grammar refuses gets the fixed text, whatever it carries and wherever the marker is
            let refused = [
                format!("https://teams.microsoft.com/meet/123456789012?p=abc123#{MARKER}"),
                format!("http://teams.microsoft.com/meet/123456789012?p=abc123&x={MARKER}"),
                format!("https://teams.microsoft.com:443/meet/123456789012?p=abc123&x={MARKER}"),
                format!("https://teams.microsoft.com/meet/12345678?p={MARKER}"),
                format!("{MARKER} {LINK}"),
                format!("{LINK} {MARKER}"),
                "\u{e9}".repeat(3000),
                String::new(),
            ];
            for link in &refused {
                let r = env.link(link).await;
                same(&r, &f, "L-R4");
                clean(&r, &f);
                assert!(env.s.heard.borrow().is_empty(), "a link the grammar refuses is not handed over");
            }
            let wherever = [
                (format!("a={}&x={MARKER}", env.slot), "/api/call/join-link".to_string(), json!({ "link": format!("nope {MARKER}") }).to_string(), "L-R4"),
                (format!("a={}", env.slot), format!("/api/call/join-link/{MARKER}"), json!({ "link": format!("nope {MARKER}") }).to_string(), "L-R4"),
                (format!("a={MARKER}&b={LINK}"), "/api/call/join-link".to_string(), json!({ "link": LINK }).to_string(), "L-R1"),
                (format!("a={}", env.slot), format!("/api/call/join-link/{MARKER}"), MARKER.to_string(), "L-R14"),
            ];
            for (query, path, body, id) in &wherever {
                let r = reply(join_link(request(&w, path, query, body)).await).await;
                same(&r, &f, id);
                clean(&r, &f);
            }
            assert!(env.s.heard.borrow().is_empty(), "a refused link, wherever it is refused, is not handed to the supervisor");
            // a state refusal is a 409
            let states = [
                ("L-R2", boxed(|| state(env.slot, key::CALL_JOIN, "0"))),
                ("L-R5", boxed(|| env.call_on())),
                ("L-R6", boxed(|| env.pending("joinlink", "", r#"{"input":"abc","owner":"x","epoch":1}"#))),
            ];
            for (id, setup) in states {
                assert!(env.s.heard.borrow().is_empty(), "nothing was handed over before {id}");
                env.reset();
                setup();
                let r = env.link(LINK).await;
                same(&r, &f, id);
                clean(&r, &f);
            }
            assert!(env.s.heard.borrow().is_empty(), "nothing was handed to the supervisor for any refusal");
            assert!(env.commands().len() <= 1);
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_pasted_link_goes_to_the_supervisor_in_the_body_and_nothing_is_stored() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("linkput");
        run(async {
            let f = fixture();
            let forbidden: Vec<&str> = f["must_not_contain"].as_array().expect("list").iter().map(|v| v.as_str().expect("text")).collect();
            let env = Env::new(&w);

            // the put is held: nothing is queued before the 204, then one joinlink with the id and nothing else
            let r = env.held("put", || assert!(env.commands().is_empty(), "nothing is queued before the supervisor answers"), "call/join-link", &json!({ "link": LINK }).to_string()).await;
            assert_eq!((r.status, &r.body), (200, &json!({ "ok": true, "id": 4242, "desktop": null })));
            let puts = env.s.of("put");
            assert_eq!(puts.len(), 1);
            let put = &puts[0];
            assert_eq!(put.slot, env.slot);
            let mut keys: Vec<&str> = put.body.as_object().expect("body").keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["epoch", "id", "link", "owner", "req"]);
            let (id, req) = (put.body["id"].as_str().expect("id"), put.body["req"].as_str().expect("req"));
            assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && req.len() == 16 && req.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!((put.body["link"].as_str(), put.body["owner"].as_str(), put.body["epoch"].as_i64()), (Some(LINK), Some(w.user.as_str()), Some(env.epoch())));
            let head = put.raw.split("\r\n\r\n").next().expect("head");
            assert!(head.starts_with(&format!("POST /accounts/{}/join-input HTTP/1.1", env.slot)) && !head.contains("123456789012") && !head.contains("abc123"), "the link is in the body only");
            let queued = env.commands();
            assert_eq!(queued.len(), 1);
            assert_eq!((queued[0]["type"].as_str(), queued[0]["arg1"].as_str(), queued[0]["id"].as_i64()), (Some("joinlink"), Some(""), Some(4242)));
            assert_eq!(queued[0]["arg2"].as_str(), Some(format!(r#"{{"input":"{id}","owner":"{}","epoch":{}}}"#, w.user, env.epoch()).as_str()), "the row holds the id");
            clean(&r, &f);
            // nothing of it is in the slot database, its WAL or app.db; the scan sees what they hold
            assert_eq!(db_holds(env.slot, &forbidden), Vec::<String>::new());
            state(env.slot, "control", MARKER);
            assert!(!db_holds(env.slot, &[MARKER]).is_empty(), "the scan sees what the database holds");
            state(env.slot, "control", "");

            // every refusal of the supervisor: nothing queued, one put, no replay and no revoke
            let reasons = [("unsupported", "L-R3"), ("inactive", "L-R3"), ("rebound", "L-R7"), ("cap", "L-R8"), ("malformed", "L-R9"), ("timeout", "L-R10"), ("gone", "L-R11")];
            for (reason, id) in reasons {
                env.reset();
                env.s.answer_with(refuse(reason));
                let r = env.link(LINK).await;
                same(&r, &f, id);
                assert_eq!(row(&f, id).0, 409);
                assert!(env.commands().is_empty(), "{reason}: nothing queued");
                assert_eq!(env.kinds(), ["put"], "{reason}: one put");
                clean(&r, &f);
            }
            // a supervisor that answers with something else, and one that does not answer at all, are a transport failure
            for (label, answer) in [("bad body", 400u16), ("server error", 500), ("other status", 200)] {
                env.reset();
                env.s.answer_with(Rc::new(move |_: i64, _: &Value| Answer::Status(answer, "{}")));
                let r = env.link(LINK).await;
                let want = if label == "bad body" { "L-R9" } else { "L-R12" };
                same(&r, &f, want);
                assert!(env.commands().is_empty());
                assert_eq!(env.kinds(), ["put"]);
            }
            env.reset();
            env.s.answer_with(Rc::new(|_: i64, _: &Value| Answer::Never));
            let started = std::time::Instant::now();
            let r = env.link(LINK).await;
            assert!(started.elapsed() < Duration::from_secs(12), "the bound of the put ends it");
            same(&r, &f, "L-R12");
            assert!(env.commands().is_empty());
            assert_eq!(env.kinds(), ["put"], "no replay");
            clean(&r, &f);
            env.reset();
            set_env("CONTROL_SOCKET", w.dir.join("missing.sock").to_str().expect("path"));
            let r = env.link(LINK).await;
            same(&r, &f, "L-R12");
            assert!(!r.body.to_string().contains("missing.sock"), "no socket path in the reply");
            assert!(env.commands().is_empty());
            assert_eq!(db_holds(env.slot, &forbidden), Vec::<String>::new());
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_failed_enqueue_revokes_the_input_and_a_second_join_is_refused_while_one_is_pending() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("revoke");
        run(async {
            let f = fixture();
            let env = Env::new(&w);
            let body = json!({ "link": LINK }).to_string();
            let revoked = |env: &Env| {
                let heard = env.s.heard.borrow();
                let (put, revoke) = (&heard[0], &heard[1]);
                assert_eq!((put.kind(), revoke.kind()), ("put", "revoke"));
                let mut keys: Vec<&str> = revoke.body.as_object().expect("body").keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(keys, ["id", "req"], "the revoke carries no link");
                assert_eq!((&revoke.body["id"], &revoke.body["req"]), (&put.body["id"], &put.body["req"]));
                assert!(!revoke.raw.contains("123456789012"));
                assert_eq!(heard.len(), 2);
            };
            // the account takes no command once the supervisor accepted: the idle text, a revoke, no row
            let r = env.held("put", || sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {}", env.slot)), "call/join-link", &body).await;
            same(&r, &f, "L-R13a");
            assert!(env.commands().is_empty());
            revoked(&env);
            // the database fails
            env.reset();
            let r = env.held("put", || slot_sql(env.slot, "DROP TABLE commands"), "call/join-link", &body).await;
            same(&r, &f, "L-R13b");
            revoked(&env);
            clean(&r, &f);
            // a refusal of the supervisor gives its fixed text, no row and nothing to revoke
            env.reset();
            env.s.answer_with(refuse("cap"));
            let r = env.link(LINK).await;
            same(&r, &f, "L-R8");
            assert!(env.commands().is_empty());
            assert_eq!(env.kinds(), ["put"]);
            // a second join while one is pending: refused at once, nothing handed over
            env.reset();
            env.pending("joinlink", "", r#"{"input":"abc","owner":"x","epoch":1}"#);
            let r = env.link(LINK).await;
            same(&r, &f, "L-R6");
            assert!(env.s.heard.borrow().is_empty());
            // the same, when the first one is queued while this one waits for the supervisor: it revokes its own input
            env.reset();
            let r = env.held("put", || env.pending("joinlink", "", r#"{"input":"abc","owner":"x","epoch":1}"#), "call/join-link", &body).await;
            same(&r, &f, "L-R6");
            assert_eq!(env.commands().len(), 1, "only the one that was there");
            revoked(&env);
            // and a call that began meanwhile
            env.reset();
            let r = env.held("put", || env.call_on(), "call/join-link", &body).await;
            same(&r, &f, "L-R5");
            assert!(env.commands().is_empty());
            revoked(&env);
            // a chat join has no input to revoke: it asks one probe, and the account stops meanwhile
            env.reset();
            let r = env.held("probe", || sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {}", env.slot)), "call/join", &json!({ "name": CHAT, "obs": OBS }).to_string()).await;
            same(&r, &f, "J-R9a");
            assert_eq!(env.kinds(), ["probe"]);
            assert!(env.commands().is_empty());
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn the_route_replies_are_the_ones_of_the_shared_fixture() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("replies");
        run(async {
            let f = fixture();
            // the shape of the file: 8 success rows and 36 refusal rows, a refusal being a status, a text and {detail}
            let mut all: BTreeSet<String> = BTreeSet::new();
            let (mut success, mut refusals) = (0, 0);
            for route in f["routes"].as_object().expect("routes").values() {
                for r in route["success"].as_array().expect("success") {
                    success += 1;
                    all.insert(r["id"].as_str().expect("id").to_string());
                    assert_eq!(r["status"], 200);
                }
                for r in route["refusals"].as_array().expect("refusals") {
                    refusals += 1;
                    all.insert(r["id"].as_str().expect("id").to_string());
                    assert!(r["status"].as_u64().is_some() && r["status"].as_u64() >= Some(400));
                    assert_eq!(r["body"], json!({ "detail": r["text"] }), "{}", r["id"]);
                }
            }
            assert_eq!((success, refusals, all.len()), (8, 36, 44));

            let env = Env::new(&w);
            let mut done: BTreeSet<String> = BTreeSet::new();
            let mut expect = |id: &str, r: &Reply, ts: Option<i64>| {
                let (status, mut body) = row(&f, id);
                if let (Some(ts), Some(o)) = (ts, body.as_object_mut())
                    && o.get("ts") != Some(&json!(0))
                {
                    o.insert("ts".into(), json!(ts));
                }
                assert_eq!((r.status, &r.body), (status, &body), "{id}");
                clean(r, &f);
                done.insert(id.to_string());
            };
            let a = env.a();
            let name = json!({ "name": CHAT }).to_string();
            let join = json!({ "name": CHAT, "obs": OBS }).to_string();
            let link = json!({ "link": LINK }).to_string();

            // POST /api/meeting
            env.reset();
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            expect("M-S1", &env.read(json!({ "name": CHAT })).await, None);
            assert_eq!(env.commands().len(), 1, "one read queued");
            env.reset();
            let ts = env.note(5, true, true, OBS);
            expect("M-S2", &env.read(json!({ "name": CHAT })).await, Some(ts));
            let ts = env.note(1, true, true, OBS);
            expect("M-S3", &env.read(json!({ "name": CHAT })).await, Some(ts));
            let ts = env.note(5, true, false, "");
            expect("M-S4", &env.read(json!({ "name": CHAT })).await, Some(ts));
            let ts = env.note(5, false, false, "");
            expect("M-S5", &env.read(json!({ "name": CHAT })).await, Some(ts));
            assert!(env.commands().is_empty(), "a fresh note queues no read");
            expect("M-R1", &env.post("meeting", "", &name).await, None);
            // the account cannot join: a broker, and a stale positive that the supervisor does not confirm; no read queues
            env.reset();
            sql(&format!("UPDATE teams_accounts SET shared_account = 'acct' WHERE slot = {}", env.slot));
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            expect("M-R2", &env.post("meeting", &a, &name).await, None);
            env.reset();
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            env.s.answer_with(refuse("unsupported"));
            expect("M-R2", &env.post("meeting", &a, &name).await, None);
            assert!(env.commands().is_empty(), "a fresh read cannot queue without a positive probe");
            env.reset();
            env.call_on();
            expect("M-R3", &env.post("meeting", &a, &name).await, None);
            expect("M-R4", &env.post("meeting", &a, "[1]").await, None);
            expect("M-R5", &env.post("meeting", &a, "{}").await, None);

            // POST /api/call/join
            env.reset();
            expect("J-S1", &env.post("call/join", &a, &join).await, None);
            expect("J-S2", &env.post("call/join", &a, &join).await, None);
            assert_eq!(env.commands().len(), 1);
            env.reset();
            expect("J-R1", &env.post("call/join", "", &join).await, None);
            sql(&format!("UPDATE teams_accounts SET shared_account = 'acct' WHERE slot = {}", env.slot));
            expect("J-R2", &env.join(CHAT, OTHER_OBS).await, None);
            env.reset();
            env.s.answer_with(refuse("unsupported"));
            expect("J-R3", &env.join(CHAT, OBS).await, None);
            env.reset();
            sql(&format!("UPDATE teams_accounts SET relay_token = 'digest' WHERE slot = {}", env.slot));
            expect("J-R3", &env.join(CHAT, OBS).await, None);
            assert!(env.commands().is_empty() && env.s.heard.borrow().is_empty());
            env.reset();
            env.call_on();
            expect("J-R4", &env.join(CHAT, OBS).await, None);
            env.reset();
            expect("J-R5", &env.join("Anna Rossi", OBS).await, None);
            env.note(5, false, false, "");
            expect("J-R6a", &env.join(CHAT, OBS).await, None);
            env.note(5, true, false, "");
            expect("J-R6b", &env.join(CHAT, OBS).await, None);
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            expect("J-R6c", &env.join(CHAT, OBS).await, None);
            env.note(5, true, true, OBS);
            expect("J-R7a", &env.post("call/join", &a, &json!({ "name": CHAT }).to_string()).await, None);
            expect("J-R7b", &env.join(CHAT, OTHER_OBS).await, None);
            env.reset();
            env.pending("joinlink", "", r#"{"input":"abc","owner":"x","epoch":1}"#);
            expect("J-R8", &env.join(CHAT, OBS).await, None);
            env.reset();
            let r = env.held("probe", || sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {}", env.slot)), "call/join", &join).await;
            expect("J-R9a", &r, None);
            env.reset();
            slot_sql(env.slot, "DROP TABLE commands");
            expect("J-R9b", &env.join(CHAT, OBS).await, None);
            env.reset();
            expect("J-R10", &env.post("call/join", &a, "{").await, None);
            expect("J-R11", &env.post("call/join", &a, &json!({ "obs": OBS }).to_string()).await, None);

            // POST /api/call/join-link
            env.reset();
            expect("L-S1", &env.post("call/join-link", &a, &link).await, None);
            let id = 4242;
            let epoch = env.epoch();
            assert_eq!(env.commands().len(), 1);
            // an accepted put that the slot outran: the route cannot know, the command carries the epoch it was made for, and
            // the host's reason stays what the follow-up of the command says
            sql(&format!("UPDATE teams_accounts SET added = added + 1 WHERE slot = {}", env.slot));
            assert_ne!(env.epoch(), epoch);
            let queued = env.commands();
            assert!(queued[0]["arg2"].as_str().is_some_and(|a| a.contains(&format!(r#""epoch":{epoch}}}"#))));
            state(env.slot, &crate::state::cmd_result_key(id), r#"{"reason":"rebound"}"#);
            slot_sql(env.slot, "UPDATE commands SET status = 'failed'");
            // the follow-up route the phone polls, through its real handler
            let follow = crate::routes::table().iter().find(|r| r.method == "GET" && r.pattern == "/api/cmd/[id]").expect("the follow-up route");
            let mut ask = request(&w, "/api/cmd/4242", &a, "");
            ask.method = "GET".into();
            ask.params = vec![("id".into(), id.to_string())];
            let status = reply((follow.handler)(ask).await).await;
            assert_eq!((status.status, status.body), (200, json!({ "status": "failed", "result": { "reason": "rebound" } })));
            env.reset();
            expect("L-R1", &env.post("call/join-link", "a=0", &link).await, None);
            state(env.slot, key::CALL_JOIN, "0");
            expect("L-R2", &env.link(LINK).await, None);
            env.reset();
            sql(&format!("UPDATE teams_accounts SET shared_account = 'acct' WHERE slot = {}", env.slot));
            expect("L-R2", &env.link(LINK).await, None);
            assert!(env.s.heard.borrow().is_empty());
            for (reason, id) in [("unsupported", "L-R3"), ("inactive", "L-R3"), ("rebound", "L-R7"), ("cap", "L-R8"), ("malformed", "L-R9"), ("timeout", "L-R10"), ("gone", "L-R11")] {
                env.reset();
                env.s.answer_with(refuse(reason));
                expect(id, &env.link(LINK).await, None);
                assert!(env.commands().is_empty(), "{reason}");
            }
            env.reset();
            expect("L-R4", &env.link(&format!("https://example.invalid/{MARKER}")).await, None);
            assert!(env.s.heard.borrow().is_empty(), "a link the grammar refuses is not handed over");
            env.call_on();
            expect("L-R5", &env.link(LINK).await, None);
            assert!(env.s.heard.borrow().is_empty(), "a link refused for a call on is not handed over");
            env.reset();
            env.pending("joinlink", "", r#"{"input":"abc","owner":"x","epoch":1}"#);
            expect("L-R6", &env.link(LINK).await, None);
            env.reset();
            set_env("CONTROL_SOCKET", w.dir.join("missing.sock").to_str().expect("path"));
            expect("L-R12", &env.link(LINK).await, None);
            env.reset();
            let r = env.held("put", || sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {}", env.slot)), "call/join-link", &link).await;
            expect("L-R13a", &r, None);
            env.reset();
            let r = env.held("put", || slot_sql(env.slot, "DROP TABLE commands"), "call/join-link", &link).await;
            expect("L-R13b", &r, None);
            env.reset();
            expect("L-R14", &env.post("call/join-link", &a, "{").await, None);
            expect("L-R15", &env.post("call/join-link", &a, "{}").await, None);

            // every row of the file was run
            assert_eq!(done, all);

            // both entries refuse what a fresh account cannot do: no probe, no put, nothing queued
            env.reset();
            sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {}", env.slot));
            slot_sql(env.slot, "DELETE FROM state WHERE k = 'meeting:Weekly sync'");
            env.s.heard.borrow_mut().clear();
            let unsupported = detail(&f, "M-R2");
            assert_eq!(unsupported, detail(&f, "L-R2"));
            for r in [env.post("meeting", &a, &name).await, env.post("call/join-link", &a, &link).await] {
                assert_eq!((r.status, r.body["detail"].as_str()), (409, Some(unsupported.as_str())));
            }
            assert!(env.commands().is_empty() && env.s.heard.borrow().is_empty());
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }
}
