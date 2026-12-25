//! The light host (src/agent/light/host.ts): every light slot of the container in this one process, driven by the
//! supervisor over the IPC channel of fork (src/supervisor/light-host.ts). Each slot runs as work of its own slot (its
//! log lines start with "[slot] "); one that ends while it is wanted is reported and started again after the delay of
//! the supervisor's processes.

use super::config::Env;
use super::hold;
use super::{error_text, info, warn};
use crate::push::notify::in_slot;
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// A stop of a slot: set once, seen by the loop at its next round, awaited by what must end with it.
#[derive(Clone)]
pub struct Abort(Rc<(Cell<bool>, Notify)>);

impl Abort {
    pub fn new() -> Abort {
        Abort(Rc::new((Cell::new(false), Notify::new())))
    }

    pub fn abort(&self) {
        self.0.0.set(true);
        self.0.1.notify_waiters();
    }

    pub fn aborted(&self) -> bool {
        self.0.0.get()
    }

    /// Both are the stop of one run.
    pub fn same(&self, other: &Abort) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub async fn wait(&self) {
        while !self.aborted() {
            let n = self.0.1.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.aborted() {
                return;
            }
            n.await;
        }
    }
}

impl Default for Abort {
    fn default() -> Self {
        Abort::new()
    }
}

/// The delays of the supervisor's processes (TIMING of src/supervisor/process.ts).
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub min_delay_ms: u64,
    pub max_delay_ms: u64,
    pub stable_ms: u64,
    pub stop_grace_ms: u64,
}

pub const TIMING: Timing = Timing { min_delay_ms: 1000, max_delay_ms: 60_000, stable_ms: 300_000, stop_grace_ms: 30_000 };

/// Delay before starting again a run that lasted `up_for_ms`: doubles with every exit that follows a short run, back to
/// the minimum after a run of stable_ms or longer.
pub fn restart_delay(up_for_ms: u64, failures: u32, t: Timing) -> (u32, u64) {
    let n = if up_for_ms >= t.stable_ms { 1 } else { failures + 1 };
    (n, t.max_delay_ms.min(t.min_delay_ms.saturating_mul(1u64 << (n - 1).min(40))))
}

/// The run of one slot: until its abort, Err with the reason it ended on its own.
pub type SlotRunner = Rc<dyn Fn(i64, Env, Abort) -> LocalBoxFuture<'static, Result<(), String>>>;

/// When a run ended.
#[derive(Clone)]
struct Done(Rc<(Cell<bool>, Notify)>);

impl Done {
    fn new(done: bool) -> Done {
        Done(Rc::new((Cell::new(done), Notify::new())))
    }

    fn set(&self) {
        self.0.0.set(true);
        self.0.1.notify_waiters();
    }

    async fn wait(&self) {
        while !self.0.0.get() {
            let n = self.0.1.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.0.0.get() {
                return;
            }
            n.await;
        }
    }
}

struct Entry {
    key: String,
    env: Env,
    abort: Abort,
    current: RefCell<Done>,
    timer: RefCell<Option<tokio::task::JoinHandle<()>>>,
    failures: Cell<u32>,
}

pub struct SlotHost {
    run: SlotRunner,
    send: Box<dyn Fn(Value)>,
    timing: Timing,
    slots: RefCell<HashMap<i64, Rc<Entry>>>,
    /// messages of one slot are handled in order: a stop must not overtake the start before it
    queue: RefCell<HashMap<i64, Rc<tokio::sync::Mutex<()>>>>,
    me: std::rc::Weak<SlotHost>,
}

/// The environment as a key: the same variables in any order are the same environment.
fn key_of(env: &Env) -> String {
    crate::js::stringify(&json!(env))
}

impl SlotHost {
    pub fn new(run: SlotRunner, send: Box<dyn Fn(Value)>, timing: Timing) -> Rc<SlotHost> {
        Rc::new_cyclic(|me| SlotHost { run, send, timing, slots: RefCell::default(), queue: RefCell::default(), me: me.clone() })
    }

