//! What the light host holds in its own memory for the meeting join: the link of a pasted meeting, once and for at most
//! 60 s, and the observations of live meeting chats; the registration of each light run and the sign-in binding it
//! proves. Nothing here is written anywhere: a restart ends it all.

use super::devices::AppDb;
use super::host::Abort;
use super::run::Light;
use super::store::{CaptureId, CaptureState};
use super::token::StoredToken;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const INPUT_TTL: Duration = Duration::from_secs(60);
pub const OBS_TTL: Duration = Duration::from_secs(120);
const PER_SLOT: usize = 4;
const IN_ALL: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Cap,
    Malformed,
}

/// The capture a light run is bound to: an account saved before the capture id existed, or one capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capture {
    Legacy,
    Captured(CaptureId),
}

/// A valid local sign-in of one registered run: its run id and its capture. Opaque, compared only with another one.
#[derive(Clone, PartialEq, Eq)]
pub struct SignIn {
    run: u64,
    capture: Capture,
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignIn")
    }
}

/// An observation of a meeting chat, as `observation` returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    pub chat: String,
    pub thread: String,
    pub owner: String,
    pub epoch: i64,
    pub stamp: SignIn,
}

struct Input {
    link: String,
    stamp: SignIn,
    serial: u64,
}

struct Obs {
    id: String,
    seen: Observed,
    serial: u64,
}

/// What a registration samples: the capture the sign-in of its run proves now.
type Sampler = Rc<dyn Fn() -> Option<Capture>>;

/// The capture row as one read of it gives it.
type Fence = Result<Option<CaptureState>, ()>;

struct Reg {
    sampler: Sampler,
    light: Weak<Light>,
    app_db: Option<Rc<AppDb>>,
    abort: Abort,
    run: u64,
    pinned: Option<Capture>,
}

#[derive(Default)]
struct Hold {
    inputs: HashMap<(i64, String), Input>,
    obs: HashMap<i64, Vec<Obs>>,
    regs: HashMap<i64, Reg>,
    /// slots whose previous run was not seen to finish when the next one started
    unfinished: HashMap<i64, u32>,
    serial: u64,
    runs: u64,
}

thread_local! {
    static HOLD: RefCell<Hold> = RefCell::default();
}

fn with<T>(f: impl FnOnce(&mut Hold) -> T) -> T {
    HOLD.with(|h| f(&mut h.borrow_mut()))
}

/// The id of an input: 32 lower-case hexadecimal characters, as the route makes it.
pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn expire(after: Duration, then: impl FnOnce() + 'static) {
    tokio::task::spawn_local(async move {
        tokio::time::sleep(after).await;
        then();
    });
}

/// Holds `link` once for `INPUT_TTL` from this acceptance: its own timer removes it, whatever is asked meanwhile.
/// A key already held is replaced, link and stamp, by a new entry with a timer of its own (the earlier timer finds another
/// serial and removes nothing); it is not counted as one more input.
pub fn put_input(slot: i64, id: &str, link: String, stamp: SignIn) -> Result<(), Refusal> {
    if !valid_id(id) {
        return Err(Refusal::Malformed);
    }
    let serial = with(|h| {
        let key = (slot, id.to_string());
        if !h.inputs.contains_key(&key) {
            let mine = h.inputs.keys().filter(|k| k.0 == slot).count();
            if mine >= PER_SLOT || h.inputs.len() >= IN_ALL {
                return Err(Refusal::Cap);
            }
        }
        h.serial += 1;
        h.inputs.insert(key, Input { link, stamp, serial: h.serial });
        Ok(h.serial)
    })?;
    let id = id.to_string();
    expire(INPUT_TTL, move || {
        with(|h| {
            let key = (slot, id);
            if h.inputs.get(&key).is_some_and(|e| e.serial == serial) {
                h.inputs.remove(&key);
            }
        })
    });
    Ok(())
}

