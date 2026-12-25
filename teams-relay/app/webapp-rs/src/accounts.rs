//! The accounts of a user as the app shows them (src/lib/accounts.ts): identity, Teams state, unread counts, mode.

use crate::appdb::{self, Slot};
use crate::slotdb::with_slot_or;
use crate::state::{health_of, key};
use crate::web::{Res, err, now_ms};
use serde_json::{Map, Value, json};

pub fn save_mailbox_identity(slot: i64, account: &str) -> Res<()> {
    let folder = crate::config::data_dir().join(slot.to_string());
    std::fs::create_dir_all(&folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
    }
    let file = folder.join("mailbox-identity.json");
    let tmp = folder.join("mailbox-identity.json.new");
    std::fs::write(&tmp, crate::js::stringify(&Value::String(account.to_string())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(tmp, file)?;
    Ok(())
}

fn mailbox_identity(slot: i64) -> String {
    let file = crate::config::data_dir().join(slot.to_string()).join("mailbox-identity.json");
    let Ok(text) = std::fs::read_to_string(file) else { return String::new() };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::String(e)) if regex::Regex::new(r"^[^\s@]+@[^\s@]+$").expect("fixed").is_match(&e) => e.to_lowercase(),
        _ => String::new(),
    }
}

/// upSince: the grace of a browser still starting runs from the last start.
pub fn up_since(s: &Slot) -> i64 {
    s.added.max(s.started).max(s.checking).max(s.refreshing)
}

/// A stopped account is grey, whatever its agent wrote; so is an account checked every N hours between two checks.
pub fn slot_health(h: Map<String, Value>, s: &Slot) -> Map<String, Value> {
    let mut h = h;
    let grey = |h: &mut Map<String, Value>, teams: &str| {
        crate::js::set(h, "teams", Some(json!(teams)));
        crate::js::set(h, "agent", Some(json!("stopped")));
        crate::js::set(h, "watcher", Some(json!("stopped")));
        crate::js::set(h, "overall", Some(json!("grey")));
    };
    if s.stopped != 0 {
        grey(&mut h, "stopped");
    } else if s.check_every != 0 && s.checking == 0 {
        grey(&mut h, "checked");
    }
    h
}

pub fn no_health(s: &Slot) -> Map<String, Value> {
    health_of(&json!({}), up_since(s), now_ms() as f64 / 1000.0)
}

pub fn account_summary(s: &Slot) -> Res<Value> {
    struct Read {
        me: crate::state::Identity,
        health: Map<String, Value>,
        unread: i64,
        unread_activity: Option<Vec<Value>>,
        missed_calls: Option<Vec<Value>>,
        activity_ids: Option<Vec<Value>>,
        link: crate::state::RelayLink,
        call_audio: bool,
        presence: Value,
    }
    let d = with_slot_or(
        s.slot,
        |r| {
            Ok(Some(Read {
                me: r.identity(),
                health: r.health(up_since(s)),
                unread: r.unread_count(),
                unread_activity: r.unread_activity(),
                missed_calls: r.missed_calls(),
                activity_ids: r.activity_ids(),
                link: r.relay_link(),
                call_audio: r.state(key::CALL_AUDIO, json!(0)) == json!(1),
                presence: r.state(key::PRESENCE, json!("")),
            }))
        },
        None,
    )?;
    let health = slot_health(d.as_ref().map(|d| d.health.clone()).unwrap_or_else(|| no_health(s)), s);
    let me = d.as_ref().map(|d| d.me.clone());
    let s_or = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        v => crate::js::string(v),
    };
    let ids = |v: Option<Vec<Value>>| v.map(Value::Array).unwrap_or(Value::Null);
    let email = me.as_ref().map(|m| m.email.clone()).filter(|e| !e.is_empty()).unwrap_or_else(|| mailbox_identity(s.slot));
    Ok(json!({
        "slot": s.slot,
        "name": me.as_ref().map(|m| m.name.clone()).unwrap_or_default(),
        "email": email,
        "tenant": me.as_ref().map(|m| m.tenant.clone()).unwrap_or_default(),
        "av": me.as_ref().map(|m| m.av.clone()).unwrap_or_default(),
        "presence": d.as_ref().map(|d| d.presence.clone()).unwrap_or(json!("")),
        "teams": s_or(health.get("teams")),
        "overall": s_or(health.get("overall")),
        "stopped": s.stopped != 0,
        "unread": d.as_ref().map_or(0, |d| d.unread),
        "unreadActivity": ids(d.as_ref().and_then(|d| d.unread_activity.clone())),
        "missedCalls": ids(d.as_ref().and_then(|d| d.missed_calls.clone())),
        "activityIds": ids(d.as_ref().and_then(|d| d.activity_ids.clone())),
        "added": s.added,
        "desktop": if s.relay != 0 || (s.light != 0 && s.refreshing == 0) { String::new() } else { crate::config::desktop_url_of(s.slot) },
        "checkEvery": s.check_every,
        "checked": s.checked,
        "checkResult": s.check_result,
        "nextCheck": s.check_due,
        "checking": s.checking != 0,
        "relay": s.relay != 0,
        "host": d.as_ref().map(|d| d.link.host.clone()).unwrap_or_default(),
        "relaySeen": d.as_ref().map(|d| d.link.seen.clone()).unwrap_or(json!(0)),
        "noFiles": crate::commands::files_refusal(s).map_or("", |why| crate::commands::files_sentence(s, why)),
        "callAudio": (s.relay != 0 || s.light != 0) && d.as_ref().is_some_and(|d| d.call_audio),
        "light": s.light != 0,
        "calls": s.calls != 0,
        "notifyMobile": s.notify_mobile != 0,
        "notifyDesktop": s.notify_desktop != 0,
        "refreshing": s.refreshing != 0,
        "shared": s.shared_account,
    }))
}

