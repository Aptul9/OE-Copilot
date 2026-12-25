//! One light slot on the environment the supervisor gave it (src/agent/light/slot.ts): runs until its abort. The slot of
//! a relay on its owner's computer hands its notifications to its parent (app/src/local/engine.ts).

use super::calls::fork_worker;
use super::config::{Env, load};
use super::devices::AppDb;
use super::hold;
use super::host::Abort;
use super::run::{Light, Notify, Parts, run_light};
use super::status::StatusCollector;
use super::store::Store;
use super::token::Token;
use super::{info, warn};
use crate::push::{FcmSender, Notifier, NotifierOptions, load_service_account, load_vapid_keys};
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};
use std::rc::Rc;

/// A message to the parent of the host.
pub type ToParent = Rc<dyn Fn(Value)>;

/// The notifications of a relay: {slot, event: "push", push} to the parent, push as the relay sends it to its server
/// (PushBody of app/src/shared/relay-sync.ts).
struct ParentNotify {
    slot: i64,
    send: ToParent,
}

impl ParentNotify {
    fn push(&self, push: Value) {
        (self.send)(json!({ "slot": self.slot, "event": "push", "push": push }));
    }
}

impl Notify for ParentNotify {
    fn message<'a>(&'a self, title: &'a str, body: &'a str, chat: &'a str) -> LocalBoxFuture<'a, ()> {
        self.push(json!({ "op": "message", "title": title, "body": body, "chat": chat }));
        Box::pin(async {})
    }
    fn alert<'a>(&'a self, title: &'a str, body: &'a str) -> LocalBoxFuture<'a, usize> {
        self.push(json!({ "op": "alert", "title": title, "body": body, "urgency": "high" }));
        Box::pin(async { 0 })
    }
    fn notice<'a>(&'a self, title: &'a str, body: &'a str) -> LocalBoxFuture<'a, usize> {
        self.push(json!({ "op": "notice", "title": title, "body": body, "urgency": "high" }));
        Box::pin(async { 0 })
    }
    fn call<'a>(&'a self, caller: &'a str, state: &'a str, since: i64, seconds: i64, _answered: bool) -> LocalBoxFuture<'a, usize> {
        self.push(json!({ "op": "call", "caller": caller, "state": state, "since": since, "seconds": seconds }));
        Box::pin(async { 0 })
    }
    fn missed_call<'a>(&'a self, caller: &'a str, time: &'a str) -> LocalBoxFuture<'a, usize> {
        self.push(json!({ "op": "missedCall", "caller": caller, "time": time }));
        Box::pin(async { 0 })
    }
    fn device_count(&self) -> usize {
        0
    }
}

/// The notifications the slot sends itself, and whether it has the keys for browsers and phones.
fn own_notifier(config: &super::config::Config) -> Result<(Rc<dyn Notify>, bool, bool), String> {
    let push = &config.push;
    let vapid = load_vapid_keys(&push.vapid_private_key_file, &push.vapid_app_key_file)?;
    if vapid.is_none() {
        warn("push", "no VAPID private key: push notifications off", &[("file", push.vapid_private_key_file.as_str().into())]);
    }
    let sa = load_service_account(&push.fcm_credentials)?;
    let fcm = sa.is_some();
    let notifier = Notifier::new(NotifierOptions {
        store_file: config.db_path.clone(),
        devices: Box::new(AppDb::new(config.app_db.clone(), config.slot)),
        vapid: vapid.clone(),
        subject: push.vapid_subject.clone(),
        ntfy: push.ntfy.clone(),
        fcm: sa.map(FcmSender::new),
        answerable: config.native_calls,
    });
    Ok((Rc::new(notifier), vapid.is_some(), fcm))
}

pub async fn start_slot(slot: i64, env: Env, abort: Abort, parent: Option<ToParent>) -> Result<(), String> {
    let config = load(&env).map_err(|e| format!("configuration: {e}"))?;
    let store = Store::open(&config.db_path).map_err(|e| e.to_string())?;
    let (notifier, vapid, fcm) = match parent.filter(|_| config.relay) {
        Some(send) => (Rc::new(ParentNotify { slot, send }) as Rc<dyn Notify>, false, false),
        None => own_notifier(&config)?,
    };
    // each slot its own connections, as each account had in a process of its own
    let http = super::http::slot_http();
    let token = Rc::new(Token::new(config.light_token_file.clone(), config.shared_broker.clone(), http.clone()));
    let app = Rc::new(AppDb::new(config.app_db.clone(), config.slot));
    let pages = app.clone();
    let held = app.clone();
    let status = StatusCollector::new(Box::new(move || pages.status_pages()), config.status_db.clone(), config.slot, 3 * config.light_poll);
    info(
        "light",
        "start",
        &[
            ("slot", config.slot.into()),
            ("poll", config.light_poll.into()),
            ("push", vapid.into()),
            ("fcm", fcm.into()),
            ("signIn", token.stored().is_some().into()),
        ],
    );
    let light = Light::new(Parts {
        config,
        store,
        notifier,
        token,
        http,
        calls_wanted: Box::new(move || app.calls_on()),
        status: Some(status),
        spawn: fork_worker(),
    });
    registered_run(slot, light, held, abort.clone(), |l| run_light(l, abort)).await;
    Ok(())
}

/// The run of a slot: registered before its loop, so that its sign-in and capture are pinned first, and revoked, its own
/// registration only, when the loop returns.
pub async fn registered_run<F: std::future::Future>(slot: i64, light: Rc<Light>, held: Rc<AppDb>, abort: Abort, run: impl FnOnce(Rc<Light>) -> F) -> F::Output {
    hold::register_slot(slot, Rc::downgrade(&light), held, abort.clone());
    let out = run(light).await;
    hold::revoke_run(slot, &abort);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_relay_hands_its_notifications_to_its_parent() {
        let sent: Rc<RefCell<Vec<Value>>> = Rc::default();
        let s = sent.clone();
        let n = ParentNotify { slot: 1, send: Rc::new(move |m| s.borrow_mut().push(m)) };
        crate::agent::testing::run(async {
            n.message("Anna Rossi", "ciao", "Anna Rossi").await;
            n.alert("Teams signed out", "Sign in again").await;
            n.notice("Missed call", "Teams call").await;
            n.missed_call("Anna Rossi", "3:54 PM").await;
        });
        let push = |p: Value| json!({ "slot": 1, "event": "push", "push": p });
        assert_eq!(
            *sent.borrow(),
            [
                push(json!({ "op": "message", "title": "Anna Rossi", "body": "ciao", "chat": "Anna Rossi" })),
                push(json!({ "op": "alert", "title": "Teams signed out", "body": "Sign in again", "urgency": "high" })),
                push(json!({ "op": "notice", "title": "Missed call", "body": "Teams call", "urgency": "high" })),
                push(json!({ "op": "missedCall", "caller": "Anna Rossi", "time": "3:54 PM" })),
            ]
        );
    }
}