/// The link and the stamp it was put with, once: the entry is gone. No wait.
pub fn take_input(slot: i64, id: &str) -> Option<(String, SignIn)> {
    with(|h| h.inputs.remove(&(slot, id.to_string()))).map(|e| (e.link, e.stamp))
}

pub fn revoke_input(slot: i64, id: &str) {
    with(|h| h.inputs.remove(&(slot, id.to_string())));
}

fn hex16() -> String {
    crate::agent::random_bytes(8).iter().map(|b| format!("{b:02x}")).collect()
}

/// The observation of a chat: the same identity keeps its `obs` and renews the expiry, anything else is a new one that
/// replaces the earlier observation of that chat.
pub fn observe(slot: i64, chat: &str, thread: &str, owner: &str, epoch: i64, stamp: SignIn) -> String {
    let seen = Observed { chat: chat.into(), thread: thread.into(), owner: owner.into(), epoch, stamp };
    let (id, serial) = with(|h| {
        h.serial += 1;
        let serial = h.serial;
        let list = h.obs.entry(slot).or_default();
        if let Some(e) = list.iter_mut().find(|e| e.seen == seen) {
            e.serial = serial;
            return (e.id.clone(), serial);
        }
        list.retain(|e| e.seen.chat != seen.chat);
        let id = hex16();
        list.push(Obs { id: id.clone(), seen, serial });
        (id, serial)
    });
    let key = id.clone();
    expire(OBS_TTL, move || {
        with(|h| {
            if let Some(list) = h.obs.get_mut(&slot) {
                list.retain(|e| !(e.id == key && e.serial == serial));
            }
        })
    });
    id
}

pub fn observation(slot: i64, obs: &str) -> Option<Observed> {
    with(|h| h.obs.get(&slot).and_then(|l| l.iter().find(|e| e.id == obs)).map(|e| e.seen.clone()))
}

pub fn forget_observation(slot: i64, chat: &str) {
    with(|h| {
        if let Some(list) = h.obs.get_mut(&slot) {
            list.retain(|e| e.seen.chat != chat);
        }
    })
}

/// Every input and observation of the slot; its registration stays.
pub fn forget_slot_work(slot: i64) {
    with(|h| {
        h.inputs.retain(|k, _| k.0 != slot);
        h.obs.remove(&slot);
    })
}

/// Inputs, observations and the registration of the slot.
pub fn revoke_slot(slot: i64) {
    with(|h| {
        h.inputs.retain(|k, _| k.0 != slot);
        h.obs.remove(&slot);
        h.regs.remove(&slot);
    })
}

/// The same for the run that `abort` belongs to: a run that ends late does not take a newer registration with it.
pub fn revoke_run(slot: i64, abort: &Abort) {
    let mine = with(|h| h.regs.get(&slot).is_some_and(|r| r.abort.same(abort)));
    if mine {
        revoke_slot(slot);
    }
}

/// A run of `slot` that was stopped is not known to be over (the stop gave up waiting): while one is counted, the
/// registration of the slot is ineligible, and `mark_finished` uncounts it.
pub fn mark_unfinished(slot: i64) {
    with(|h| *h.unfinished.entry(slot).or_default() += 1);
}

pub fn mark_finished(slot: i64) {
    with(|h| {
        if let Some(n) = h.unfinished.get_mut(&slot) {
            *n -= 1;
            if *n == 0 {
                h.unfinished.remove(&slot);
            }
        }
    });
}

fn register(slot: i64, sampler: Sampler, light: Weak<Light>, app_db: Option<Rc<AppDb>>, abort: Abort) {
    let ineligible = with(|h| h.unfinished.contains_key(&slot));
    let pinned = if ineligible { None } else { sampler() };
    with(|h| {
        h.runs += 1;
        let run = h.runs;
        h.regs.insert(slot, Reg { sampler, light, app_db, abort, run, pinned });
    });
}