fn list_of(slots: &[Slot]) -> Res<Value> {
    let list: Vec<Value> = slots.iter().map(account_summary).collect::<Res<_>>()?;
    Ok(json!({ "accounts": list, "max": crate::config::accounts_per_user() }))
}

pub fn accounts_of(user_id: &str) -> Res<Value> {
    list_of(&appdb::slots_of(user_id)?)
}

pub fn health_for(user_id: &str, slot: i64) -> Res<Value> {
    let s = appdb::slots_of(user_id)?.into_iter().find(|x| x.slot == slot).ok_or_else(|| err(404, "Account not found"))?;
    let h = with_slot_or(slot, |r| Ok(r.health(up_since(&s))), no_health(&s))?;
    let mut h = slot_health(h, &s);
    crate::js::set(&mut h, "push_subs", Some(json!(appdb::count_push_subscriptions(user_id)?)));
    Ok(Value::Object(h))
}

/// The time the list of accounts of the phone gives its Join probes, all together, counted from its entry.
pub const JOIN_LIST_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// An account a join was asked for: the slot and the owner and epoch (`added`) of its row at the time.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinTarget {
    pub slot: i64,
    pub owner: String,
    pub epoch: i64,
    /// an account on another computer: its relay joins, no host here
    pub relay: bool,
}

/// A light account whose row lets a worker join, or an account on another computer: not refreshing, not stopped, not
/// checked, no shared account. The host holds the same rule at put, observation and dispatch.
pub fn join_eligible(s: &Slot) -> bool {
    (s.light > 0) != (s.relay != 0) && s.refreshing == 0 && s.stopped == 0 && s.check_every == 0 && s.checking == 0 && s.shared_account.is_empty() && !s.owner_id.is_empty()
}

/// The account of this row when Join can be asked of its host or relay: an eligible row and a `call_join` of exactly "1" in
/// its database. A row that cannot be read is not a "1".
pub fn join_target(s: &Slot) -> Option<JoinTarget> {
    if !join_eligible(s) {
        return None;
    }
    let on = with_slot_or(s.slot, |r| Ok(r.raw(key::CALL_JOIN).as_deref() == Some("1")), false).unwrap_or(false);
    on.then(|| JoinTarget { slot: s.slot, owner: s.owner_id.clone(), epoch: s.added, relay: s.relay != 0 })
}

/// Whether the account can join now: its light host says so, or its relay waits for commands (it says in `call_join` whether
/// Teams is ready there).
pub async fn join_confirmed(t: &JoinTarget) -> bool {
    if t.relay { crate::relay_join::listening(t.slot, t.epoch) } else { crate::control::join_probe(t.slot, &t.owner, t.epoch).await }
}

