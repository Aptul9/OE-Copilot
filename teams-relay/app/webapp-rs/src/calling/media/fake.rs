//! A scripted media backend for the tests: it answers from a `Script` and logs the name of each call made on it.

use super::{LinkState, NextAnswer, Reanswer};
use crate::calling::sdp::Hold;
use crate::calling::{Fail, R};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// What the next `reoffer` call does: answers, or never returns.
pub enum Queued {
    Answer(Result<Reanswer, String>),
    Never,
}

/// The next peer the scripted backend holds: whether one is pending, the state it reports and its age.
pub struct Pending {
    pub exists: bool,
    pub link: LinkState,
    pub age: Duration,
}

/// What the scripted backend answers, and the log of what was called on it (shared by every clone).
#[derive(Clone)]
pub struct Script {
    pub offer: String,
    pub accept_answer: String,
    pub state: Arc<Mutex<LinkState>>,
    pub renegotiation: bool,
    pub log: Arc<Mutex<Vec<String>>>,
    pub reoffers: Arc<Mutex<VecDeque<Queued>>>,
    pub next_peers: Arc<Mutex<VecDeque<Result<NextAnswer, String>>>>,
    pub next: Arc<Mutex<Pending>>,
    pub gate: Option<watch::Receiver<bool>>,
}

/// Opens the calls a gated script holds back.
pub struct Gate(watch::Sender<bool>);

impl Gate {
    pub fn open(&self) {
        self.0.send_replace(true);
    }
}

impl Default for Script {
    fn default() -> Script {
        Script::new()
    }
}

impl Script {
    pub fn new() -> Script {
        Script {
            offer: "OFFER".into(),
            accept_answer: "ANSWER".into(),
            state: Arc::new(Mutex::new(LinkState::Connected)),
            renegotiation: true,
            log: Arc::default(),
            reoffers: Arc::default(),
            next_peers: Arc::default(),
            next: Arc::new(Mutex::new(Pending { exists: false, link: LinkState::Connected, age: Duration::ZERO })),
            gate: None,
        }
    }

    /// The names of the calls made so far, in order.
    pub fn calls(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn count(&self, name: &str) -> usize {
        self.calls().iter().filter(|c| *c == name).count()
    }

    /// Queues the answer of the next `reoffer` or `reoffer_next` call: a refusal is the label of its error.
    pub fn reoffer(self, answer: Result<Reanswer, String>) -> Script {
        self.reoffers.lock().unwrap_or_else(|e| e.into_inner()).push_back(Queued::Answer(answer));
        self
    }

    /// Queues a `reoffer` call that never returns.
    pub fn reoffer_never(self) -> Script {
        self.reoffers.lock().unwrap_or_else(|e| e.into_inner()).push_back(Queued::Never);
        self
    }

    /// Queues the answer of the next `next_peer` call: a refusal is the label of its error.
    pub fn next_peer(self, answer: Result<NextAnswer, String>) -> Script {
        self.next_peers.lock().unwrap_or_else(|e| e.into_inner()).push_back(answer);
        self
    }

    /// The state the next peer reports while it is pending.
    pub fn next_state(self, state: LinkState) -> Script {
        self.next.lock().unwrap_or_else(|e| e.into_inner()).link = state;
        self
    }

    /// The state the peer reports (shared by every clone).
    pub fn set_state(&self, state: LinkState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }

    /// The state the next peer reports while it is pending, set while the call runs (shared by every clone).
    pub fn set_next_link(&self, link: LinkState) {
        self.next.lock().unwrap_or_else(|e| e.into_inner()).link = link;
    }

    /// The age the next peer reports while it is pending (shared by every clone).
    pub fn set_next_age(&self, age: Duration) {
        self.next.lock().unwrap_or_else(|e| e.into_inner()).age = age;
    }

    /// Makes every `reoffer` and `reoffer_next` call wait until the gate is opened.
    pub fn gated(self) -> (Script, Gate) {
        let (tx, rx) = watch::channel(false);
        (Script { gate: Some(rx), ..self }, Gate(tx))
    }
}

pub struct Media {
    script: Script,
    closed: AtomicBool,
}

impl Media {
    pub fn new(script: Script) -> Media {
        Media { script, closed: AtomicBool::new(false) }
    }

