//! Joining a meeting on an account on another computer: whether its relay listens now, and the pasted link, held here
//! once for the relay to fetch. Nothing of it is written anywhere: a restart ends it all.

use crate::accounts::join_target;
use crate::agent::hold::INPUT_TTL;
use crate::appdb;
use crate::relay::Caller;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A relay asks for its commands all the time, a new request right after each answer: one not heard for this long is gone.
const LISTENS_FOR: Duration = Duration::from_secs(10);

struct Held {
    id: String,
    link: String,
    owner: String,
    epoch: i64,
    until: Instant,
    serial: u64,
}

thread_local! {
    /// by slot: the epoch of the relay heard last and when
    static HEARD: RefCell<HashMap<i64, (i64, Instant)>> = RefCell::default();
    /// one link a slot: a newer one replaces it
    static LINKS: RefCell<HashMap<i64, Held>> = RefCell::default();
    static SERIAL: Cell<u64> = const { Cell::new(0) };
}

/// The relay of this account waits for commands now.
pub fn heard(caller: &Caller) {
    HEARD.with(|h| h.borrow_mut().insert(caller.slot, (caller.added, Instant::now())));
}

pub fn listening(slot: i64, epoch: i64) -> bool {
    HEARD.with(|h| h.borrow().get(&slot).is_some_and(|(added, at)| *added == epoch && at.elapsed() <= LISTENS_FOR))
}

/// Holds `link` for the relay of the account, once and for at most `INPUT_TTL`.
pub fn hold(slot: i64, owner: &str, epoch: i64, id: &str, link: &str) {
    let serial = SERIAL.with(|s| {
        s.set(s.get() + 1);
        s.get()
    });
    let held = Held { id: id.into(), link: link.into(), owner: owner.into(), epoch, until: Instant::now() + INPUT_TTL, serial };
    LINKS.with(|l| l.borrow_mut().insert(slot, held));
    tokio::task::spawn_local(async move {
        tokio::time::sleep(INPUT_TTL).await;
        forget_if(slot, |h| h.serial == serial);
    });
}

fn forget_if(slot: i64, which: impl Fn(&Held) -> bool) {
    LINKS.with(|l| {
        let mut l = l.borrow_mut();
        if l.get(&slot).is_some_and(which) {
            l.remove(&slot);
        }
    });
}

/// Takes the input back: its command was not queued.
pub fn revoke(slot: i64, id: &str) {
    forget_if(slot, |h| h.id == id);
}

/// The account is removed.
pub fn forget(slot: i64) {
    HEARD.with(|h| h.borrow_mut().remove(&slot));
    LINKS.with(|l| l.borrow_mut().remove(&slot));
}

/// The link of input `id` for the relay calling, gone from here whatever follows. None for another input, a link held too
/// long, or an account that changed since it was pasted.
pub fn take(caller: &Caller, id: &str) -> Option<String> {
    let held = LINKS.with(|l| {
        let mut l = l.borrow_mut();
        if l.get(&caller.slot).is_none_or(|h| h.id != id) {
            return None;
        }
        l.remove(&caller.slot)
    })?;
    let now = appdb::slot_row(caller.slot).ok().flatten().as_ref().and_then(join_target)?;
    let bound = now.relay && now.owner == held.owner && now.epoch == held.epoch && caller.added == held.epoch;
    (bound && Instant::now() < held.until).then_some(held.link)
}