    /// One message of the supervisor: {op: "start", slot, env} or {op: "stop", slot}.
    pub async fn handle(&self, m: Value) {
        let Some(slot) = m.get("slot").and_then(Value::as_i64) else { return };
        let arrived = Instant::now();
        let lock = self.queue.borrow_mut().entry(slot).or_default().clone();
        let _turn = lock.lock().await;
        match m.get("op").and_then(Value::as_str) {
            Some("input") => self.input(slot, &m, arrived),
            Some("stop") => {
                self.end(slot).await;
                (self.send)(json!({ "slot": slot, "event": "stopped" }));
            }
            Some("start") => {
                let env: Env = m
                    .get("env")
                    .and_then(Value::as_object)
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), crate::js::string(Some(v)))).collect())
                    .unwrap_or_default();
                let key = key_of(&env);
                if self.slots.borrow().get(&slot).is_some_and(|e| e.key == key) {
                    return;
                }
                self.end(slot).await;
                let e =
                    Rc::new(Entry { key, env, abort: Abort::new(), current: RefCell::new(Done::new(true)), timer: RefCell::new(None), failures: Cell::new(0) });
                self.slots.borrow_mut().insert(slot, e.clone());
                self.begin(slot, e);
            }
            _ => {}
        }
    }

    /// The op `input` of the supervisor, decided in the order of the slot: put, probe or revoke of the link of a meeting,
    /// answered upward with `input-ack`. A probe whose own wait (`wait_ms`) ran out in the queue is dropped unanswered.
    fn input(&self, slot: i64, m: &Value, arrived: Instant) {
        let text = |k: &str| m.get(k).and_then(Value::as_str);
        let (id, req) = (text("id").unwrap_or(""), text("req").unwrap_or(""));
        let probe = m.get("probe").and_then(Value::as_bool) == Some(true);
        let op = if probe {
            "probe"
        } else if m.get("link").is_some() {
            "put"
        } else {
            "revoke"
        };
        if probe && m.get("wait_ms").and_then(Value::as_u64).is_some_and(|w| arrived.elapsed() > Duration::from_millis(w)) {
            return;
        }
        let result = match op {
            "revoke" if hold::valid_id(id) => {
                hold::revoke_input(slot, id);
                Ok(())
            }
            "revoke" => Err("malformed"),
            _ => self.hold_input(slot, m, op, id),
        };
        let cut = |s: &str| s.chars().take(64).collect::<String>();
        let mut ack = json!({ "slot": slot, "event": "input-ack", "id": cut(id), "req": cut(req), "op": op, "ok": result.is_ok() });
        if let Err(reason) = result {
            ack["reason"] = json!(reason);
        }
        (self.send)(ack);
    }

    fn hold_input(&self, slot: i64, m: &Value, op: &str, id: &str) -> Result<(), &'static str> {
        if !self.slots.borrow().contains_key(&slot) || !hold::registered(slot) {
            return Err("inactive");
        }
        let link = m.get("link").map(|l| l.as_str().filter(|l| !l.is_empty() && l.len() <= 2048).ok_or("malformed")).transpose()?;
        let (owner, epoch) = (m.get("owner").and_then(Value::as_str).filter(|o| !o.is_empty()), m.get("epoch").and_then(Value::as_i64));
        if !hold::valid_id(id) || (op == "probe" && link.is_some()) {
            return Err("malformed");
        }
        let (Some(owner), Some(epoch)) = (owner, epoch) else { return Err("malformed") };
        let row = hold::app_db(slot).and_then(|a| a.binding());
        if row.is_some_and(|(o, e)| o != owner || e != epoch) {
            return Err("rebound");
        }
        let binding = hold::light(slot).and_then(|l| l.calls.borrow().clone()).and_then(|c| c.join_binding()).ok_or("unsupported")?;
        if binding.owner != owner || binding.epoch != epoch {
            return Err("rebound");
        }
        match link {
            Some(link) => hold::put_input(slot, id, link.to_string(), binding.stamp).map_err(|r| match r {
                hold::Refusal::Cap => "cap",
                hold::Refusal::Malformed => "malformed",
            }),
            None => Ok(()),
        }
    }

    pub fn running(&self) -> Vec<i64> {
        let mut s: Vec<i64> = self.slots.borrow().keys().copied().collect();
        s.sort();
        s
    }

    /// Every slot aborted; their runs awaited for the grace time.
    pub async fn shutdown(&self, grace: Duration) {
        let all: Vec<(i64, Rc<Entry>)> = self.slots.borrow_mut().drain().collect();
        for (slot, _) in &all {
            hold::revoke_slot(*slot);
        }
        let all: Vec<Rc<Entry>> = all.into_iter().map(|(_, e)| e).collect();
        for e in &all {
            Self::abort(e);
        }
        let waits = all.iter().map(|e| {
            let d = e.current.borrow().clone();
            async move { d.wait().await }
        });
        let _ = tokio::time::timeout(grace, futures_util::future::join_all(waits)).await;
    }

    fn abort(e: &Entry) {
        e.abort.abort();
        if let Some(t) = e.timer.borrow_mut().take() {
            t.abort();
        }
    }

    async fn end(&self, slot: i64) {
        let Some(e) = self.slots.borrow_mut().remove(&slot) else { return };
        // the held work and the registration go before anything waits
        hold::revoke_slot(slot);
        Self::abort(&e);
        let done = e.current.borrow().clone();
        if tokio::time::timeout(Duration::from_millis(self.timing.stop_grace_ms), done.wait()).await.is_err() {
            // a run that is still there after the grace is not over: a replacement started now cannot join
            hold::mark_unfinished(slot);
            tokio::task::spawn_local(async move {
                done.wait().await;
                hold::mark_finished(slot);
            });
        }
    }

    /// A run that ends while its slot is wanted is reported and started again, like a process of the supervisor.
    fn begin(&self, slot: i64, e: Rc<Entry>) {
        let Some(host) = self.me.upgrade() else { return };
        *e.timer.borrow_mut() = None;
        let done = Done::new(false);
        *e.current.borrow_mut() = done.clone();
        let started = Instant::now();
        let run = (self.run)(slot, e.env.clone(), e.abort.clone());
        tokio::task::spawn_local(async move {
            let how = match in_slot(slot, run).await {
                Ok(()) => "returned".to_string(),
                Err(why) => error_text(&why),
            };
            done.set();
            if e.abort.aborted() {
                return;
            }
            hold::revoke_run(slot, &e.abort);
            let (failures, delay) = restart_delay(started.elapsed().as_millis() as u64, e.failures.get(), host.timing);
            e.failures.set(failures);
            (host.send)(json!({ "slot": slot, "event": "exited", "how": how }));
            let seconds = crate::js::number_to_string(delay as f64 / 1000.0);
            in_slot(slot, async { warn("light", &format!("slot exited ({how}), starting again in {seconds} s"), &[]) }).await;
            let (h, again) = (host.clone(), e.clone());
            let timer = tokio::task::spawn_local(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                h.begin(slot, again);
            });
            *e.timer.borrow_mut() = Some(timer);
        });
        (self.send)(json!({ "slot": slot, "event": "started" }));
    }
}