/// The run of a slot, before its loop: a fresh run id and the capture its sign-in proves now, pinned for the run.
pub fn register_slot(slot: i64, light: Weak<Light>, app_db: Rc<AppDb>, abort: Abort) {
    let l = light.clone();
    register(slot, Rc::new(move || l.upgrade().and_then(|l| l.meeting_capture())), light, Some(app_db), abort);
}

#[cfg(test)]
pub fn register_with(slot: i64, sampler: Sampler, abort: Abort) {
    register(slot, sampler, Weak::new(), None, abort);
}

pub fn registered(slot: i64) -> bool {
    with(|h| h.regs.get(&slot).is_some_and(|r| !r.abort.aborted()))
}

pub fn light(slot: i64) -> Option<Rc<Light>> {
    with(|h| h.regs.get(&slot).and_then(|r| r.light.upgrade()))
}

pub fn app_db(slot: i64) -> Option<Rc<AppDb>> {
    with(|h| h.regs.get(&slot).and_then(|r| r.app_db.clone()))
}

/// The sign-in of the registered run, when the capture its sign-in proves now is the one pinned at registration. A
/// sample that does not match clears the work of the slot and is never a match for anything.
pub fn sign_in(slot: i64) -> Option<SignIn> {
    let (sampler, pinned, run, abort) = with(|h| h.regs.get(&slot).map(|r| (r.sampler.clone(), r.pinned.clone(), r.run, r.abort.clone())))?;
    let now = if abort.aborted() { None } else { sampler() };
    match (pinned, now) {
        (Some(p), Some(n)) if p == n => Some(SignIn { run, capture: p }),
        _ => {
            forget_slot_work(slot);
            None
        }
    }
}

/// What the capture of a sign-in is, from what the store and the token file say; None unless everything agrees.
pub struct Reads<'a> {
    /// the capture row: Err when it cannot be read
    pub fence: &'a dyn Fn() -> Fence,
    /// the status row of the sign-in as JSON; None when missing or unreadable
    pub status: &'a dyn Fn() -> Option<Value>,
    /// the saved token with its capture id; None when missing or unreadable
    pub token: &'a dyn Fn() -> Option<StoredToken>,
    pub broker: bool,
    pub signed_out: bool,
}

pub fn capture_from(r: &Reads) -> Option<Capture> {
    if r.broker || r.signed_out {
        return None;
    }
    let before = (r.fence)().ok()?;
    let status = (r.status)()?;
    if status.get("refused") != Some(&Value::Bool(false)) {
        return None;
    }
    let token = (r.token)()?;
    let after = (r.fence)().ok()?;
    if before != after {
        return None;
    }
    match before {
        None => token.capture_id.is_none().then_some(Capture::Legacy),
        Some(CaptureState::Pending(_)) => None,
        Some(CaptureState::Ready(id)) => (token.capture_id == Some(Value::String(id.as_str().to_string()))).then_some(Capture::Captured(id)),
    }
}