/// Probes the host of every account that can ask, all at once under one `deadline`, and returns the accounts it confirmed.
/// A probe that did not answer in time, failed or was refused confirms nothing; a late answer finds nobody waiting.
pub async fn join_sample(slots: &[Slot], deadline: tokio::time::Instant) -> Vec<JoinTarget> {
    let asked: Vec<JoinTarget> = slots.iter().filter_map(join_target).collect();
    let answers = futures_util::future::join_all(
        asked.iter().map(|t| async move { tokio::time::timeout_at(deadline, join_confirmed(t)).await.unwrap_or(false) }),
    )
    .await;
    asked.into_iter().zip(answers).filter_map(|(t, ok)| ok.then_some(t)).collect()
}

/// `callJoin` on every account of a list built from `slots`: true only for an account `seen` confirmed that still has the
/// owner, the epoch, the eligibility and the checked projection it had when it was asked.
fn with_join(mut list: Value, now: &[Slot], seen: &[JoinTarget]) -> Value {
    if let Some(rows) = list.get_mut("accounts").and_then(Value::as_array_mut) {
        for row in rows {
            let confirmed = row["slot"].as_i64().and_then(|n| now.iter().find(|s| s.slot == n)).and_then(join_target).is_some_and(|t| seen.contains(&t));
            if let Some(o) = row.as_object_mut() {
                o.insert("callJoin".into(), json!(confirmed));
            }
        }
    }
    list
}

/// The accounts of a user for the phone, with the Join booleans of an earlier sample applied to the rows as they are now.
pub fn accounts_with_join(user_id: &str, seen: &[JoinTarget]) -> Res<Value> {
    let slots = appdb::slots_of(user_id)?;
    Ok(with_join(list_of(&slots)?, &slots, seen))
}