/// The host over the channel of its parent: each message handled, every slot stopped on a disconnect or a signal.
pub async fn run_host() -> Result<(), String> {
    let stream = super::ipc::from_env().ok_or("no IPC channel: the light host runs under the supervisor")?;
    let (to_parent, mut messages) = super::ipc::open(stream);
    let parent = to_parent.clone();
    let send: super::slot::ToParent = Rc::new(move |m| {
        parent.send(&m);
    });
    let runner: SlotRunner = Rc::new(move |slot, env, abort| Box::pin(super::slot::start_slot(slot, env, abort, Some(send.clone()))));
    let host = SlotHost::new(
        runner,
        Box::new(move |m| {
            to_parent.send(&m);
        }),
        TIMING,
    );
    info("light", "host start", &[("pid", (std::process::id() as i64).into())]);
    let mut term = super::terminate().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let mut int = tokio::signal::windows::ctrl_c().map_err(|e| e.to_string())?;
    loop {
        tokio::select! {
            m = messages.recv() => match m {
                Some(m) => {
                    let h = host.clone();
                    tokio::task::spawn_local(async move { h.handle(m).await });
                }
                None => break,
            },
            _ = term.recv() => break,
            _ = int.recv() => break,
        }
    }
    host.shutdown(Duration::from_millis(TIMING.stop_grace_ms)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::run;

    const FAST: Timing = Timing { min_delay_ms: 10, max_delay_ms: 40, stable_ms: 1000, stop_grace_ms: 200 };

    type Calls = Rc<RefCell<Vec<(i64, Env, Abort, Option<i64>)>>>;
    type Behave = Rc<dyn Fn(i64, usize, Abort) -> LocalBoxFuture<'static, Result<(), String>>>;

    fn until_abort(a: Abort) -> LocalBoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            a.wait().await;
            Ok(())
        })
    }

    fn setup(behave: Behave) -> (Rc<SlotHost>, Calls, Rc<RefCell<Vec<Value>>>) {
        let calls: Calls = Rc::default();
        let sent: Rc<RefCell<Vec<Value>>> = Rc::default();
        let c = calls.clone();
        let runner: SlotRunner = Rc::new(move |slot, env, abort| {
            c.borrow_mut().push((slot, env, abort.clone(), crate::push::notify::current_slot()));
            let n = c.borrow().iter().filter(|x| x.0 == slot).count();
            behave(slot, n, abort)
        });
        let s = sent.clone();
        (SlotHost::new(runner, Box::new(move |m| s.borrow_mut().push(m)), FAST), calls, sent)
    }

    fn env(pairs: &[(&str, &str)]) -> Value {
        Value::Object(pairs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect())
    }

    fn of(calls: &Calls, slot: i64) -> usize {
        calls.borrow().iter().filter(|c| c.0 == slot).count()
    }

    async fn until(check: impl Fn() -> bool) {
        for _ in 0..200 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out");
    }

    #[test]
    fn runs_each_slot_with_its_own_environment_and_reports_it_started() {
        run(async {
            let (host, calls, sent) = setup(Rc::new(|_, _, a| until_abort(a)));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[("ACCOUNT", "2")]) })).await;
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[("ACCOUNT", "3")]) })).await;
            tokio::task::yield_now().await;
            assert_eq!(calls.borrow().iter().map(|c| (c.0, c.1["ACCOUNT"].clone(), c.3)).collect::<Vec<_>>(), [(2, "2".into(), None), (3, "3".into(), None)]);
            assert_eq!(*sent.borrow(), [json!({"slot": 2, "event": "started"}), json!({"slot": 3, "event": "started"})]);
            assert_eq!(host.running(), [2, 3]);
            host.shutdown(Duration::from_millis(50)).await;
        });
    }

    #[test]
    fn starts_a_failed_slot_again_after_a_doubling_delay_and_leaves_the_others_alone() {
        run(async {
            let (host, calls, sent) =
                setup(Rc::new(|slot, n, a| if slot == 2 && n < 3 { Box::pin(async { Err("again\nsecond line".to_string()) }) } else { until_abort(a) }));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[]) })).await;
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[]) })).await;
            until(|| of(&calls, 2) == 3).await;
            assert!(sent.borrow().contains(&json!({ "slot": 2, "event": "exited", "how": "again" })));
            assert_eq!(sent.borrow().iter().filter(|m| m["slot"] == 2 && m["event"] == "started").count(), 3);
            assert_eq!(of(&calls, 3), 1);
            assert!(!sent.borrow().iter().any(|m| m["slot"] == 3 && m["event"] != "started"));
            assert_eq!(restart_delay(5, 1, FAST), (2, 20));
            assert_eq!(restart_delay(2000, 5, FAST), (1, 10));
            host.shutdown(Duration::from_millis(50)).await;
        });
    }

    #[test]
    fn a_start_with_the_same_environment_does_nothing_another_rebinds() {
        run(async {
            let (host, calls, sent) = setup(Rc::new(|_, _, a| until_abort(a)));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[("A", "1"), ("B", "2")]) })).await;
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[("B", "2"), ("A", "1")]) })).await;
            assert_eq!((of(&calls, 2), sent.borrow().len()), (1, 1));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[("A", "1"), ("B", "3")]) })).await;
            assert_eq!(of(&calls, 2), 2);
            assert!(calls.borrow()[0].2.aborted() && !calls.borrow()[1].2.aborted());
            assert_eq!(calls.borrow()[1].1["B"], "3");
            host.shutdown(Duration::from_millis(50)).await;
        });
    }

    #[test]
    fn stops_a_slot_without_starting_it_again() {
        run(async {
            let (host, calls, sent) = setup(Rc::new(|_, _, a| {
                Box::pin(async move {
                    a.wait().await;
                    Err("aborted".to_string())
                })
            }));
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[]) })).await;
            host.handle(json!({ "op": "stop", "slot": 3 })).await;
            assert!(calls.borrow()[0].2.aborted());
            assert_eq!(*sent.borrow(), [json!({"slot": 3, "event": "started"}), json!({"slot": 3, "event": "stopped"})]);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!((of(&calls, 3), sent.borrow().len()), (1, 2));
            assert!(host.running().is_empty());
            // a stop of an unknown slot is answered at once
            host.handle(json!({ "op": "stop", "slot": 9 })).await;
            assert_eq!(sent.borrow().last(), Some(&json!({"slot": 9, "event": "stopped"})));
        });
    }

    #[test]
    fn a_slot_stopped_while_it_waits_for_the_delay_does_not_start_again() {
        run(async {
            let (host, calls, sent) = setup(Rc::new(|_, _, _| Box::pin(async { Err("down".to_string()) })));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[]) })).await;
            until(|| sent.borrow().contains(&json!({ "slot": 2, "event": "exited", "how": "down" }))).await;
            host.handle(json!({ "op": "stop", "slot": 2 })).await;
            let n = of(&calls, 2);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(of(&calls, 2), n);
            assert_eq!(sent.borrow().last(), Some(&json!({"slot": 2, "event": "stopped"})));
        });
    }

    #[test]
    fn a_stop_and_a_shutdown_give_up_waiting_after_the_grace() {
        run(async {
            let (host, _, sent) = setup(Rc::new(|_, _, _| Box::pin(futures_util::future::pending())));
            host.handle(json!({ "op": "start", "slot": 2, "env": env(&[]) })).await;
            let t0 = Instant::now();
            host.handle(json!({ "op": "stop", "slot": 2 })).await;
            assert!(t0.elapsed() >= Duration::from_millis(150));
            assert_eq!(sent.borrow().last(), Some(&json!({"slot": 2, "event": "stopped"})));
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[]) })).await;
            let t0 = Instant::now();
            host.shutdown(Duration::from_millis(100)).await;
            assert!(t0.elapsed() >= Duration::from_millis(80) && t0.elapsed() < Duration::from_millis(1000));
        });
    }

    #[test]
    fn the_runs_are_work_of_their_slot() {
        run(async {
            let seen: Rc<RefCell<Vec<Option<i64>>>> = Rc::default();
            let s = seen.clone();
            let runner: SlotRunner = Rc::new(move |_, _, a| {
                let s = s.clone();
                Box::pin(async move {
                    s.borrow_mut().push(crate::push::notify::current_slot());
                    a.wait().await;
                    Ok(())
                })
            });
            let host = SlotHost::new(runner, Box::new(|_| {}), FAST);
            host.handle(json!({ "op": "start", "slot": 6, "env": {} })).await;
            tokio::task::yield_now().await;
            assert_eq!(*seen.borrow(), [Some(6)]);
            host.shutdown(Duration::from_millis(50)).await;
        });
    }

    // ---- the input op: decided by the host in the order of the slot, and the revocation of what it holds

    use crate::agent::calls::fake::{FakeWorker, Started, spawner};
    use crate::agent::calls::{NativeCalls, Worker};
    use crate::agent::config::{Broker, load};
    use crate::agent::devices::AppDb;
    use crate::agent::hold::{self, Capture};
    use crate::agent::run::{Light, Notify, Parts};
    use crate::agent::store::{CaptureId, Store};
    use crate::agent::testing::{Net, response, temp_dir};
    use crate::agent::token::{StoredToken, Token};
    use crate::state::key;

    const OWNER: &str = "user-1";
    const EPOCH: i64 = 5;
    const REQ: &str = "fedcba9876543210";
    const LINK: &str = "https://teams.microsoft.com/meet/123456789012?p=abc";
    const STATUS: &str = r#"{"at":1,"expiresOn":9999999999,"refused":false,"session":true}"#;

    fn id(n: u32) -> String {
        format!("{n:032x}")
    }

    struct Quiet;

    impl Notify for Quiet {
        fn message<'a>(&'a self, _: &'a str, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn alert<'a>(&'a self, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 1 })
        }
        fn notice<'a>(&'a self, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 1 })
        }
        fn call<'a>(&'a self, _: &'a str, _: &'a str, _: i64, _: i64, _: bool) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 1 })
        }
        fn device_count(&self) -> usize {
            1
        }
    }

    /// what a test runs when the authorization of a worker is asked
    type AuthzHook = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

    /// A light slot of a test: its Light on its own folders, its app.db row, the workers its calls started.
    struct Lab {
        light: Rc<Light>,
        app: Rc<AppDb>,
        app_file: std::path::PathBuf,
        started: Started,
        /// run when the authorization of a worker is asked (between the two samples of its pin)
        on_authz: AuthzHook,
        /// how long a run takes to end after its abort (ms)
        slow_end: std::cell::Cell<u64>,
        /// a worker of this slot says it can join as soon as its calls started
        auto_ready: std::cell::Cell<bool>,
    }

    fn lab(slot: i64, broker: bool) -> Lab {
        let dir = temp_dir();
        let mut env: Env = [("ACCOUNT", slot.to_string()), ("DOMAIN", "relay.example".to_string())].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        env.insert("DB_PATH".into(), dir.join("messages.db").display().to_string());
        env.insert("APP_DB".into(), dir.join("app.db").display().to_string());
        let config = load(&env).expect("config");
        let store = Store::open(&config.db_path).expect("store");
        let capture = CaptureId::parse("capture-1").expect("id");
        store.begin_meeting_capture(&capture).expect("begin");
        store.finish_meeting_capture(&capture).expect("finish");
        store.set_state(key::LIGHT_TOKEN, STATUS);
        StoredToken {
            refresh_token: "rt".into(),
            client_id: "client".into(),
            tenant_id: "tenant".into(),
            region: "emea".into(),
            expires_on: 9_999_999_999,
            capture_id: Some(json!("capture-1")),
        }
        .save(&config.light_token_file)
        .expect("token");
        let app_file = config.app_db.clone();
        let c = crate::appdb::open(app_file.to_str().expect("path")).expect("db");
        crate::appdb::migrate(&c).expect("schema");
        c.execute(&format!("INSERT INTO teams_accounts(slot, owner_id, added, light) VALUES({slot}, '{OWNER}', {EPOCH}, 1)"), []).expect("row");
        let net = Net::new();
        let on_authz: AuthzHook = Rc::default();
        let hook = on_authz.clone();
        net.respond(move |s| {
            let run = hook.borrow().clone();
            if let Some(run) = run.filter(|_| s.url.contains("/authsvc/")) {
                run();
            }
            response(200, &[], r#"{"access_token":"t","expires_in":3600,"token":"t","tokens":{"skypeToken":"s"}}"#)
        });
        let shared = broker.then(|| Broker { url: "http://agent:8180".into(), key: "k".into(), account: "shared".into(), region: "emea".into() });
        let token = Rc::new(Token::new(config.light_token_file.clone(), shared, net.http()));
        let app = Rc::new(AppDb::new(config.app_db.clone(), config.slot));
        let (spawn, started) = spawner();
        let light = Light::new(Parts {
            config,
            store,
            notifier: Rc::new(Quiet),
            token,
            http: net.http(),
            calls_wanted: Box::new(|| true),
            status: None,
            spawn,
        });
        Lab { light, app, app_file, started, on_authz, slow_end: std::cell::Cell::new(0), auto_ready: std::cell::Cell::new(false) }
    }

    impl Lab {
        fn calls(&self) -> Rc<NativeCalls> {
            self.light.calls.borrow().clone().expect("calls")
        }

        fn worker(&self, n: usize) -> Rc<dyn Worker> {
            self.started.borrow()[n].2.worker.clone()
        }

        fn sql(&self, text: &str) {
            sql_on(&self.app_file, text);
        }
    }

    fn sql_on(file: &std::path::Path, text: &str) {
        crate::appdb::open(file.to_str().expect("path")).expect("db").execute_batch(text).expect("sql");
    }

    /// The host over the labs of the slots: each run registers its slot and starts its calls, as a slot does; slot 6 has a
    /// run that never ends.
    fn lab_host(labs: &[(i64, Rc<Lab>)]) -> (Rc<SlotHost>, Rc<RefCell<Vec<Value>>>) {
        let labs: HashMap<i64, Rc<Lab>> = labs.iter().cloned().collect();
        let runner: SlotRunner = Rc::new(move |slot, _env, abort| {
            let lab = labs.get(&slot).cloned();
            Box::pin(async move {
                let Some(lab) = lab else { return futures_util::future::pending().await };
                // the same function the slot runs through: registered before the loop, revoked after it
                crate::agent::slot::registered_run(slot, lab.light.clone(), lab.app.clone(), abort.clone(), |l| async move {
                    assert!(hold::registered(slot), "registered before the run starts");
                    let calls = NativeCalls::new(&l, l.spawn.clone());
                    *l.calls.borrow_mut() = Some(calls.clone());
                    calls.start().await.map_err(|e| e.to_string())?;
                    if lab.auto_ready.get() {
                        let worker: Rc<dyn Worker> = lab.started.borrow().last().expect("worker").2.worker.clone();
                        calls.on_message(&worker, json!({ "stage": "worker-ready", "caps": ["join"] }));
                    }
                    abort.wait().await;
                    tokio::time::sleep(Duration::from_millis(lab.slow_end.get())).await;
                    calls.stop();
                    Ok(())
                })
                .await
            })
        });
        let sent: Rc<RefCell<Vec<Value>>> = Rc::default();
        let s = sent.clone();
        (SlotHost::new(runner, Box::new(move |m| s.borrow_mut().push(m)), FAST), sent)
    }

    fn start_op(slot: i64) -> Value {
        json!({ "op": "start", "slot": slot, "env": { "ACCOUNT": slot.to_string() } })
    }

    fn put_op(slot: i64, id: &str) -> Value {
        json!({ "op": "input", "slot": slot, "id": id, "req": REQ, "link": LINK, "owner": OWNER, "epoch": EPOCH })
    }

    fn probe_op(slot: i64, id: &str, wait_ms: u64) -> Value {
        json!({ "op": "input", "slot": slot, "id": id, "req": REQ, "probe": true, "owner": OWNER, "epoch": EPOCH, "wait_ms": wait_ms })
    }

    fn revoke_op(slot: i64, id: &str) -> Value {
        json!({ "op": "input", "slot": slot, "id": id, "req": REQ })
    }

    fn acks(sent: &Rc<RefCell<Vec<Value>>>) -> Vec<Value> {
        sent.borrow().iter().filter(|m| m["event"] == "input-ack").cloned().collect()
    }

    /// The acknowledgement of one op, as `(op, ok, reason)`.
    async fn ask(host: &SlotHost, sent: &Rc<RefCell<Vec<Value>>>, m: Value) -> (String, bool, String) {
        let before = acks(sent).len();
        host.handle(m).await;
        let all = acks(sent);
        assert_eq!(all.len(), before + 1, "exactly one acknowledgement");
        let a = &all[before];
        (a["op"].as_str().unwrap_or("").into(), a["ok"] == true, a["reason"].as_str().unwrap_or("").into())
    }

    fn answer(op: &str, ok: bool, reason: &str) -> (String, bool, String) {
        (op.into(), ok, reason.into())
    }

    #[test]
    fn the_input_op_is_decided_and_acknowledged_by_the_host() {
        run(async {
            let (l7, l8) = (Rc::new(lab(7, false)), Rc::new(lab(8, true)));
            let (host, sent) = lab_host(&[(7, l7.clone()), (8, l8.clone())]);
            host.handle(start_op(7)).await;
            host.handle(start_op(8)).await;
            until(|| l7.started.borrow().len() == 1 && l8.started.borrow().len() == 1).await;

            // no worker has said it can join: nothing is held, whatever is asked
            assert_eq!(ask(&host, &sent, put_op(7, &id(1))).await, answer("put", false, "unsupported"));
            assert_eq!(ask(&host, &sent, probe_op(7, &id(1), 2000)).await, answer("probe", false, "unsupported"));
            assert_eq!(hold::count(), 0);
            assert!(sent.borrow().iter().any(|m| m["slot"] == 7 && m["event"] == "started"));

            // the consumer of the readiness message: no caps, the caps of a child that is not the current one, then the real one
            let calls = l7.calls();
            let (current, stale): (Rc<dyn Worker>, Rc<dyn Worker>) =
                (l7.worker(0), Rc::new(FakeWorker { sent: RefCell::default(), kills: RefCell::default(), exited: std::cell::Cell::new(false) }));
            for (m, from, joined) in [
                (json!({ "stage": "worker-ready" }), &current, "0"),
                (json!({ "stage": "worker-ready", "caps": ["other"] }), &current, "0"),
                (json!({ "stage": "worker-ready", "caps": ["join"] }), &stale, "0"),
                (json!({ "stage": "worker-ready", "caps": ["join"] }), &current, "1"),
            ] {
                l7.light.store.set_state(key::CALL_AUDIO, "0");
                calls.on_message(from, m);
                assert_eq!(l7.light.store.get_state(key::CALL_AUDIO), "1", "call_audio is set as before");
                assert_eq!(l7.light.store.get_state(key::CALL_JOIN), joined);
            }

            // a worker of a shared account never advertises Join
            let calls8 = l8.calls();
            calls8.on_message(&l8.worker(0), json!({ "stage": "worker-ready", "caps": ["join"] }));
            assert_eq!(l8.light.store.get_state(key::CALL_JOIN), "0");
            assert_eq!(ask(&host, &sent, put_op(8, &id(1))).await, answer("put", false, "unsupported"));
            assert_eq!(ask(&host, &sent, probe_op(8, &id(1), 2000)).await, answer("probe", false, "unsupported"));
            assert_eq!(hold::count(), 0);

            // a put and a probe of the owner and the epoch of the slot; the stamp stays with the input
            assert_eq!(ask(&host, &sent, put_op(7, &id(1))).await, answer("put", true, ""));
            assert_eq!(hold::count(), 1);
            assert_eq!(ask(&host, &sent, probe_op(7, &id(2), 2000)).await, answer("probe", true, ""));
            assert_eq!(hold::count(), 1, "a probe changes no hold");
            let (link, stamp) = hold::take_input(7, &id(1)).expect("held");
            assert_eq!((link.as_str(), Some(stamp)), (LINK, hold::sign_in(7)));
            let ack = acks(&sent).pop().expect("ack");
            assert_eq!((ack["slot"].clone(), ack["id"].clone(), ack["req"].clone()), (json!(7), json!(probe_id()), json!(REQ)));

            // every refusal puts nothing
            assert_eq!(ask(&host, &sent, put_op(9, &id(1))).await, answer("put", false, "inactive"));
            assert_eq!(ask(&host, &sent, probe_op(9, &id(1), 2000)).await, answer("probe", false, "inactive"));
            for (m, reason) in [
                (json!({ "op": "input", "slot": 7, "id": id(3), "req": REQ, "link": LINK, "owner": "someone-else", "epoch": EPOCH }), "rebound"),
                (json!({ "op": "input", "slot": 7, "id": id(3), "req": REQ, "link": LINK, "owner": OWNER, "epoch": EPOCH + 1 }), "rebound"),
                (put_op(7, "not-an-id"), "malformed"),
                (put_op(7, &id(0xabc).to_uppercase()), "malformed"),
                (json!({ "op": "input", "slot": 7, "id": id(3), "req": REQ, "link": LINK }), "malformed"),
                (json!({ "op": "input", "slot": 7, "id": id(3), "req": REQ, "link": LINK, "probe": true, "owner": OWNER, "epoch": EPOCH }), "malformed"),
            ] {
                let op = if m["probe"] == true { "probe" } else { "put" };
                assert_eq!(ask(&host, &sent, m).await, answer(op, false, reason));
            }
            assert!(ask(&host, &sent, probe_op(7, &id(3), 2000)).await.1);
            assert_eq!(hold::count(), 0);
            for n in 10..14 {
                assert_eq!(ask(&host, &sent, put_op(7, &id(n))).await, answer("put", true, ""));
            }
            assert_eq!(ask(&host, &sent, put_op(7, &id(14))).await, answer("put", false, "cap"));
            assert_eq!(ask(&host, &sent, probe_op(7, &id(14), 2000)).await, answer("probe", true, ""), "a probe is not an input");
            assert_eq!(hold::count(), 4);

            // a revoke is acknowledged
            assert_eq!(ask(&host, &sent, revoke_op(7, &id(10))).await, answer("revoke", true, ""));
            assert!(hold::take_input(7, &id(10)).is_none());
            for n in 11..14 {
                hold::revoke_input(7, &id(n));
            }

            // the row of the slot while it refreshes: no binding to hold on, and the call sync clears Join and brings it back
            l7.sql("UPDATE teams_accounts SET refreshing = 1");
            assert_eq!(ask(&host, &sent, put_op(7, &id(30))).await, answer("put", false, "unsupported"));
            calls.refresh_join();
            assert_eq!(l7.light.store.get_state(key::CALL_JOIN), "0");
            l7.sql("UPDATE teams_accounts SET refreshing = 0");
            calls.refresh_join();
            assert_eq!(l7.light.store.get_state(key::CALL_JOIN), "1");
            assert_eq!(ask(&host, &sent, put_op(7, &id(30))).await, answer("put", true, ""));
            hold::revoke_input(7, &id(30));

            // a worker started while the row says it is refreshing is pinned all the same: Join follows the flag, not the pin
            l7.sql("UPDATE teams_accounts SET refreshing = 1");
            let refreshing = NativeCalls::new(&l7.light, l7.light.spawn.clone());
            refreshing.start().await.expect("started");
            l7.sql("UPDATE teams_accounts SET refreshing = 0");
            *l7.light.calls.borrow_mut() = Some(refreshing.clone());
            let last = l7.started.borrow().len() - 1;
            refreshing.on_message(&l7.worker(last), json!({ "stage": "worker-ready", "caps": ["join"] }));
            assert_eq!(l7.light.store.get_state(key::CALL_JOIN), "1");
            assert_eq!(ask(&host, &sent, put_op(7, &id(33))).await, answer("put", true, ""));
            hold::revoke_input(7, &id(33));

            // a row that changes owner between the two samples of the pin gives no pin
            let file = l7.app_file.clone();
            *l7.on_authz.borrow_mut() = Some(Rc::new(move || sql_on(&file, "UPDATE teams_accounts SET owner_id = 'intruder'")));
            let moved = NativeCalls::new(&l7.light, l7.light.spawn.clone());
            moved.start().await.expect("started");
            *l7.on_authz.borrow_mut() = None;
            l7.sql(&format!("UPDATE teams_accounts SET owner_id = '{OWNER}'"));
            *l7.light.calls.borrow_mut() = Some(moved.clone());
            let last = l7.started.borrow().len() - 1;
            moved.on_message(&l7.worker(last), json!({ "stage": "worker-ready", "caps": ["join"] }));
            assert_eq!(l7.light.store.get_state(key::CALL_JOIN), "0");
            assert_eq!(ask(&host, &sent, put_op(7, &id(34))).await, answer("put", false, "unsupported"));
            assert_eq!(hold::count(), 0);

            // a child started while the sign-in was refused has no stamp: it never joins, whatever it announces
            l7.light.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":9999999999,"refused":true}"#);
            let unstamped = NativeCalls::new(&l7.light, l7.light.spawn.clone());
            unstamped.start().await.expect("started");
            l7.light.store.set_state(key::LIGHT_TOKEN, STATUS);
            *l7.light.calls.borrow_mut() = Some(unstamped.clone());
            unstamped.on_message(&l7.worker(l7.started.borrow().len() - 1), json!({ "stage": "worker-ready", "caps": ["join"] }));
            assert_eq!(l7.light.store.get_state(key::CALL_JOIN), "0");
            assert_eq!(ask(&host, &sent, put_op(7, &id(31))).await, answer("put", false, "unsupported"));
            assert_eq!(ask(&host, &sent, probe_op(7, &id(31), 2000)).await, answer("probe", false, "unsupported"));
            assert_eq!(hold::count(), 0);

            // ops queued behind a start that holds the slot are decided after it, in the order they came: the events and the
            // ops, not their results, which depend on how soon the new worker is ready (a revoke that overtook the put would
            // come first)
            l7.slow_end.set(150);
            l7.auto_ready.set(true);
            let before = sent.borrow().len();
            let (h1, h2, h3) = (host.clone(), host.clone(), host.clone());
            let restart = tokio::task::spawn_local(async move { h1.handle(json!({ "op": "start", "slot": 7, "env": { "ACCOUNT": "7", "RUN": "2" } })).await });
            let first = tokio::task::spawn_local(async move { h2.handle(put_op(7, &id(20))).await });
            let second = tokio::task::spawn_local(async move { h3.handle(revoke_op(7, &id(20))).await });
            let _ = (restart.await, first.await, second.await);
            let seen: Vec<(String, String, bool)> = sent.borrow()[before..]
                .iter()
                .map(|m| (m["event"].as_str().unwrap_or("").to_string(), m["op"].as_str().unwrap_or("").to_string(), m["ok"] == true))
                .collect();
            let order: Vec<(String, String)> = seen.into_iter().map(|(event, op, _)| (event, op)).collect();
            let expected = [("started", ""), ("input-ack", "put"), ("input-ack", "revoke")].map(|(a, b)| (a.to_string(), b.to_string()));
            assert_eq!(order, expected);
            assert_eq!(hold::count(), 0);
            // the restarted worker, once it can join, takes a put
            let restarted = l7.calls();
            until(|| restarted.join_binding().is_some()).await;
            assert_eq!(ask(&host, &sent, put_op(7, &id(21))).await, answer("put", true, ""));
            hold::revoke_input(7, &id(21));
            l7.slow_end.set(0);
            l7.auto_ready.set(false);

            // an op queued behind a stop is decided after it
            let before = sent.borrow().len();
            let (h1, h2) = (host.clone(), host.clone());
            let stopping = tokio::task::spawn_local(async move { h1.handle(json!({ "op": "stop", "slot": 7 })).await });
            let asking = tokio::task::spawn_local(async move { h2.handle(put_op(7, &id(32))).await });
            let _ = (stopping.await, asking.await);
            let events: Vec<String> = sent.borrow()[before..].iter().map(|m| m["event"].as_str().unwrap_or("").to_string()).collect();
            assert_eq!(events, ["stopped", "input-ack"]);
            assert_eq!(acks(&sent).pop().expect("ack")["reason"], "inactive");

            // a probe that waited in the queue longer than its own wait is dropped, and sends no acknowledgement
            host.handle(start_op(6)).await;
            let before = acks(&sent).len();
            let (h1, h2, h3) = (host.clone(), host.clone(), host.clone());
            let stop = tokio::task::spawn_local(async move { h1.handle(json!({ "op": "stop", "slot": 6 })).await });
            let late = tokio::task::spawn_local(async move { h2.handle(probe_op(6, &id(40), 50)).await });
            let patient = tokio::task::spawn_local(async move { h3.handle(probe_op(6, &id(41), 5000)).await });
            let _ = (stop.await, late.await, patient.await);
            let got = acks(&sent)[before..].to_vec();
            assert_eq!(got.len(), 1);
            assert_eq!((got[0]["id"].clone(), got[0]["reason"].clone()), (json!(id(41)), json!("inactive")));

            // the same behind a start: a probe whose wait ran out in the queue is dropped, the patient one is answered
            host.handle(start_op(6)).await;
            let before = acks(&sent).len();
            let (h1, h2, h3) = (host.clone(), host.clone(), host.clone());
            let restart = tokio::task::spawn_local(async move { h1.handle(json!({ "op": "start", "slot": 6, "env": { "ACCOUNT": "6", "RUN": "2" } })).await });
            let late = tokio::task::spawn_local(async move { h2.handle(probe_op(6, &id(42), 50)).await });
            let patient = tokio::task::spawn_local(async move { h3.handle(probe_op(6, &id(43), 5000)).await });
            let _ = (restart.await, late.await, patient.await);
            let got = acks(&sent)[before..].to_vec();
            assert_eq!(got.len(), 1);
            assert_eq!((got[0]["id"].clone(), got[0]["reason"].clone()), (json!(id(43)), json!("inactive")));
            host.shutdown(Duration::from_millis(50)).await;
        });
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn probe_id() -> String {
        id(2)
    }

    #[test]
    fn ending_rebinding_or_restarting_a_slot_revokes_its_holds() {
        run(async {
            let (host, _calls, sent) = setup(Rc::new(|slot, n, a| {
                if slot == 5 && n == 1 {
                    // a run that does not end when it is aborted
                    hold::register_with(slot, Rc::new(|| Some(Capture::Legacy)), a);
                    return Box::pin(futures_util::future::pending());
                }
                if slot == 4 && n == 1 {
                    hold::register_with(slot, Rc::new(|| Some(Capture::Legacy)), a);
                    hold::put_input(slot, &id(1), "link".into(), hold::sign_in(slot).expect("bound")).expect("put");
                    return Box::pin(async { Err("down".to_string()) });
                }
                if slot == 4 {
                    return until_abort(a);
                }
                hold::register_with(slot, Rc::new(|| Some(Capture::Legacy)), a.clone());
                until_abort(a)
            }));
            let put = |slot: i64| hold::put_input(slot, &id(1), "link".into(), hold::sign_in(slot).expect("bound")).expect("put");

            // a stop: the slot's hold goes, another slot's stays
            for slot in [2, 3] {
                host.handle(json!({ "op": "start", "slot": slot, "env": env(&[("A", "1")]) })).await;
            }
            settle().await;
            put(2);
            put(3);
            hold::observe(2, "chat", "thread", OWNER, EPOCH, hold::sign_in(2).expect("bound"));
            host.handle(json!({ "op": "stop", "slot": 2 })).await;
            assert!(hold::take_input(2, &id(1)).is_none() && !hold::registered(2) && hold::count() == 1);
            assert!(hold::registered(3) && hold::take_input(3, &id(1)).is_some());

            // a start with another environment: the old run's hold goes before the new run registers
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[("A", "1")]) })).await;
            settle().await;
            put(3);
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[("A", "2")]) })).await;
            assert!(hold::take_input(3, &id(1)).is_none());
            settle().await;
            assert!(hold::registered(3) && hold::sign_in(3).is_some());
            put(3);

            // the restart after an exit: revoked before the delay, and the new run has not registered
            host.handle(json!({ "op": "start", "slot": 4, "env": env(&[]) })).await;
            until(|| sent.borrow().iter().any(|m| m["slot"] == 4 && m["event"] == "exited")).await;
            assert!(hold::take_input(4, &id(1)).is_none() && !hold::registered(4));
            until(|| sent.borrow().iter().filter(|m| m["slot"] == 4 && m["event"] == "started").count() == 2).await;
            assert!(!hold::registered(4));
            assert!(hold::take_input(3, &id(1)).is_some(), "another slot's hold is untouched");

            // a stop that gave up waiting for its run: a replacement started over it cannot join
            host.handle(json!({ "op": "start", "slot": 5, "env": env(&[]) })).await;
            settle().await;
            assert!(hold::sign_in(5).is_some());
            host.handle(json!({ "op": "stop", "slot": 5 })).await;
            host.handle(json!({ "op": "start", "slot": 5, "env": env(&[]) })).await;
            settle().await;
            assert!(hold::registered(5));
            assert!(hold::sign_in(5).is_none(), "the replacement started over an unfinished predecessor");
            // one that ended in time is not in the way
            host.handle(json!({ "op": "stop", "slot": 3 })).await;
            host.handle(json!({ "op": "start", "slot": 3, "env": env(&[("A", "3")]) })).await;
            settle().await;
            assert!(hold::sign_in(3).is_some());
            host.shutdown(Duration::from_millis(50)).await;
            assert!(!hold::registered(3));
        });
    }
}