#[cfg(test)]
pub fn count() -> usize {
    with(|h| h.inputs.len() + h.obs.values().map(Vec::len).sum::<usize>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::run;
    use serde_json::json;
    use std::cell::Cell;

    const MARKER: &str = "LINK-MARKER-7f3a9c";

    type Spoil = Box<dyn Fn(&World)>;

    fn id(n: u32) -> String {
        format!("{n:032x}")
    }

    fn stamp(run: u64) -> SignIn {
        SignIn { run, capture: Capture::Legacy }
    }

    fn paused<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().expect("runtime");
        tokio::task::LocalSet::new().block_on(&rt, f)
    }

    async fn after(s: u64) {
        tokio::time::sleep(Duration::from_secs(s)).await;
    }

    #[test]
    fn an_input_is_taken_once_by_its_slot_and_id() {
        run(async {
            put_input(1, &id(1), "link-a".into(), stamp(1)).expect("put");
            assert!(take_input(1, &id(2)).is_none() && take_input(2, &id(1)).is_none());
            assert_eq!(take_input(1, &id(1)), Some(("link-a".to_string(), stamp(1))));
            assert!(take_input(1, &id(1)).is_none());
            assert_eq!(count(), 0);
        });
    }

    #[test]
    fn an_input_leaves_by_its_own_timer_with_no_later_request() {
        paused(async {
            put_input(1, &id(1), "link".into(), stamp(1)).expect("put");
            put_input(2, &id(1), "other".into(), stamp(1)).expect("put");
            observe(1, "chat", "thread", "owner", 5, stamp(1));
            assert_eq!(count(), 3);
            after(59).await;
            assert_eq!(count(), 3);
            after(2).await;
            // the two inputs went at 60 s, with nothing asked of the hold; the observation lasts 120 s
            assert_eq!(count(), 1);
            after(60).await;
            assert_eq!(count(), 0);
        });
    }

    #[test]
    fn revoking_a_slot_drops_its_inputs_and_observations_and_nothing_put_before_it_can_be_taken() {
        run(async {
            let abort = Abort::new();
            register_with(1, Rc::new(|| Some(Capture::Legacy)), abort.clone());
            register_with(2, Rc::new(|| Some(Capture::Legacy)), Abort::new());
            for slot in [1, 2] {
                put_input(slot, &id(1), "a".into(), stamp(1)).expect("put");
                put_input(slot, &id(2), "b".into(), stamp(1)).expect("put");
                observe(slot, "chat", "thread", "owner", 5, stamp(1));
            }
            assert_eq!(count(), 6);
            forget_slot_work(1);
            assert_eq!(count(), 3);
            assert!(registered(1) && sign_in(1).is_some(), "the work goes, the registration stays");
            put_input(1, &id(3), "c".into(), stamp(1)).expect("put");
            revoke_slot(1);
            assert!(take_input(1, &id(1)).is_none() && take_input(1, &id(3)).is_none());
            assert!(!registered(1) && sign_in(1).is_none());
            assert_eq!(count(), 3);
            assert!(take_input(2, &id(1)).is_some() && sign_in(2).is_some());
            // a run that ends late does not take a newer registration of its slot with it
            register_with(2, Rc::new(|| Some(Capture::Legacy)), Abort::new());
            revoke_run(2, &Abort::new());
            assert!(registered(2));
        });
    }

    #[test]
    fn a_revoke_by_id_removes_one_input_and_a_stale_timer_does_not_remove_a_newer_entry() {
        paused(async {
            put_input(1, &id(1), "first".into(), stamp(1)).expect("put");
            put_input(1, &id(2), "second".into(), stamp(1)).expect("put");
            revoke_input(1, &id(1));
            assert!(take_input(1, &id(1)).is_none());
            // the same key again at 30 s: the timer of the earlier entry (60 s) must not remove it
            after(30).await;
            put_input(1, &id(1), "again".into(), stamp(1)).expect("put");
            after(35).await;
            assert!(take_input(1, &id(2)).is_none(), "its own timer removed it");
            assert_eq!(take_input(1, &id(1)).map(|e| e.0), Some("again".to_string()));
            // an observation renewed while its first timer is pending survives that timer
            let first = observe(1, "chat", "thread", "owner", 5, stamp(1));
            after(100).await;
            assert_eq!(observe(1, "chat", "thread", "owner", 5, stamp(1)), first);
            after(30).await;
            assert!(observation(1, &first).is_some(), "the first timer, at 120 s, found a newer generation");
            after(91).await;
            assert!(observation(1, &first).is_none());
        });
    }

    #[test]
    fn the_hold_keeps_four_inputs_per_slot_and_sixty_four_in_all() {
        run(async {
            for n in 1..=4 {
                put_input(1, &id(n), format!("link-{n}"), stamp(1)).expect("put");
            }
            assert_eq!(put_input(1, &id(5), "fifth".into(), stamp(1)), Err(Refusal::Cap));
            assert_eq!(put_input(1, &id(1), "replaced".into(), stamp(1)), Ok(()), "a key already held is not a fifth");
            assert_eq!(count(), 4);
            for slot in 2..=16 {
                for n in 1..=4 {
                    put_input(slot, &id(n), "x".into(), stamp(1)).expect("put");
                }
            }
            assert_eq!(count(), 64);
            assert_eq!(put_input(17, &id(1), "late".into(), stamp(1)), Err(Refusal::Cap));
            assert_eq!(put_input(1, "not-an-id", "x".into(), stamp(1)), Err(Refusal::Malformed));
            assert_eq!(count(), 64);
            for n in 1..=4 {
                assert!(take_input(1, &id(n)).is_some(), "nothing was evicted silently");
            }
            assert!(put_input(17, &id(1), "now".into(), stamp(1)).is_ok());
        });
    }

    #[test]
    fn a_take_is_immediate_and_a_put_that_returned_ok_is_takeable_at_once() {
        paused(async {
            assert!(take_input(1, &id(1)).is_none());
            put_input(1, &id(1), "link".into(), stamp(1)).expect("put");
            assert_eq!(take_input(1, &id(1)).map(|e| e.0), Some("link".to_string()));
            let first = observe(1, "chat", "thread", "owner", 5, stamp(1));
            after(100).await;
            // unchanged: the same obs, a later expiry
            assert_eq!(observe(1, "chat", "thread", "owner", 5, stamp(1)), first);
            after(50).await;
            assert!(observation(1, &first).is_some());
            // a changed thread or owner (or epoch, or stamp) is another observation and replaces the earlier of that chat
            let second = observe(1, "chat", "thread-2", "owner", 5, stamp(1));
            assert_ne!(second, first);
            assert!(observation(1, &first).is_none());
            let third = observe(1, "chat", "thread-2", "owner-2", 5, stamp(1));
            assert_ne!(third, second);
            assert!(observation(1, &second).is_none());
            assert_ne!(observe(1, "chat", "thread-2", "owner-2", 6, stamp(1)), third);
            assert_eq!(observe(1, "other", "thread-2", "owner-2", 6, stamp(1)).len(), 16);
            assert_eq!(count(), 2, "one per chat");
            let seen = observation(1, &observe(1, "chat", "thread-2", "owner-2", 6, stamp(2))).expect("seen");
            assert_eq!((seen.chat.as_str(), seen.thread.as_str(), seen.owner.as_str(), seen.epoch, seen.stamp), ("chat", "thread-2", "owner-2", 6, stamp(2)));
            forget_observation(1, "chat");
            forget_observation(1, "other");
            assert_eq!(count(), 0);
        });
    }

    #[test]
    fn nothing_in_the_hold_prints_or_errors_with_its_link() {
        run(async {
            // the path of a link through the hold, put, refused and taken, with the lines of the crate kept
            crate::push::notify::tap();
            for n in 1..=4 {
                put_input(1, &id(n), MARKER.into(), stamp(1)).expect("put");
            }
            let refused = put_input(1, &id(5), MARKER.into(), stamp(1));
            let malformed = put_input(1, "not-an-id", MARKER.into(), stamp(1));
            let obs = observe(1, "chat", "thread", "owner", 5, stamp(1));
            let seen = observation(1, &obs);
            for text in [format!("{refused:?}"), format!("{malformed:?}"), format!("{:?}", stamp(1)), format!("{:?}", Refusal::Cap), format!("{:?}", Capture::Legacy)] {
                assert!(!text.contains(MARKER), "{text}");
            }
            // the sign-in prints nothing of its capture
            let captured = SignIn { run: 3, capture: Capture::Captured(CaptureId::parse("secret-capture").expect("id")) };
            assert_eq!(format!("{captured:?}"), "SignIn");
            assert!(!format!("{seen:?}").contains(MARKER));
            // the link comes out of `take_input` and nowhere else
            let taken = take_input(1, &id(1));
            assert!(format!("{taken:?}").contains(MARKER), "the link is what take returns");
            crate::agent::warn("tap", "alive", &[]);
            let lines = crate::push::notify::tapped();
            assert!(lines.iter().any(|l| l.contains("alive")), "the tap sees what the crate writes");
            assert!(!lines.iter().any(|l| l.contains(MARKER)), "{lines:?}");
        });
    }

    /// What the store and the token file say, as a test says it.
    struct World {
        fence: RefCell<Fence>,
        second: RefCell<Option<Fence>>,
        reads: Cell<usize>,
        status: RefCell<Option<Value>>,
        token: RefCell<Option<StoredToken>>,
        broker: Cell<bool>,
        signed_out: Cell<bool>,
    }

    fn ready(id: &str) -> Option<CaptureState> {
        Some(CaptureState::Ready(CaptureId::parse(id).expect("id")))
    }

    fn token(capture: Option<Value>, secret: &str) -> StoredToken {
        StoredToken { refresh_token: secret.into(), client_id: "client".into(), tenant_id: "tenant".into(), region: "emea".into(), expires_on: 2000, capture_id: capture }
    }

    fn world(fence: Option<CaptureState>, capture: Option<Value>) -> Rc<World> {
        Rc::new(World {
            fence: RefCell::new(Ok(fence)),
            second: RefCell::default(),
            reads: Cell::new(0),
            status: RefCell::new(Some(json!({ "at": 1000, "expiresOn": 2000, "refused": false, "session": true }))),
            token: RefCell::new(Some(token(capture, "rt-1"))),
            broker: Cell::new(false),
            signed_out: Cell::new(false),
        })
    }

    fn sample(w: &World) -> Option<Capture> {
        capture_from(&Reads {
            fence: &|| {
                w.reads.set(w.reads.get() + 1);
                match (w.reads.get() % 2, w.second.borrow().clone()) {
                    (0, Some(next)) => next,
                    _ => w.fence.borrow().clone(),
                }
            },
            status: &|| w.status.borrow().clone(),
            token: &|| w.token.borrow().clone(),
            broker: w.broker.get(),
            signed_out: w.signed_out.get(),
        })
    }

    fn bind(slot: i64, w: &Rc<World>) -> Abort {
        let (w, abort) = (w.clone(), Abort::new());
        register_with(slot, Rc::new(move || sample(&w)), abort.clone());
        abort
    }

    fn matches(held: &SignIn, current: Option<SignIn>) -> bool {
        current.as_ref() == Some(held)
    }

    #[test]
    fn only_a_valid_local_capture_and_run_produce_a_sign_in_binding() {
        run(async {
            let w = world(ready("capture-1"), Some(json!("capture-1")));
            assert_eq!(sample(&w), Some(Capture::Captured(CaptureId::parse("capture-1").expect("id"))));
            assert!(sign_in(1).is_none(), "an unknown run");
            bind(1, &w);
            let held = sign_in(1).expect("bound");
            put_input(1, &id(1), "link".into(), held.clone()).expect("put");

            // a roll of the refresh token and a renewal of the same session keep the capture: the same stamp
            *w.token.borrow_mut() = Some(token(Some(json!("capture-1")), "rt-rolled"));
            *w.status.borrow_mut() = Some(json!({ "at": 1000, "expiresOn": 9000, "refused": false, "session": true }));
            assert!(matches(&held, sign_in(1)));
            assert_eq!(count(), 1, "a valid sample leaves the work alone");

            // a capture with the same times and expiry has a new id: no match, and the work of the slot is cleared
            *w.fence.borrow_mut() = Ok(ready("capture-2"));
            *w.token.borrow_mut() = Some(token(Some(json!("capture-2")), "rt-1"));
            assert!(!matches(&held, sign_in(1)));
            assert_eq!(count(), 0);
            // the old id saved late, after the new capture: unreadable as a capture, in this run and in a new one
            *w.token.borrow_mut() = Some(token(Some(json!("capture-1")), "rt-1"));
            assert!(sign_in(1).is_none());
            bind(1, &w);
            assert!(sign_in(1).is_none(), "a run registered on a mismatch never binds");
            // a new run on a consistent state has its own stamp
            *w.token.borrow_mut() = Some(token(Some(json!("capture-2")), "rt-1"));
            bind(1, &w);
            let newer = sign_in(1).expect("bound");
            assert_ne!(newer, held);
            assert!(!matches(&held, Some(newer.clone())) && matches(&newer, sign_in(1)));

            // a failed or interrupted publication, an unreadable lookup, missing or malformed metadata, a refusal
            let bad: Vec<(&str, Spoil)> = vec![
                ("pending", Box::new(|w: &World| *w.fence.borrow_mut() = Ok(Some(CaptureState::Pending(CaptureId::parse("capture-3").expect("id")))))),
                ("unreadable", Box::new(|w: &World| *w.fence.borrow_mut() = Err(()))),
                ("no token", Box::new(|w: &World| *w.token.borrow_mut() = None)),
                ("null id", Box::new(|w: &World| *w.token.borrow_mut() = Some(token(Some(Value::Null), "rt-1")))),
                ("number id", Box::new(|w: &World| *w.token.borrow_mut() = Some(token(Some(json!(2)), "rt-1")))),
                ("no id", Box::new(|w: &World| *w.token.borrow_mut() = Some(token(None, "rt-1")))),
                ("no status", Box::new(|w: &World| *w.status.borrow_mut() = None)),
                ("refused", Box::new(|w: &World| *w.status.borrow_mut() = Some(json!({ "at": 1, "expiresOn": 2, "refused": true })))),
                ("no refused field", Box::new(|w: &World| *w.status.borrow_mut() = Some(json!({ "at": 1, "expiresOn": 2 })))),
                ("refused as text", Box::new(|w: &World| *w.status.borrow_mut() = Some(json!({ "refused": "false" })))),
                ("broker", Box::new(|w: &World| w.broker.set(true))),
                ("signed out", Box::new(|w: &World| w.signed_out.set(true))),
                ("fence moved between the reads", Box::new(|w: &World| *w.second.borrow_mut() = Some(Ok(ready("capture-9"))))),
                ("fence unreadable at the second read", Box::new(|w: &World| *w.second.borrow_mut() = Some(Err(())))),
            ];
            for (what, spoil) in &bad {
                let w = world(ready("capture-2"), Some(json!("capture-2")));
                let abort = bind(2, &w);
                let held = sign_in(2).expect("bound");
                put_input(2, &id(7), "link".into(), held.clone()).expect("put");
                spoil(&w);
                assert_eq!(sample(&w), None, "{what}");
                assert!(!matches(&held, sign_in(2)) && sign_in(2).is_none(), "{what}: two unavailable samples never match");
                assert_eq!(take_input(2, &id(7)), None, "{what}: the work went with the first sample");
                // a run registered while it is spoiled never binds either
                bind(3, &w);
                assert!(sign_in(3).is_none(), "{what}");
                abort.abort();
                assert!(sign_in(2).is_none(), "{what}");
            }

            // an account saved before the capture id existed binds only in a fresh registered run
            let legacy = world(None, None);
            assert_eq!(sample(&legacy), Some(Capture::Legacy));
            assert!(sign_in(4).is_none());
            bind(4, &legacy);
            let held = sign_in(4).expect("legacy bound");
            *legacy.token.borrow_mut() = Some(token(Some(json!("capture-5")), "rt-1"));
            assert_eq!(sample(&legacy), None, "a capture id with no capture row is not legacy");
            *legacy.fence.borrow_mut() = Ok(ready("capture-5"));
            assert!(sign_in(4).is_none(), "a capture in a legacy run disables join for that run");
            bind(4, &legacy);
            let fresh = sign_in(4).expect("a new run proves the capture");
            assert_ne!(fresh, held);
            revoke_slot(4);
            assert!(sign_in(4).is_none());
        });
    }
}