/// As if the relay of the slot was heard a moment ago, or not for a while.
#[cfg(test)]
pub(crate) fn heard_ago(slot: i64, epoch: i64, ago: Duration) {
    HEARD.with(|h| h.borrow_mut().insert(slot, (epoch, Instant::now().checked_sub(ago).expect("uptime"))));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::JoinTarget;
    use crate::accounts::tests::{Reply, World, reply, request, sql, state, world};
    use crate::agent::testing::run;
    use crate::relay::{create_relay_slot, relay_digest};
    use crate::slotdb::{open_store, slot_db_path};
    use crate::state::{key, meeting_key};
    use serde_json::{Value, json};

    const LINK: &str = "https://teams.microsoft.com/meet/123456789012?p=LeakMarker77Zq";
    const CHAT: &str = "Weekly sync";
    const TOKEN: &str = "a-relay-token-of-the-tests-0123456789";

    /// An account on another computer whose relay syncs, says it can join and waits for commands.
    fn relay_slot(w: &World) -> i64 {
        let n = appdb::claim_slot(&w.user, None).unwrap();
        create_relay_slot(n).unwrap();
        appdb::set_relay_token(n, &relay_digest(TOKEN)).unwrap();
        ready(n);
        n
    }

    fn ready(n: i64) {
        let now = crate::web::now_s();
        state(n, key::HEALTH, &json!({ "cdp": "ok", "ts": now, "teams": "ok", "overall": "green" }).to_string());
        state(n, key::CALL_AUDIO, "1");
        state(n, key::CALL_JOIN, "1");
        open_store(&slot_db_path(n)).unwrap().execute_batch("DELETE FROM commands; DELETE FROM state WHERE k IN ('call', 'in_call')").unwrap();
        heard_ago(n, epoch(n), Duration::ZERO);
    }

    fn epoch(n: i64) -> i64 {
        appdb::slot_row(n).unwrap().expect("row").added
    }

    fn caller(n: i64) -> Caller {
        Caller { slot: n, added: epoch(n), digest: relay_digest(TOKEN) }
    }

    fn commands(n: i64) -> Vec<(String, String, Value)> {
        crate::slotdb::rows(&open_store(&slot_db_path(n)).unwrap(), "SELECT type, arg1, arg2 FROM commands ORDER BY id", [])
            .unwrap()
            .into_iter()
            .map(|r| (r["type"].as_str().unwrap().into(), r["arg1"].as_str().unwrap().into(), serde_json::from_str(r["arg2"].as_str().unwrap()).unwrap_or(Value::Null)))
            .collect()
    }

    async fn post(w: &World, path: &str, query: &str, body: Value) -> Reply {
        call(path, request(w, path, query, &body.to_string())).await
    }

    async fn call(path: &str, req: crate::web::Req) -> Reply {
        let route = crate::routes::table().iter().find(|r| r.method == "POST" && r.pattern == path).expect("route");
        reply((route.handler)(req).await).await
    }

    /// The relay asking for the link of an input, with this token.
    async fn fetch(w: &World, input: &str, token: &str) -> Reply {
        let mut req = request(w, "/api/relay/join-link", "", &json!({ "input": input }).to_string());
        req.headers.remove("cookie");
        req.headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        call("/api/relay/join-link", req).await
    }

    fn joins(w: &World, n: i64) -> bool {
        let list = crate::accounts::accounts_with_join(&w.user, &[JoinTarget { slot: n, owner: w.user.clone(), epoch: epoch(n), relay: true }]).unwrap();
        list["accounts"][0]["callJoin"] == json!(true)
    }

    #[test]
    fn a_relay_that_says_it_joins_and_listens_can_and_any_other_is_refused_as_before() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("relay-can");
        run(async {
            let n = relay_slot(&w);
            let a = format!("a={n}");
            let budget = Duration::from_millis(500);
            let offered = || async { crate::accounts::phone_accounts(&w.user, budget).await.unwrap()["accounts"][0]["callJoin"].clone() };
            assert_eq!(offered().await, json!(true), "no supervisor is asked: none runs here");
            assert!(joins(&w, n));
            // an old relay, or one on the Rust engine, says nothing or no; Teams signed out or its browser gone says no
            for said in [None, Some("0"), Some("")] {
                match said {
                    Some(v) => state(n, key::CALL_JOIN, v),
                    None => drop(open_store(&slot_db_path(n)).unwrap().execute("DELETE FROM state WHERE k = 'call_join'", []).unwrap()),
                }
                assert_eq!(offered().await, json!(false), "{said:?}");
                let r = post(&w, "/api/call/join-link", &a, json!({ "link": LINK })).await;
                assert_eq!((r.status, r.body["detail"].as_str()), (409, Some("This account cannot join meetings.")), "{said:?}");
            }
            ready(n);
            // it listened too long ago, or as another account of the slot
            heard_ago(n, epoch(n), Duration::from_secs(11));
            assert_eq!(offered().await, json!(false), "gone");
            assert_eq!(post(&w, "/api/call/join-link", &a, json!({ "link": LINK })).await.status, 409);
            assert_eq!(post(&w, "/api/meeting", &a, json!({ "name": CHAT })).await.status, 409);
            heard_ago(n, epoch(n) - 1, Duration::ZERO);
            assert_eq!(offered().await, json!(false), "another epoch");
            ready(n);
            for field in ["stopped = 1", "check_every = 3600", "checking = 1", "shared_account = 'acct'", "light = 1"] {
                sql(&format!("UPDATE teams_accounts SET {field} WHERE slot = {n}"));
                assert_eq!(offered().await, json!(false), "{field}");
                sql(&format!("UPDATE teams_accounts SET stopped = 0, check_every = 0, checking = 0, shared_account = '', light = 0 WHERE slot = {n}"));
            }
            assert_eq!(offered().await, json!(true));
            assert!(commands(n).is_empty(), "nothing was queued by a refusal");
            // the poll for commands is what says that the relay listens
            forget(n);
            assert!(!listening(n, epoch(n)));
            crate::relay::wait_for_relay_commands(&caller(n), 0, 0.0, 0).await.unwrap();
            assert!(listening(n, epoch(n)));
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn the_link_is_held_once_for_the_relay_of_the_account_it_was_pasted_for() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("relay-link");
        run(async {
            let n = relay_slot(&w);
            let a = format!("a={n}");
            let paste = || async {
                ready(n);
                let r = post(&w, "/api/call/join-link", &a, json!({ "link": LINK })).await;
                assert_eq!(r.status, 200, "{}", r.body);
                assert!(!r.body.to_string().contains("LeakMarker"));
                let c = commands(n);
                assert_eq!((c.len(), c[0].0.as_str(), c[0].1.as_str()), (1, "joinlink", ""));
                assert_eq!(c[0].2, json!({ "input": c[0].2["input"], "owner": w.user, "epoch": epoch(n) }));
                c[0].2["input"].as_str().unwrap().to_string()
            };
            let input = paste().await;
            // no other token, no other input, then once
            assert_eq!(fetch(&w, &input, "another-token").await.status, 401);
            assert_eq!(fetch(&w, "0123456789abcdef0123456789abcdef", TOKEN).await.status, 404);
            let r = fetch(&w, &input, TOKEN).await;
            assert_eq!((r.status, &r.body), (200, &json!({ "link": LINK })));
            let again = fetch(&w, &input, TOKEN).await;
            assert_eq!(again.status, 404);
            assert!(!format!("{} {}", again.body, again.error).contains("LeakMarker"));
            // one join at a time
            let r = post(&w, "/api/call/join-link", &a, json!({ "link": LINK })).await;
            assert_eq!((r.status, r.body["detail"].as_str()), (409, Some("A join is already on its way.")));
            // a link that is none keeps nothing
            ready(n);
            assert_eq!(post(&w, "/api/call/join-link", &a, json!({ "link": "https://evil.example/meet/123456789012?p=LeakMarker77Zq" })).await.status, 400);
            assert!(commands(n).is_empty() && LINKS.with(|l| l.borrow().is_empty()));
            // the account changed since: the link is gone, unread
            for change in ["added = added + 1", "owner_id = 'someone-else'", "stopped = 1"] {
                let input = paste().await;
                let was = epoch(n);
                sql(&format!("UPDATE teams_accounts SET {change} WHERE slot = {n}"));
                assert!(take(&caller(n), &input).is_none(), "{change}");
                assert!(LINKS.with(|l| l.borrow().is_empty()), "{change}");
                sql(&format!("UPDATE teams_accounts SET added = {was}, owner_id = '{}', stopped = 0 WHERE slot = {n}", w.user));
            }
            // held for a minute at most, whatever is asked meanwhile
            let input = paste().await;
            LINKS.with(|l| l.borrow_mut().get_mut(&n).unwrap().until = Instant::now());
            assert!(take(&caller(n), &input).is_none());
            tokio::time::pause();
            hold(n, &w.user, epoch(n), "x", LINK);
            tokio::time::sleep(INPUT_TTL + Duration::from_secs(1)).await;
            assert!(LINKS.with(|l| l.borrow().is_empty()), "its own timer drops it");
            tokio::time::resume();
            // removed with the account
            hold(n, &w.user, epoch(n), "y", LINK);
            crate::relay::forget_relay(n);
            assert!(LINKS.with(|l| l.borrow().is_empty()));
            // no database of the server ever held it
            for f in std::fs::read_dir(slot_db_path(n).parent().unwrap()).unwrap().flatten().map(|f| f.path()).chain([w.dir.join("app.db"), w.dir.join("app.db-wal")]) {
                let bytes = std::fs::read(&f).unwrap_or_default();
                assert!(!bytes.windows(10).any(|b| b == b"LeakMarker"), "{}", f.display());
            }
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_meeting_chat_of_a_relay_is_observed_and_joined_by_its_handle_on_the_clock_of_the_server() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("relay-chat");
        run(async {
            let n = relay_slot(&w);
            let a = format!("a={n}");
            open_store(&slot_db_path(n)).unwrap().execute("INSERT INTO chats(name, preview, pos, tm, unread, mention, muted, kind) VALUES (?, '', 0, '', 0, 0, 0, 'meeting')", [CHAT]).unwrap();
            let r = post(&w, "/api/meeting", &a, json!({ "name": CHAT })).await;
            assert_eq!((r.status, &r.body["live"]), (200, &json!(false)));
            assert_eq!(commands(n)[0].0, "meeting");
            // the relay answers from a computer whose clock is an hour behind: its note, and an end, are fresh all the same
            let now = crate::web::now_ms();
            let there = now - 3_600_000;
            let note = json!({ "ts": there / 1000 - 5, "live": true, "ok": true, "obs": "0123456789abcdef" }).to_string();
            let end = json!({ "since": there - 60_000, "caller": CHAT, "end": "removed", "seen": there - 1_000 }).to_string();
            let sync = json!({ "host": "office-pc", "now": there, "state": { meeting_key(CHAT): note, key::MEETING_END: end } });
            crate::relay::apply_sync(&caller(n), &sync, now).unwrap();
            let r = post(&w, "/api/meeting", &a, json!({ "name": CHAT })).await;
            assert_eq!((&r.body["live"], &r.body["ok"], &r.body["obs"]), (&json!(true), &json!(true), &json!("0123456789abcdef")));
            let ended = crate::slotdb::with_slot(n, |r| Ok(r.meeting_end())).unwrap().unwrap();
            assert!(crate::state::ended_entry(n, &ended, now as f64).is_some_and(|e| e["end"] == "removed"));
            let r = post(&w, "/api/call/join", &a, json!({ "name": CHAT, "obs": "0123456789abcdef" })).await;
            assert_eq!(r.status, 200, "{}", r.body);
            let (kind, chat, args) = commands(n).pop().unwrap();
            assert_eq!((kind.as_str(), chat.as_str()), ("join", CHAT));
            assert_eq!(args, json!({ "obs": "0123456789abcdef", "owner": w.user, "epoch": epoch(n) }));
        });
        let _ = std::fs::remove_dir_all(&w.dir);
    }
}