    fn called(&self, name: &str) {
        self.script.log.lock().unwrap_or_else(|e| e.into_inner()).push(name.into());
    }

    pub fn state(&self) -> LinkState {
        *self.script.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn supports_renegotiation(&self) -> bool {
        self.script.renegotiation
    }

    pub fn selected_pair(&self) -> Option<String> {
        None
    }

    pub fn sending(&self) -> Option<String> {
        None
    }

    pub fn offer(&self) -> R<String> {
        self.called("offer");
        Ok(self.script.offer.clone())
    }

    pub fn answer(&self) -> R<()> {
        self.called("answer");
        Ok(())
    }

    pub fn accept_offer(&self) -> R<String> {
        self.called("accept_offer");
        Ok(self.script.accept_answer.clone())
    }

    /// The next queued answer once the gate is open; an empty queue answers an active call that may send.
    pub async fn reoffer(&self) -> R<Reanswer> {
        self.called("reoffer");
        self.open()?;
        self.queued_answer().await
    }

    /// The same queue and gate as `reoffer`, logged under its own name.
    pub async fn reoffer_next(&self) -> R<Reanswer> {
        self.called("reoffer_next");
        self.open()?;
        if !self.script.next.lock().unwrap_or_else(|e| e.into_inner()).exists {
            return Err(Fail::Other("no next peer".into()));
        }
        self.queued_answer().await
    }

    /// What the native backend refuses once the call is closed.
    fn open(&self) -> R<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Fail::Other("closed".into()));
        }
        Ok(())
    }

    async fn queued_answer(&self) -> R<Reanswer> {
        if let Some(gate) = &self.script.gate {
            let _ = gate.clone().wait_for(|open| *open).await;
        }
        let next = self.script.reoffers.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match next {
            Some(Queued::Never) => std::future::pending().await,
            Some(Queued::Answer(answer)) => answer.map_err(Fail::Other),
            None => Ok(Reanswer { ngc: "REANSWER".into(), hold: Hold::Active, sending: true }),
        }
    }

    /// The next queued answer for a new peer, not held back by the gate; an empty queue is an error.
    pub async fn next_peer(&self) -> R<NextAnswer> {
        self.called("next_peer");
        self.open()?;
        if self.script.next.lock().unwrap_or_else(|e| e.into_inner()).exists {
            return Err(Fail::Other("next peer pending".into()));
        }
        let queued = self.script.next_peers.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match queued {
            Some(Ok(answer)) => {
                self.script.next.lock().unwrap_or_else(|e| e.into_inner()).exists = true;
                Ok(answer)
            }
            Some(Err(label)) => Err(Fail::Other(label)),
            None => Err(Fail::Other("no next peer scripted".into())),
        }
    }

    pub fn next_state(&self) -> Option<LinkState> {
        let next = self.script.next.lock().unwrap_or_else(|e| e.into_inner());
        next.exists.then_some(next.link)
    }

    pub fn next_age(&self) -> Option<Duration> {
        let next = self.script.next.lock().unwrap_or_else(|e| e.into_inner());
        next.exists.then_some(next.age)
    }

    /// The pending peer becomes the peer, and the state is the one it reported; nothing is closed here.
    pub fn promote(&self) -> R<()> {
        self.called("promote");
        let mut next = self.script.next.lock().unwrap_or_else(|e| e.into_inner());
        if !next.exists {
            return Err(Fail::Other("no next peer".into()));
        }
        next.exists = false;
        *self.script.state.lock().unwrap_or_else(|e| e.into_inner()) = next.link;
        Ok(())
    }

    pub fn drop_next(&self) {
        self.called("drop_next");
        self.script.next.lock().unwrap_or_else(|e| e.into_inner()).exists = false;
    }

    pub fn start_sending(&self) {
        self.called("start_sending");
    }

    pub fn close(&self) {
        self.called("close");
        self.closed.store(true, Ordering::SeqCst);
        self.script.next.lock().unwrap_or_else(|e| e.into_inner()).exists = false;
    }
}