/// `accounts_of` with `callJoin`: the ordinary list as it is at entry, then every eligible row probed at once under one
/// `budget` taken at entry. It answers on time with `callJoin` false for any row that is not confirmed; nothing is cached.
pub async fn phone_accounts(user_id: &str, budget: std::time::Duration) -> Res<Value> {
    let deadline = tokio::time::Instant::now() + budget;
    let slots = appdb::slots_of(user_id)?;
    let list = list_of(&slots)?;
    let seen = join_sample(&slots, deadline).await;
    Ok(with_join(list, &appdb::slots_of(user_id)?, &seen))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agent::testing::run;
    use crate::slotdb::{open_store, slot_db_path};
    use crate::web::{Req, error_response};
    use bytes::Bytes;
    use rusqlite::params;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    pub(crate) fn set_env(k: &str, v: &str) {
        // SAFETY: the tests that set the environment hold TEST_ENV
        unsafe { std::env::set_var(k, v) };
    }

    pub(crate) struct World {
        pub dir: PathBuf,
        pub user: String,
        pub cookie: String,
    }

    /// A temporary app.db with one user signed in, and CONTROL_SOCKET inside the same folder.
    pub(crate) fn world(tag: &str) -> World {
        let dir = std::env::temp_dir().join(format!("trweb-{tag}-{}-{}", std::process::id(), crate::web::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        set_env("APP_DB", dir.join("app.db").to_str().unwrap());
        set_env("APP_URL", "https://teams.example");
        set_env("BETTER_AUTH_SECRET", "0123456789abcdef0123456789abcdef");
        set_env("CONTROL_SOCKET", dir.join("control.sock").to_str().unwrap());
        appdb::with(appdb::migrate).unwrap();
        appdb::with(crate::auth::rows::migrate).unwrap();
        let now = crate::web::now_ms();
        let user = crate::auth::rows::create_user("anna@contoso.example", "Anna", "user", now).unwrap();
        let session = crate::auth::rows::create_session(&user.id, false, "127.0.0.1", "test", now).unwrap();
        let name = crate::auth::cookie::name(crate::auth::cookie::SESSION);
        let signed = crate::auth::cookie::write_signed(&name, &session.token, &crate::config::auth_secret(), None);
        World { dir, user: user.id, cookie: signed.split(';').next().unwrap().to_string() }
    }

    /// A statement on app.db.
    pub(crate) fn sql(q: &str) {
        appdb::with(|c| c.execute_batch(q)).unwrap();
    }

    /// A row of the state table of the database of a slot.
    pub(crate) fn state(slot: i64, k: &str, v: &str) {
        open_store(&slot_db_path(slot)).unwrap().execute("INSERT OR REPLACE INTO state(k, v) VALUES(?, ?)", params![k, v]).unwrap();
    }

    /// A statement on the database of a slot.
    pub(crate) fn slot_sql(slot: i64, q: &str) {
        open_store(&slot_db_path(slot)).unwrap().execute_batch(q).unwrap();
    }

    /// A light slot of `owner` that the web app counts as able to join: `call_join` 1, the sound of calls on.
    pub(crate) fn joinable_slot(owner: &str) -> i64 {
        let n = appdb::claim_slot(owner, None).unwrap();
        sql(&format!("UPDATE teams_accounts SET light = 1 WHERE slot = {n}"));
        state(n, key::CALL_JOIN, "1");
        state(n, key::CALL_AUDIO, "1");
        n
    }

    /// The row of a slot as `joinable_slot` made it.
    pub(crate) fn restore_slot(owner: &str, n: i64) {
        sql(&format!(
            "UPDATE teams_accounts SET owner_id = '{owner}', light = 1, refreshing = 0, stopped = 0, check_every = 0, checking = 0, shared_account = '', relay_token = '' WHERE slot = {n}"
        ));
        state(n, key::CALL_JOIN, "1");
    }

    pub(crate) enum Answer {
        Status(u16, &'static str),
        /// answered with this status and body once the gate is opened
        Held(Rc<tokio::sync::Notify>, u16, &'static str),
        Never,
    }

    type Change = (&'static str, Box<dyn Fn()>);

    type Gates = Vec<(i64, Rc<tokio::sync::Notify>)>;

    pub(crate) type Script = Rc<dyn Fn(i64, &Value) -> Answer>;

    pub(crate) fn accept() -> Script {
        Rc::new(|_: i64, _: &Value| Answer::Status(204, ""))
    }

    pub(crate) fn refuse(reason: &'static str) -> Script {
        let body: &'static str = Box::leak(format!(r#"{{"reason":"{reason}"}}"#).into_boxed_str());
        Rc::new(move |_: i64, _: &Value| Answer::Status(409, body))
    }

    /// A request the stand-in heard on the socket of the supervisor: the slot of its path and its JSON body.
    #[derive(Clone)]
    pub(crate) struct Heard {
        pub slot: i64,
        pub body: Value,
        pub raw: String,
    }

    impl Heard {
        pub(crate) fn kind(&self) -> &'static str {
            if self.body.get("probe") == Some(&json!(true)) {
                "probe"
            } else if self.body.get("link").is_some() {
                "put"
            } else {
                "revoke"
            }
        }
    }

    /// The supervisor as a unix socket: records every request and answers as the script says.
    pub(crate) struct Standin {
        pub heard: Rc<RefCell<Vec<Heard>>>,
        script: Rc<RefCell<Script>>,
    }

    impl Standin {
        pub(crate) fn start(sock: &Path, script: Script) -> Standin {
            let heard: Rc<RefCell<Vec<Heard>>> = Rc::default();
            let script = Rc::new(RefCell::new(script));
            let listener = tokio::net::UnixListener::bind(sock).expect("bind");
            let (h, s) = (heard.clone(), script.clone());
            tokio::task::spawn_local(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let (heard, script) = (h.clone(), s.clone());
                    tokio::task::spawn_local(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut raw: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            let n = stream.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            raw.extend_from_slice(&chunk[..n]);
                            let text = String::from_utf8_lossy(&raw).into_owned();
                            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                                let length = head
                                    .lines()
                                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").and_then(|n| n.trim().parse::<usize>().ok()))
                                    .unwrap_or(0);
                                if body.len() >= length {
                                    break;
                                }
                            }
                        }
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
                        let slot = head.lines().next().and_then(|l| l.split('/').nth(2)).and_then(|n| n.parse::<i64>().ok()).unwrap_or(0);
                        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                        let f = script.borrow().clone();
                        let answer = f(slot, &body);
                        heard.borrow_mut().push(Heard { slot, body, raw: text.clone() });
                        let (status, out) = match answer {
                            Answer::Status(s, b) => (s, b),
                            Answer::Held(gate, s, b) => {
                                gate.notified().await;
                                (s, b)
                            }
                            Answer::Never => std::future::pending::<(u16, &'static str)>().await,
                        };
                        let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len());
                        let _ = stream.write_all(reply.as_bytes()).await;
                    });
                }
            });
            Standin { heard, script }
        }

        pub(crate) fn answer_with(&self, s: Script) {
            *self.script.borrow_mut() = s;
        }

        pub(crate) fn of(&self, kind: &str) -> Vec<Heard> {
            self.heard.borrow().iter().filter(|h| h.kind() == kind).cloned().collect()
        }

        /// Until the stand-in has heard `n` requests.
        pub(crate) async fn until(&self, n: usize) {
            for _ in 0..600 {
                if self.heard.borrow().len() >= n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("the stand-in did not hear {n} requests");
        }
    }

    /// A request of the signed-in user.
    pub(crate) fn request(w: &World, path: &str, query: &str, body: &str) -> Req {
        let mut h = hyper::header::HeaderMap::new();
        h.insert("cookie", hyper::header::HeaderValue::from_str(&w.cookie).unwrap());
        Req { method: "POST".into(), path: path.into(), query: query.into(), headers: h, body: Bytes::from(body.to_string()), params: vec![], stream_id: None }
    }

    pub(crate) struct Reply {
        pub status: u16,
        pub body: Value,
        /// the error as a log line would carry it: its text and its debug form
        pub error: String,
    }

    pub(crate) async fn reply(r: crate::web::Res) -> Reply {
        let error = match &r {
            Err(e) => format!("{e} {e:?}"),
            Ok(_) => String::new(),
        };
        let resp = r.unwrap_or_else(error_response);
        let status = resp.status().as_u16();
        let bytes = http_body_util::BodyExt::collect(resp.into_body()).await.unwrap().to_bytes();
        Reply { status, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null), error }
    }

    fn change(f: impl Fn() + 'static) -> Box<dyn Fn()> {
        Box::new(f)
    }

    fn without_join(v: &Value) -> Value {
        let mut v = v.clone();
        if let Some(rows) = v["accounts"].as_array_mut() {
            for r in rows {
                if let Some(o) = r.as_object_mut() {
                    o.shift_remove("callJoin");
                }
            }
        }
        v
    }

    fn row_of(list: &Value, n: i64) -> Value {
        list["accounts"].as_array().expect("accounts").iter().find(|a| a["slot"] == n).expect("row").clone()
    }

    /// One list with `answer` on the socket: the row of `n`, how many probes were asked, and the ordinary fields and
    /// `callAudio` as `accounts_of` has them.
    async fn check(w: &World, s: &Standin, n: i64, label: &str, answer: Script, want: bool, probes: usize) {
        s.answer_with(answer);
        s.heard.borrow_mut().clear();
        let list = phone_accounts(&w.user, Duration::from_millis(500)).await.expect("list");
        assert_eq!(row_of(&list, n)["callJoin"], json!(want), "{label}");
        assert_eq!(s.of("probe").len(), probes, "{label}: probes asked");
        let plain = accounts_of(&w.user).expect("plain");
        assert_eq!(without_join(&list), plain, "{label}: ordinary fields and order");
        assert_eq!(row_of(&list, n)["callAudio"], row_of(&plain, n)["callAudio"], "{label}: callAudio");
    }

    #[test]
    fn the_phone_account_summary_requires_an_eligible_slot_and_a_live_join_binding() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("phone");
        run(async {
            let sock = crate::config::control_socket();
            let s = Standin::start(Path::new(&sock), accept());
            let n = joinable_slot(&w.user);

            // a current checked "1" and an accepted probe
            check(&w, &s, n, "accepted", accept(), true, 1).await;

            // the row of the slot database: missing, "0", not exactly "1": no probe is asked
            for (label, value) in [("zero", Some("0")), ("empty", Some("")), ("word", Some("true")), ("padded", Some("1 ")), ("missing", None)] {
                match value {
                    Some(v) => state(n, key::CALL_JOIN, v),
                    None => slot_sql(n, "DELETE FROM state WHERE k = 'call_join'"),
                }
                check(&w, &s, n, label, accept(), false, 0).await;
            }
            restore_slot(&w.user, n);

            // the host does not confirm: a stale "1" after a restart or a rollback, no stamp, a Node or broker child,
            // a restarting host or worker, a worker that does not answer
            for reason in ["unsupported", "inactive", "rebound", "gone", "timeout"] {
                check(&w, &s, n, reason, refuse(reason), false, 1).await;
            }
            for status in [400, 404, 500] {
                check(&w, &s, n, "status", Rc::new(move |_: i64, _: &Value| Answer::Status(status, "{}")), false, 1).await;
            }

            // fields of the slot row that exclude it: it is not probed at all
            for field in ["light = 0", "refreshing = 5", "stopped = 1", "check_every = 3600", "checking = 1", "shared_account = 'acct'", "relay_token = 'digest'"] {
                sql(&format!("UPDATE teams_accounts SET {field} WHERE slot = {n}"));
                check(&w, &s, n, field, accept(), false, 0).await;
                restore_slot(&w.user, n);
            }
            check(&w, &s, n, "restored", accept(), true, 1).await;

            // the slot changes while the probe is awaited
            let changes: Vec<Change> = vec![
                ("epoch", change(move || sql(&format!("UPDATE teams_accounts SET added = added + 1 WHERE slot = {n}")))),
                ("owner", change(move || sql(&format!("UPDATE teams_accounts SET owner_id = 'someone-else' WHERE slot = {n}")))),
                ("stopped", change(move || sql(&format!("UPDATE teams_accounts SET stopped = 1 WHERE slot = {n}")))),
                ("shared account", change(move || sql(&format!("UPDATE teams_accounts SET shared_account = 'acct' WHERE slot = {n}")))),
                ("projection", change(move || state(n, key::CALL_JOIN, "0"))),
            ];
            for (label, change) in changes {
                let gate = Rc::new(tokio::sync::Notify::new());
                let g = gate.clone();
                s.answer_with(Rc::new(move |_: i64, _: &Value| Answer::Held(g.clone(), 204, "")));
                s.heard.borrow_mut().clear();
                let (list, ()) = tokio::join!(phone_accounts(&w.user, Duration::from_millis(1500)), async {
                    s.until(1).await;
                    change();
                    gate.notify_one();
                });
                assert_eq!(row_of(&list.expect("list"), n)["callJoin"], json!(false), "{label}: changed while awaited");
                restore_slot(&w.user, n);
            }

            // the supervisor cannot be reached
            set_env("CONTROL_SOCKET", w.dir.join("missing.sock").to_str().unwrap());
            let list = phone_accounts(&w.user, Duration::from_millis(500)).await.expect("list");
            assert_eq!(row_of(&list, n)["callJoin"], json!(false), "probe failure");
            assert_eq!(without_join(&list), accounts_of(&w.user).expect("plain"));
            set_env("CONTROL_SOCKET", &sock);

            // several eligible slots with probes held, and a healthy one after them: the list returns inside its one budget
            let held: Vec<i64> = (0..3).map(|_| joinable_slot(&w.user)).collect();
            let healthy = joinable_slot(&w.user);
            let budget = Duration::from_millis(400);
            let gates = |slots: &[i64]| -> Gates { slots.iter().map(|s| (*s, Rc::new(tokio::sync::Notify::new()))).collect() };
            let holding = |gates: Gates| -> Script {
                Rc::new(move |slot: i64, _: &Value| match gates.iter().find(|(s, _)| *s == slot) {
                    Some((_, g)) => Answer::Held(g.clone(), 204, ""),
                    None => Answer::Status(204, ""),
                })
            };
            let first = gates(&held);
            s.answer_with(holding(first.clone()));
            s.heard.borrow_mut().clear();
            let t0 = std::time::Instant::now();
            let list = phone_accounts(&w.user, budget).await.expect("list");
            let took = t0.elapsed();
            assert!(took >= budget, "the held probes run to the deadline: {took:?}");
            assert!(took < budget * held.len() as u32, "one budget, not the sum of the held probes: {took:?}");
            assert_eq!(row_of(&list, n)["callJoin"], json!(true));
            assert_eq!(row_of(&list, healthy)["callJoin"], json!(true), "the healthy slot comes after the held ones");
            for h in &held {
                assert_eq!(row_of(&list, *h)["callJoin"], json!(false), "slot {h} held");
            }
            let plain = accounts_of(&w.user).expect("plain");
            assert_eq!(without_join(&list), plain);
            assert_eq!(list["accounts"].as_array().expect("accounts").iter().map(|a| a["slot"].clone()).collect::<Vec<_>>(), plain["accounts"].as_array().expect("accounts").iter().map(|a| a["slot"].clone()).collect::<Vec<_>>());
            assert!(list["accounts"].as_array().expect("accounts").iter().all(|a| a["callAudio"] == json!(true)));
            for slot in std::iter::once(&n).chain(&held).chain(std::iter::once(&healthy)) {
                assert_eq!(s.heard.borrow().iter().filter(|h| h.kind() == "probe" && h.slot == *slot).count(), 1, "one probe for slot {slot}");
            }

            // a reply released after the list has returned changes nothing, and the next list shows no stale positive
            for (_, g) in &first {
                g.notify_one();
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
            let second = gates(&held);
            s.answer_with(holding(second.clone()));
            let list = phone_accounts(&w.user, budget).await.expect("list");
            assert_eq!(row_of(&list, n)["callJoin"], json!(true));
            assert_eq!(row_of(&list, healthy)["callJoin"], json!(true));
            for h in &held {
                assert_eq!(row_of(&list, *h)["callJoin"], json!(false), "slot {h} held again");
                assert_eq!(s.heard.borrow().iter().filter(|x| x.kind() == "probe" && x.slot == *h).count(), 2, "asked again, not remembered");
            }
            for (_, g) in &second {
                g.notify_one();
            }

            // two lists made at once ask one probe per slot
            let third = gates(&held);
            s.answer_with(holding(third));
            s.heard.borrow_mut().clear();
            let (a, b) = tokio::join!(phone_accounts(&w.user, budget), phone_accounts(&w.user, budget));
            let (a, b) = (a.expect("list"), b.expect("list"));
            assert_eq!(row_of(&a, n)["callJoin"], json!(true));
            assert_eq!(row_of(&b, n)["callJoin"], json!(true));
            assert_eq!((row_of(&a, healthy)["callJoin"].clone(), row_of(&b, healthy)["callJoin"].clone()), (json!(true), json!(true)));
            for slot in std::iter::once(&n).chain(&held).chain(std::iter::once(&healthy)) {
                assert_eq!(s.heard.borrow().iter().filter(|h| h.kind() == "probe" && h.slot == *slot).count(), 1, "single flight for slot {slot}");
            }

            // the event shapes its accounts with the Join booleans of a sample, through the same checks
            s.answer_with(accept());
            let slots = appdb::slots_of(&w.user).expect("slots");
            let seen = join_sample(&slots, tokio::time::Instant::now() + Duration::from_millis(500)).await;
            assert_eq!(seen.len(), slots.len());
            let shaped = accounts_with_join(&w.user, &seen).expect("accounts");
            assert!(shaped["accounts"].as_array().expect("accounts").iter().all(|a| a["callJoin"] == json!(true)));
            assert_eq!(without_join(&shaped), accounts_of(&w.user).expect("plain"));
            assert!(accounts_with_join(&w.user, &[]).expect("accounts")["accounts"].as_array().expect("accounts").iter().all(|a| a["callJoin"] == json!(false)));
            state(n, key::CALL_JOIN, "0");
            let stale = accounts_with_join(&w.user, &seen).expect("accounts");
            assert_eq!(row_of(&stale, n)["callJoin"], json!(false), "a stale 1 is not a join");
            assert_eq!(row_of(&stale, held[0])["callJoin"], json!(true));
            assert_eq!(row_of(&stale, n)["callAudio"], row_of(&shaped, n)["callAudio"]);
            restore_slot(&w.user, n);
            sql(&format!("UPDATE teams_accounts SET added = added + 1 WHERE slot = {n}"));
            assert_eq!(row_of(&accounts_with_join(&w.user, &seen).expect("accounts"), n)["callJoin"], json!(false), "another epoch");
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }
}
