//! The calling worker of one light account (mode serve of calling-live-host.mjs), on the IPC channel the light host
//! forks it with (agent/calls.rs): registered for its calls, it reports the call of the moment every 500 ms
//! ({call: {caller, since, seen, ringing, active, ended, answered, muted}}), runs the commands of the app ({id, op:
//! call | answer | hangup | mute}, answered {command: id, ok, error}), asks for a fresh Skype token ({refreshToken})
//! when a call outlives it, and recycles itself after 45 idle minutes. The audio goes to the web app's audio hub.

use super::bridge::{Hub, Stats};
use super::codec::FRAME_20;
use super::join::{self, Accept, Acquired, Drain, Ending, JoinEnv, JoinIds, JoinLimits, JoinWork, Phase, Session, Staged, Teardown};
use super::media::{Backend, Counters, IceServer, LinkState, Media, Reanswer, relay_servers};
use super::meeting::{End, acceptance_keepalive, end_info, is_lobby_acceptance, is_meeting_thread};
use super::renegotiation::{Action, Negotiator, Verdict};
use super::report::Report;
use super::sdp::{self, Hold};
use super::signaling::{
    Account, Attached, CallLinks, Conversation, EarlyAnswers, Endpoint, Event, Failure, Incoming, Leave, REGISTER_RETRY, Relay, Scope, attach, callback_kind, callback_tag,
    event_of, link_ok, relay, uuid,
};
use super::trouter::{Link, Request};
use super::{Fail, R};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// Idle this long, the worker exits and the light host starts a fresh one (a fresh token, a fresh registration)
const RECYCLE: Duration = Duration::from_secs(45 * 60);
/// A push of a call already rung for is ignored this long after the first one
const PUSH_DEDUPE: Duration = Duration::from_secs(120);
/// How long the light host is given to answer a request for a fresh token
const REFRESH_WAIT: Duration = Duration::from_secs(20);
/// Between two keepalives of a call: the service drops one after 2700 s without
const KEEP_ALIVE: Duration = Duration::from_secs(35 * 60);
/// A call that rings this long without an answer is left to the other devices of the account
const RING_FOR: Duration = Duration::from_secs(60);
/// Steps of one noisy kind (stale callbacks, roster updates, ignored re-offers) that a meeting call writes; the others are
/// counted, and the report ends with the count of what was not written.
const NOISY_STEPS: u32 = 20;

fn other(e: impl std::fmt::Display) -> Fail {
    Fail::Other(e.to_string())
}

/// A message to the light host (process.send of the Node worker).
type Out = crate::agent::ipc::Sender;

/// What a call is now, by the numbers of the Teams stack the app knows: 1 ringing, 2 connecting, 3 connected, 7 ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Ringing,
    Connecting,
    Connected,
    Ended,
}

enum Side {
    Incoming { inc: Box<Incoming>, attached: Box<Attached> },
    Outgoing { conv: Conversation },
}

/// Work the loop does not wait for: aborted when its owner drops it, so it ends when it is replaced, when its call ends
/// and when the worker stops.
struct Task(tokio::task::JoinHandle<()>);

impl Task {
    fn spawn(work: impl Future<Output = ()> + Send + 'static) -> Task {
        Task(tokio::spawn(work))
    }

    fn running(&self) -> bool {
        !self.0.is_finished()
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long a negotiation of the far end and a next peer are given.
pub struct Limits {
    /// the media work and the post of one answer, each
    pub negotiation: Duration,
    /// a next peer that is not ready to take over is dropped when it has waited this long for its completion
    pub next_peer: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { negotiation: Duration::from_secs(10), next_peer: Duration::from_secs(40) }
    }
}

/// Whether the answer of an offer in flight goes to its post or the offer is cancelled. It is decided once, by whichever of
/// the task (`hand`) and the loop (`cancel`) asks first, and each asks while holding the lock of the negotiator, so that
/// `sent` and `dropped` follow the decision in that order.
#[derive(Default)]
struct Handoff(AtomicU8);

impl Handoff {
    const OPEN: u8 = 0;
    const HANDED: u8 = 1;
    const CANCELLED: u8 = 2;

    /// The task hands its answer to the post; false when the offer was cancelled first.
    fn hand(&self) -> bool {
        self.0.compare_exchange(Self::OPEN, Self::HANDED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// The loop cancels the offer; false when its answer was handed to the post first.
    fn cancel(&self) -> bool {
        self.0.compare_exchange(Self::OPEN, Self::CANCELLED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }
}

/// An offer whose answer was handed to its post when the next peer reached its limit: its task runs on, and a failure of the
/// post is refused on this link.
struct Kept {
    id: u64,
    rejection: String,
}

/// What the cancel of the negotiation in flight leaves to its caller: the link to refuse the offer on when the cancel won, and
/// the callbacks that were held meanwhile, in their order.
struct Cancelled {
    rejection: Option<String>,
    held: Vec<Event>,
}

/// What a negotiation task of a call came to, handed to the loop with the `since` of its call.
enum Outcome {
    Answered { id: u64, ack_tag: Option<String>, step: String },
    Failed { id: u64, reason: String },
}

/// Which peer an offer of the far end is answered on.
#[derive(Clone, Copy, PartialEq)]
enum Route {
    /// the peer that carries the call
    Same,
    /// the next peer, while it holds an answer
    Next,
    /// a new peer: the pending attempt
    New,
}

/// The answer to an offer that is on its way: what its outcome is checked against, where a refusal goes, and the callbacks
/// of the far end that came meanwhile, kept in order for after the outcome.
struct Awaiting {
    id: u64,
    tag: String,
    route: Route,
    rejection: String,
    /// from the hand-off of the answer to its post on, the answer stands and is not rejected
    handoff: Arc<Handoff>,
    held: Vec<Event>,
}

/// What a call borrows of its worker to negotiate.
struct Negotiating<'a> {
    e: &'a Arc<Endpoint>,
    limits: &'a Limits,
    done: &'a mpsc::UnboundedSender<(i64, Outcome)>,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the offer has a video line that is not declined.
fn has_live_video(offer: &str) -> bool {
    offer.lines().any(|l| l.starts_with("m=video ") && !l.starts_with("m=video 0 "))
}

/// What the answer to a re-offer changed, as the report names it; empty when nothing worth a step.
fn step_of(offer: &str, answer: &Reanswer, was_sending: bool) -> &'static str {
    if answer.hold == Hold::Remote {
        "hold"
    } else if !answer.sending && was_sending {
        "receive-only"
    } else if answer.sending && !was_sending {
        "resume"
    } else if has_live_video(offer) && sdp::declines_every_other_line(offer, &answer.ngc) {
        "video-declined"
    } else {
        ""
    }
}

/// Whether the call sends after the answer that `step_of` named `step`.
fn sending_after(step: &str, was_sending: bool) -> bool {
    match step {
        "hold" | "receive-only" => false,
        "resume" => true,
        _ => was_sending,
    }
}

/// One answer to an offer of the far end, made in a task of the call: the media work, then the post, each within `limit`.
struct Job {
    id: u64,
    route: Route,
    offer: String,
    was_sending: bool,
    e: Arc<Endpoint>,
    conv: Conversation,
    media: Arc<Media>,
    negotiator: Arc<Mutex<Negotiator>>,
    ice: Vec<IceServer>,
    leg: String,
    answer_link: String,
    ack_link: String,
    ack_tag: String,
    handoff: Arc<Handoff>,
    limit: Duration,
}

impl Job {
    /// The dialect answer and the step it is reported as.
    async fn made(&self) -> R<(String, &'static str)> {
        match self.route {
            Route::New => Ok((self.media.next_peer(self.ice.clone(), &self.offer).await?.ngc, "escalation")),
            Route::Same | Route::Next => {
                let a = if self.route == Route::Next { self.media.reoffer_next(&self.offer).await? } else { self.media.reoffer(&self.offer).await? };
                let step = step_of(&self.offer, &a, self.was_sending);
                Ok((a.ngc, step))
            }
        }
    }

    async fn run(self) -> Outcome {
        let id = self.id;
        let failed = |reason: &str| Outcome::Failed { id, reason: reason.into() };
        if !link_ok(&self.answer_link) {
            return failed("no mediaAnswer link");
        }
        let (ngc, step) = match tokio::time::timeout(self.limit, self.made()).await {
            Ok(Ok(made)) => made,
            Ok(Err(err)) => {
                eprintln!("calling: renegotiation answer: {}", safe(&err));
                return failed("error");
            }
            Err(_) => return failed("timeout"),
        };
        {
            let mut negotiator = locked(&self.negotiator);
            if !self.handoff.hand() {
                return failed("cancelled");
            }
            negotiator.sent(id);
        }
        let posted = tokio::time::timeout(self.limit, self.conv.answer_renegotiation(&self.e, &self.answer_link, &ngc, &self.leg, &self.ack_link)).await;
        match posted {
            Ok(Ok(status)) if (200..300).contains(&status) => Outcome::Answered { id, ack_tag: Some(self.ack_tag), step: step.into() },
            Ok(Ok(status)) => failed(&format!("post {status}")),
            Ok(Err(err)) => {
                eprintln!("calling: renegotiation answer post: {}", safe(&err));
                failed("post failed")
            }
            Err(_) => failed("post timeout"),
        }
    }
}

/// What an outgoing call is made of before it is a `Call`.
struct Dialed {
    media: Arc<Media>,
    ice: Vec<IceServer>,
    hub: Option<Arc<Hub>>,
    conv: Conversation,
    links: CallLinks,
}

/// A relay fetched while a call rings is served to its answer this long, counted from the fetch
pub const RELAY_FRESH: Duration = Duration::from_secs(120);

/// The relay of `cached` while it is younger than `RELAY_FRESH` at `now`.
fn fresh_relay(cached: &Option<(Relay, Instant)>, now: Instant) -> Option<Relay> {
    let (relay, at) = cached.as_ref()?;
    (now.saturating_duration_since(*at) < RELAY_FRESH).then(|| relay.clone())
}

/// Where the relay of a media session came from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RelaySource {
    Cached,
    Fetched,
}

impl RelaySource {
    fn name(self) -> &'static str {
        match self {
            RelaySource::Cached => "cached",
            RelaySource::Fetched => "fetched",
        }
    }
}

/// The cached relay when there is one, else the one `fetch` finds; `fetch` is not polled when the cache serves.
async fn relay_or(cached: Option<Relay>, fetch: impl Future<Output = R<Relay>>) -> R<(Relay, RelaySource)> {
    match cached {
        Some(r) => Ok((r, RelaySource::Cached)),
        None => Ok((fetch.await?, RelaySource::Fetched)),
    }
}

/// The relay of one incoming call, fetched while it rings. The result lands in a slot of this call alone and the fetch
/// ends with the call (`Task`), so no other ring or an earlier fetch can reach it.
struct Prefetch {
    slot: Arc<Mutex<Option<(Relay, Instant)>>>,
    _task: Task,
}

impl Prefetch {
    fn start(fetch: impl Future<Output = R<Relay>> + Send + 'static) -> Prefetch {
        let slot = Arc::new(Mutex::new(None));
        let kept = slot.clone();
        let task = Task::spawn(async move {
            match fetch.await {
                Ok(relay) => {
                    if let Ok(mut s) = kept.lock() {
                        *s = Some((relay, Instant::now()));
                    }
                }
                Err(_) => eprintln!("calling: relay prefetch failed"),
            }
        });
        Prefetch { slot, _task: task }
    }

    /// The relay once the fetch has completed, while it is fresh at `now`.
    fn fresh(&self, now: Instant) -> Option<Relay> {
        let kept = self.slot.lock().ok()?;
        fresh_relay(&kept, now)
    }
}

/// What a task of a meeting call hands back to the loop.
enum Done {
    /// the answer of the far end was applied to the media, or not
    Answer(bool),
    /// a server mute post: the value posted and whether the service took it
    Mute { value: bool, ok: bool },
}

/// What a call to a meeting has besides an ordinary one: the phases of its join, what its task has made, the task and the
/// end of it, the flag that cancels it and the scope its links are minted in, the keepalive clock on the worker clock, and
/// the tasks of the call that apply the answer and post the mute.
struct Meeting {
    session: Session,
    staged: Arc<Staged>,
    /// owned by the call and so by the teardown record; never dropped while the task owes a leave
    _task: Task,
    /// ends when the task has returned; the teardown takes it
    finished: Option<oneshot::Receiver<()>>,
    cancel: watch::Sender<bool>,
    scope: Scope,
    env: Arc<dyn JoinEnv>,
    /// when the last keepalive was sent or the links were rebuilt, on the worker clock
    kept_at: Instant,
    /// the join answered
    joined: bool,
    admitted: bool,
    /// the end came from the service
    remote_end: bool,
    stale: u32,
    /// ends and rosters that came on the links of the resolver of a meeting code
    resolver_n: u32,
    /// the join answer reached the staging area after the call ended, and was closed unused
    stale_join: bool,
    roster_n: u32,
    reneg_n: u32,
    results: Arc<Mutex<Vec<Done>>>,
    applying: Option<Task>,
    _muting: Option<Task>,
    /// a server mute that waits for the join answer
    deferred: Option<bool>,
    /// the latest offer of the far end that came before the first answer was applied
    held_offer: Option<Offer>,
}

/// An offer of the far end: its SDP, whether it is a new offer, whether it escalates the call, its reply links.
type Offer = (String, bool, bool, BTreeMap<String, String>);

impl Meeting {
    /// The state the call should take: `Connecting` until the phase is `in` and the first usable answer is applied, `Ended`
    /// when the session has ended.
    fn sync_state(&self) -> State {
        match self.session.phase() {
            Phase::Ended => State::Ended,
            Phase::In if self.session.applied() => State::Connected,
            _ => State::Connecting,
        }
    }
}

struct Call {
    caller: String,
    since: i64,
    state: State,
    answered: bool,
    muted: bool,
    side: Side,
    /// the answers of the called person's devices while it rings
    early: EarlyAnswers,
    links: CallLinks,
    media: Option<Arc<Media>>,
    hub: Option<Arc<Hub>>,
    call_leg: Option<String>,
    started: Instant,
    kept: Instant,
    /// the keepalive on its way, replaced by the next one
    keepalive: Option<Task>,
    /// what the keepalives came to, handed over by their tasks and moved into the report by the loop
    outcomes: Arc<Mutex<Vec<String>>>,
    /// the relay of an incoming call, fetched while it rings
    prefetch: Option<Prefetch>,
    report: Report,
    /// why the call ended, as the report says it
    ended: Option<String>,
    /// the Trouter socket the links of the call are on
    surl: String,
    /// shared with the negotiation task, which tells it when an answer is about to be posted
    negotiator: Arc<Mutex<Negotiator>>,
    /// the answer to an offer of the far end on its way, one at a time
    negotiation: Option<Task>,
    awaiting: Option<Awaiting>,
    /// the posts the loop does not wait for, ended with the call: the refusals of offers, and the answer that was handed to its
    /// post when the next peer reached its limit
    posting: Vec<Task>,
    /// the offers kept at the limit of the next peer, until their outcome
    handed_answers: Vec<Kept>,
    /// whether the call sends audio, as the last answer on its peer negotiated it; a promoted peer starts sending
    sending: bool,
    /// the relays the peer was made with, kept for the next peer of an escalation; never reported
    ice: Vec<IceServer>,
    /// the call leg of the next peer, once Teams named it
    next_leg: Option<String>,
    /// set for a call to a meeting, which follows its session
    meeting: Option<Meeting>,
}

impl Call {
    fn conversation(&self) -> &Conversation {
        match &self.side {
            Side::Incoming { attached, .. } => &attached.conversation,
            Side::Outgoing { conv } => conv,
        }
    }

    fn report(&self) -> Value {
        let mut report = json!({ "call": {
            "caller": self.caller,
            "since": self.since,
            "seen": crate::agent::now_ms(),
            "ringing": self.state == State::Ringing,
            "active": matches!(self.state, State::Connecting | State::Connected),
            "ended": self.state == State::Ended,
            "answered": self.answered,
            "muted": self.muted,
        }});
        if let Some(meeting) = &self.meeting {
            report["call"]["meeting"] = meeting.session.view();
        }
        report
    }

    /// A meeting call follows its session: the state it should take, `answered` once the client was in the meeting, the wanted
    /// mute, the mute of the media (`effective_muted`), and the end of the session through `Call::end`, once.
    fn sync_meeting(&mut self) {
        self.note_admitted();
        let Some(meeting) = &self.meeting else { return };
        let (end, next, answered) = (meeting.session.end(), meeting.sync_state(), meeting.session.answered());
        let (wanted, effective) = (meeting.session.wanted_muted(), meeting.session.effective_muted());
        self.answered = answered;
        self.muted = wanted;
        if let Some(media) = &self.media {
            media.muted.store(effective, Ordering::SeqCst);
        }
        if self.state == State::Ended {
            return;
        }
        match end {
            Some(end) => {
                self.report.step("meeting-end", end.word());
                self.end(&format!("meeting {}", end.word()));
            }
            None => self.state = next,
        }
    }

    /// The report step `admitted`, once, when the phase reaches `in`.
    fn note_admitted(&mut self) {
        if let Some(meeting) = self.meeting.as_mut()
            && meeting.session.phase() == Phase::In
            && !meeting.admitted
        {
            meeting.admitted = true;
            self.report.step("admitted", "");
        }
    }

    /// A callback of a link that was not issued to this call, or of another kind: counted, and written as a step for the
    /// first `STALE_STEPS` of them.
    fn stale_callback(&mut self, kind: &str) {
        let Some(meeting) = self.meeting.as_mut() else { return };
        meeting.stale += 1;
        if meeting.stale <= NOISY_STEPS {
            self.report.step("stale callback", &format!("{} {kind}", meeting.stale));
        }
    }

    /// An end or a roster that came on the links of the resolver of a meeting code: it says nothing about the meeting, so it
    /// changes nothing. Counted, and written as the step `resolver end` or `resolver roster` for the first `NOISY_STEPS` of them.
    fn resolver_callback(&mut self, ev: &Event) {
        let Some(meeting) = self.meeting.as_mut() else { return };
        meeting.resolver_n += 1;
        if meeting.resolver_n <= NOISY_STEPS {
            self.report.step(if matches!(ev, Event::Ended(_)) { "resolver end" } else { "resolver roster" }, &meeting.resolver_n.to_string());
        }
    }

    /// An acceptance of the far end: its answer (its own or an early one) goes to the session, which keeps the first usable
    /// one; a later one and one with no usable answer are steps and change nothing.
    fn on_acceptance(&mut self, body: &Value, endpoint: &str, answer: &str, now: Instant) {
        let answer = self.early.of_acceptance(endpoint, answer);
        let Some(meeting) = self.meeting.as_mut() else { return };
        let lobby = is_lobby_acceptance(body);
        match meeting.session.accepted(lobby, &answer, acceptance_keepalive(body), now) {
            Accept::Apply => {
                self.report.step("acceptance", if lobby { "lobby" } else { "meeting" });
                self.call_leg = body["callAcceptance"]["links"]["callLeg"].as_str().map(String::from);
            }
            Accept::Ignore if meeting.session.phase() == Phase::Ended => {}
            Accept::Ignore if answer.is_empty() => self.report.step("acceptance ignored", "no usable answer"),
            Accept::Ignore => self.report.step("acceptance ignored", "repeat"),
        }
    }

    /// A roster update of the conversation: applied to the session, with the steps `admitted` and `roster`.
    fn on_roster(&mut self, body: &Value, now: Instant) {
        let Some(meeting) = self.meeting.as_mut() else { return };
        let update = meeting.session.roster_update(body, now);
        let view = meeting.session.view();
        if update.changed {
            meeting.roster_n += 1;
        }
        let written = update.changed && meeting.roster_n <= NOISY_STEPS;
        self.note_admitted();
        if written {
            self.report.step("roster", &format!("{} in, {} waiting", view["count"], view["waiting"]));
        }
    }

    /// Whether an offer of the far end can be answered: the call is connected or, in a meeting, its first answer is applied.
    /// Teams admits a client from the lobby with such an offer, and the roster says so only once it is answered.
    fn takes_offers(&self) -> bool {
        self.state == State::Connected || self.meeting.as_ref().is_some_and(|m| m.session.phase() != Phase::Ended && m.session.applied())
    }

    /// Keeps an offer that arrived before the first answer was applied, the latest one, with a step for the first
    /// `NOISY_STEPS` of them.
    fn hold_offer(&mut self, offer: Offer) {
        let Some(meeting) = self.meeting.as_mut() else { return };
        meeting.held_offer = Some(offer);
        meeting.reneg_n += 1;
        if meeting.reneg_n <= NOISY_STEPS {
            self.report.step("renegotiation", "held: not connected");
        }
    }

    /// The offer that was kept, once it can be answered.
    fn answer_held_offer(&mut self, ctx: Negotiating<'_>) {
        if !self.takes_offers() {
            return;
        }
        if let Some((sdp, new_offer, escalation, links)) = self.meeting.as_mut().and_then(|m| m.held_offer.take()) {
            self.on_offer(ctx, sdp, new_offer, escalation, links);
        }
    }

    /// An `end` or a `conversationEnd` of the service: the code and sub code it carries, or none, classified by the phase.
    fn on_remote_end(&mut self, body: &Value) {
        let (code, sub_code) = end_info(body);
        let Some(meeting) = self.meeting.as_mut() else { return };
        if meeting.session.remote_end(code, sub_code).is_some() {
            meeting.remote_end = true;
        }
    }

    /// What the tasks of a meeting call handed back and what the session now asks of the call: the answer to apply, the
    /// server mute to post. Runs after every event of the call and every look of the loop; the state follows.
    fn follow(&mut self, e: &Arc<Endpoint>, limits: &JoinLimits, now: Instant) {
        let Some(meeting) = self.meeting.as_mut() else { return };
        let done = std::mem::take(&mut *locked(&meeting.results));
        let mut delay = Duration::ZERO;
        for d in done {
            match d {
                Done::Answer(true) => {
                    meeting.applying = None;
                    meeting.session.answer_applied();
                }
                Done::Answer(false) => {
                    eprintln!("calling: the answer of the meeting was not applied");
                    meeting.session.fail(End::Media);
                }
                Done::Mute { value, ok } => {
                    let current = meeting.session.wanted_muted() == value;
                    let retry = meeting.session.server_mute_posted(value, ok, now);
                    if !ok && !value && current && retry.after.is_none() {
                        self.report.step("unmute refused", "");
                    }
                    if let Some(after) = retry.after {
                        delay = after;
                    }
                }
            }
        }
        let post = if meeting.joined && meeting.session.phase() != Phase::Ended {
            meeting.deferred.take().or_else(|| meeting.session.take_server_mute())
        } else {
            None
        };
        if meeting.applying.is_none()
            && let Some(media) = self.media.clone()
            && let Some(ngc) = meeting.session.take_answer(true)
        {
            let (env, results, limit) = (meeting.env.clone(), meeting.results.clone(), limits.post);
            meeting.applying = Some(Task::spawn(async move {
                let ok = matches!(tokio::time::timeout(limit, env.apply_answer(media, ngc)).await, Ok(Ok(())));
                locked(&results).push(Done::Answer(ok));
            }));
        }
        if let Some(value) = post {
            self.post_mute(e, limits.post, value, delay);
        }
        self.sync_meeting();
    }

    /// Posts the server mute from a task of the call, after `delay`, within `limit`; the result comes back through `Done`.
    fn post_mute(&mut self, e: &Arc<Endpoint>, limit: Duration, value: bool, delay: Duration) {
        let (Some(meeting), Side::Outgoing { conv }) = (self.meeting.as_mut(), &self.side) else { return };
        let (e, conv, results) = (e.clone(), conv.clone(), meeting.results.clone());
        meeting._muting = Some(Task::spawn(async move {
            tokio::time::sleep(delay).await;
            let ok = matches!(tokio::time::timeout(limit, conv.set_muted(&e, value)).await, Ok(Ok(())));
            locked(&results).push(Done::Mute { value, ok });
        }));
    }

    /// The call on the links of a new Trouter socket; its state, media and timers stay, the keepalive clock restarts.
    fn relink(&mut self, links: CallLinks) {
        self.links = links;
        self.kept = Instant::now();
    }

    /// The keepalives of the call, sent from a task of their own; one still on its way is replaced. The task logs what the
    /// call leg and the conversation each came to, a status or `absent` or `transport`, and leaves it for `collect`.
    fn keep_alive(&mut self, e: &Arc<Endpoint>, why: &'static str) {
        let (e, conversation, leg, links) = (e.clone(), self.conversation().clone(), self.call_leg.clone(), self.links.clone());
        let outcomes = self.outcomes.clone();
        self.keepalive = Some(Task::spawn(async move {
            let kept = conversation.keep_alive(&e, leg.as_deref(), &links).await;
            let detail = format!("leg {}, conversation {}", kept.leg, kept.conversation);
            eprintln!("calling: keepalive ({why}): {detail}");
            if let Ok(mut o) = outcomes.lock() {
                o.push(detail);
            }
        }));
        self.kept = Instant::now();
        self.report.step("keepalive", why);
    }

    /// The outcomes of the keepalives that have completed, into the report.
    fn collect(&mut self) {
        let done = self.outcomes.lock().map(|mut o| std::mem::take(&mut *o)).unwrap_or_default();
        for detail in done {
            self.report.step("keepalive-result", &detail);
        }
    }

    /// The call ends for `reason`; the first reason stays, whatever ends it after.
    fn end(&mut self, reason: &str) {
        if self.state == State::Ended {
            return;
        }
        self.state = State::Ended;
        self.ended = Some(reason.to_string());
        match &self.meeting {
            // the cancel flag goes up with the end; the `end` step follows the step `left`, written by the teardown
            Some(meeting) => {
                let _ = meeting.cancel.send(true);
            }
            None => self.report.step("end", reason),
        }
        self.cancel_negotiation();
        self.posting.clear();
        self.handed_answers.clear();
    }

    /// The media leg every answer of the call carries: the one of its acceptance or of its invitation.
    fn media_leg(&self) -> String {
        match &self.side {
            Side::Incoming { inc, attached } => attached.media_for(inc).map(|(_, leg)| leg).unwrap_or_default(),
            Side::Outgoing { conv } => conv.media_leg.clone(),
        }
    }

    /// The media of the call when its backend takes a renegotiation.
    fn renegotiating_media(&self) -> Option<Arc<Media>> {
        self.media.clone().filter(|m| m.supports_renegotiation())
    }

    /// Voids the negotiation state, so that an outcome which still comes is stale, and cancels the answer on its way unless
    /// the task handed it to its post first: that task runs on, with the posts of `posting`, and its answer stands, with a
    /// failure of its post refused (`Kept`). The decision and `dropped` happen under the lock of the negotiator, after the
    /// `sent` of a hand-off that won. The link of the offer comes back when the cancel won, for its refusal.
    fn cancel_negotiation(&mut self) -> Cancelled {
        let awaiting = self.awaiting.take();
        let won = {
            let mut negotiator = locked(&self.negotiator);
            let won = awaiting.as_ref().is_none_or(|a| a.handoff.cancel());
            negotiator.dropped();
            won
        };
        match self.negotiation.take() {
            Some(task) if !won => {
                self.posting.retain(Task::running);
                self.posting.push(task);
            }
            _ => {}
        }
        let Some(a) = awaiting else { return Cancelled { rejection: None, held: vec![] } };
        if won {
            return Cancelled { rejection: Some(a.rejection), held: a.held };
        }
        self.handed_answers.push(Kept { id: a.id, rejection: a.rejection });
        Cancelled { rejection: None, held: a.held }
    }

    /// An offer of the far end: answered in a task of the call, or refused as glare while another is in flight. A backend
    /// that takes no renegotiation leaves it unanswered, as before.
    fn on_offer(&mut self, ctx: Negotiating<'_>, offer: String, new_offer: bool, escalation: bool, links: BTreeMap<String, String>) {
        let Some(media) = self.renegotiating_media() else { return };
        if !self.takes_offers() {
            return;
        }
        let ack_link = match &self.meeting {
            Some(meeting) => ctx.e.link_in(meeting.scope, "call/mediaAcknowledgement"),
            None => ctx.e.link("call/mediaAcknowledgement"),
        };
        let ack_tag = callback_tag(&ack_link).unwrap_or_default();
        let link = |kind: &str| links.get(kind).cloned().unwrap_or_default();
        let action = locked(&self.negotiator).on_offer(new_offer, escalation, &ack_tag);
        let (id, route) = match action {
            Action::RejectGlare => {
                self.report.step("renegotiation", "rejected: glare");
                self.reject(&ctx, link("rejection"), Failure::Glare);
                return;
            }
            Action::AnswerSame { id, on_next } => (id, if on_next { Route::Next } else { Route::Same }),
            Action::AnswerNew { id } => (id, Route::New),
        };
        let handoff = Arc::<Handoff>::default();
        let job = Job {
            id,
            route,
            offer,
            was_sending: self.sending,
            e: ctx.e.clone(),
            conv: self.conversation().clone(),
            media,
            negotiator: self.negotiator.clone(),
            ice: if route == Route::New { self.ice.clone() } else { Vec::new() },
            leg: self.media_leg(),
            answer_link: link("mediaAnswer"),
            ack_link,
            ack_tag: ack_tag.clone(),
            handoff: handoff.clone(),
            limit: ctx.limits.negotiation,
        };
        if route == Route::New {
            self.next_leg = links.get("callLeg").cloned();
        }
        self.awaiting = Some(Awaiting { id, tag: ack_tag, route, rejection: link("rejection"), handoff, held: vec![] });
        let (since, done) = (self.since, ctx.done.clone());
        self.negotiation = Some(Task::spawn(async move {
            let _ = done.send((since, job.run().await));
        }));
    }

    /// Refuses an offer of the far end on its `rejection` link, from a task of the call within `limits.negotiation`: the loop
    /// does not wait for it. A failure of the post is logged and nothing else.
    fn reject(&mut self, ctx: &Negotiating<'_>, link: String, failure: Failure) {
        self.posting.retain(Task::running);
        let (e, conversation, limit) = (ctx.e.clone(), self.conversation().clone(), ctx.limits.negotiation);
        self.posting.push(Task::spawn(async move {
            match tokio::time::timeout(limit, conversation.reject_renegotiation(&e, &link, failure)).await {
                Ok(Ok(status)) if (200..300).contains(&status) => {}
                Ok(Ok(status)) => eprintln!("calling: renegotiation rejection {status}"),
                Ok(Err(err)) => eprintln!("calling: renegotiation rejection: {}", safe(&err)),
                Err(_) => eprintln!("calling: renegotiation rejection timed out"),
            }
        }));
    }

    /// The outcome of the answer on its way: applied when it is the one the call awaits and the negotiator accepts it,
    /// else ignored. The callbacks that came meanwhile are applied after it, in their order.
    async fn on_outcome(&mut self, ctx: Negotiating<'_>, outcome: Outcome) {
        let (id, tag, ok) = match &outcome {
            Outcome::Answered { id, ack_tag, .. } => (*id, ack_tag.as_deref(), true),
            Outcome::Failed { id, .. } => (*id, None, false),
        };
        if let Some(at) = self.handed_answers.iter().position(|k| k.id == id) {
            let kept = self.handed_answers.remove(at);
            if let Outcome::Failed { reason, .. } = outcome {
                self.report.step("renegotiation", &format!("rejected: {reason}"));
                self.reject(&ctx, kept.rejection, Failure::AnswerError);
            }
            return;
        }
        let awaited = self.awaiting.as_ref().is_some_and(|a| a.id == id && tag.is_none_or(|t| t == a.tag));
        if !awaited {
            return;
        }
        let accepted = locked(&self.negotiator).finished(id, ok);
        if !accepted {
            return;
        }
        let Some(awaiting) = self.awaiting.take() else { return };
        self.negotiation = None;
        match outcome {
            Outcome::Answered { step, .. } => {
                if !step.is_empty() {
                    self.report.step("renegotiation", &step);
                }
                if awaiting.route == Route::Same {
                    self.sending = sending_after(&step, self.sending);
                }
            }
            Outcome::Failed { reason, .. } => {
                self.report.step("renegotiation", &format!("rejected: {reason}"));
                if let (Some(media), Route::New | Route::Next) = (&self.media, awaiting.route) {
                    locked(&self.negotiator).dropped();
                    media.drop_next().await;
                }
                self.reject(&ctx, awaiting.rejection, Failure::AnswerError);
            }
        }
        for event in awaiting.held {
            self.on_callback(event).await;
        }
    }

    /// A `mediaAcknowledgement` or a `retargetCompletion`: kept while an answer is on its way, because only an
    /// acknowledgement that follows its successful post and a completion that follows that can count.
    async fn on_callback(&mut self, event: Event) {
        let Some(media) = self.renegotiating_media() else { return };
        if let Some(awaiting) = self.awaiting.as_mut() {
            awaiting.held.push(event);
            return;
        }
        match event {
            Event::MediaAcknowledgement { tag, links } => {
                if locked(&self.negotiator).acknowledged(&tag) {
                    self.report.step("renegotiation", "acknowledged");
                    if let Some(leg) = links.get("callLeg") {
                        self.next_leg = Some(leg.clone());
                    }
                }
            }
            Event::Retarget { code } => {
                let connected = media.next_state() == Some(LinkState::Connected);
                let verdict = locked(&self.negotiator).retarget(code, connected);
                match verdict {
                    Verdict::Promote { .. } => self.promote(&media).await,
                    Verdict::Drop(reason) => {
                        media.drop_next().await;
                        self.report.step("renegotiation", &format!("rejected: {reason}"));
                    }
                    Verdict::Keep(reason) => self.report.step("renegotiation", &format!("retarget ignored: {reason}")),
                }
            }
            _ => {}
        }
    }

    /// The next peer takes over the call; when it cannot, it is dropped and the first keeps the call.
    async fn promote(&mut self, media: &Media) {
        match media.promote().await {
            Ok(()) => {
                locked(&self.negotiator).promoted();
                self.sending = true;
                if let Some(leg) = self.next_leg.take() {
                    self.call_leg = Some(leg);
                }
                self.report.step("peer-promoted", "");
            }
            Err(err) => {
                eprintln!("calling: promotion: {}", safe(&err));
                // no offer is in flight here: `tick_peers` promotes only without one and a verdict is applied only without one
                self.cancel_negotiation();
                media.drop_next().await;
                self.report.step("renegotiation", "rejected: promotion failed");
            }
        }
    }

    /// The next peer ready to take over does so, once no offer is in flight. One that is not ready and waited `limits.next_peer`
    /// is dropped, and the offer being answered on it is refused unless its answer was already handed to the post, which then
    /// runs to its end. The callbacks held meanwhile are applied after the drop, in their order.
    async fn tick_peers(&mut self, ctx: Negotiating<'_>) {
        let Some(media) = self.renegotiating_media() else { return };
        if self.awaiting.is_none() {
            let connected = media.next_state() == Some(LinkState::Connected);
            let alone = matches!(media.state(), LinkState::Failed | LinkState::Closed);
            let ready = locked(&self.negotiator).ready(connected, alone);
            if ready.is_some() {
                self.promote(&media).await;
                return;
            }
        }
        if media.next_age().is_some_and(|age| age > ctx.limits.next_peer) {
            let cancelled = self.cancel_negotiation();
            media.drop_next().await;
            self.report.step("renegotiation", "rejected: next peer timeout");
            if let Some(link) = cancelled.rejection {
                self.reject(&ctx, link, Failure::AnswerError);
            }
            for event in cancelled.held {
                self.on_callback(event).await;
            }
        }
    }

    /// Ends what the call asked of its media: the answer on its way, the next peer and the peer.
    async fn close_media(&mut self) {
        self.cancel_negotiation();
        self.ice.clear();
        if let Some(media) = &self.media {
            media.drop_next().await;
            media.close().await;
        }
    }

    /// The relay of the call's own ring when it is fresh. The ring's slot is released here, so a fetch still pending stops
    /// instead of running beside the fetch an answer makes without it.
    fn take_relay(&mut self, now: Instant) -> Option<Relay> {
        self.prefetch.take()?.fresh(now)
    }

    /// The relay choice of an answer or a dial, recorded when it was made.
    fn note_relay(&mut self, chosen: Option<RelaySource>) {
        if let Some(source) = chosen {
            self.report.step("relay", source.name());
        }
    }

    /// The media of the call as the report has it: codec, pair and the counters as they stand; null without a media session.
    async fn media_summary(&self) -> Value {
        let Some(m) = &self.media else { return Value::Null };
        let c = &m.counters;
        json!({
            "backend": m.backend().name(),
            "codec": m.sending(),
            "pair": m.selected_pair().await,
            "rtp": {
                "sent": c.sent.load(Ordering::Relaxed),
                "received": c.received.load(Ordering::Relaxed),
                "undecoded": c.undecoded.load(Ordering::Relaxed),
            },
            "decodedMs": c.decoded_samples.load(Ordering::Relaxed) / 48,
        })
    }

    /// Writes the report of the call, once, with the reason it ended for and the media as it stands.
    async fn finish(&self, state_dir: &Path) {
        let media = self.media_summary().await;
        write_report(&self.report, state_dir, self.ended.as_deref().unwrap_or("ended"), self.answered, media);
    }

    fn audio_summary(&self) -> Option<Value> {
        let hub = self.hub.as_ref()?;
        let target = hub.bridge.lock().map(|b| b.target).unwrap_or(0);
        Some(call_audio(&hub.stats(), target, self.media.as_ref().map(|m| &*m.counters)))
    }
}

/// The `callAudio` summary of a call: the figures of the bridge and the counters of the call, which are 0 without a media
/// session. The feeder's figures (`micSkippedMs`, `loopP99Ms`, `loopMaxMs`) stay 0 on a backend that records none.
fn call_audio(s: &Stats, target: usize, counters: Option<&Counters>) -> Value {
    let rtp = |f: fn(&Counters) -> u64| counters.map(f).unwrap_or(0);
    json!({ "callAudio": {
        "upPackets": s.up, "downPackets": s.down, "underruns": s.underruns, "targetMs": target / 48, "maxTargetMs": s.max_target / 48,
        "quietDroppedMs": s.quiet_samples / 48, "droppedMs": s.dropped_samples / 48,
        "micSkippedMs": rtp(|c| c.mic_skipped.load(Ordering::Relaxed).saturating_mul(10)), "loopP99Ms": rtp(|c| c.loop_delay.p99_ms()), "loopMaxMs": rtp(|c| c.loop_delay.max_ms()),
        "rtpSent": rtp(|c| c.sent.load(Ordering::Relaxed)), "rtpReceived": rtp(|c| c.received.load(Ordering::Relaxed)),
        "rtpUndecoded": rtp(|c| c.undecoded.load(Ordering::Relaxed)),
    }})
}

#[cfg(test)]
tokio::task_local! {
    /// The loopback audio hub of the test whose future is running, in place of `CALL_AUDIO_URL`.
    static HUB_URL: String;
}

struct Worker {
    e: Arc<Endpoint>,
    out: Out,
    state_dir: PathBuf,
    call: Option<Call>,
    idle_since: Instant,
    token_expiry: Instant,
    /// the pushes rung for in the last two minutes
    seen: HashMap<(String, String), Instant>,
    /// the token Trouter refused, until another one is current
    refusal: Refusal,
    /// until when the light host is given to answer the request for a fresh token it has now
    asking: Option<tokio::time::Instant>,
    /// when the host was last asked
    asked: Option<Instant>,
    /// how long the host is given, and the wait before it is asked again
    wait: Duration,
    retry: Duration,
    /// the registration on its way, replaced by the one of a new socket
    registering: Option<Task>,
    /// the clock of the token and retry decisions, a parameter so tests set the time
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    limits: Limits,
    /// the outcomes of the negotiation tasks, with the `since` of the call each belongs to
    outcome_tx: mpsc::UnboundedSender<(i64, Outcome)>,
    outcomes: mpsc::UnboundedReceiver<(i64, Outcome)>,
    /// the environment of the join task; a test sets one, otherwise the `join` command builds the production one
    join_env: Option<Arc<dyn JoinEnv>>,
    join_limits: JoinLimits,
    /// the record of an ended meeting call, which outlives the call row until its teardown is over
    teardown: Option<Teardown<Call>>,
}

fn discovery_of(dir: &Path) -> R<(Value, Instant)> {
    let file = dir.join("discovery.json");
    let meta = std::fs::metadata(&file).map_err(other)?;
    let v: Value = serde_json::from_slice(&std::fs::read(&file).map_err(other)?).map_err(other)?;
    let age = meta.modified().ok().and_then(|m| m.elapsed().ok()).unwrap_or_default();
    let life = Duration::from_secs(v["tokens"]["expiresIn"].as_u64().unwrap_or(3600));
    Ok((v, Instant::now() + life.saturating_sub(age)))
}

/// The Skype token of the discovery the light host wrote, and when it ends.
fn granted(dir: &Path) -> Option<(String, Instant)> {
    let (d, expiry) = discovery_of(dir).ok()?;
    Some((d["tokens"]["skypeToken"].as_str()?.to_string(), expiry))
}

/// Whether a push is the first of its call and participant in two minutes. The window starts at the first push and a
/// repeat does not move it.
fn first_time(seen: &mut HashMap<(String, String), Instant>, inc: &Incoming, now: Instant) -> bool {
    seen.retain(|_, first| now.saturating_duration_since(*first) <= PUSH_DEDUPE);
    match seen.entry((inc.call_id.clone(), inc.participant.clone())) {
        std::collections::hash_map::Entry::Occupied(_) => false,
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert(now);
            true
        }
    }
}

/// What the worker does with a request of the service that may announce a call.
enum Push {
    /// not a call event
    Other,
    /// a call event that cannot be read; acknowledged and handled like any other request, with the line to log
    Unreadable(String),
    /// a call it does not ring for, with the line to log
    Skipped(String),
    Ring(Box<Incoming>),
}

/// The line logged for a call event that does not ring: its number and a fixed cause, nothing of the event itself.
fn not_rung(evt: i64, cause: &str) -> String {
    format!("calling: push {evt} not rung: {cause}")
}

/// The token Trouter refused: asked for again from the light host once a minute until the token in use is another one.
#[derive(Default)]
struct Refusal {
    refused: Option<String>,
    tried: Option<Instant>,
}

impl Refusal {
    fn refused(&mut self, token: String) {
        self.refused = Some(token);
        self.tried = None;
    }

    fn clear(&mut self) {
        *self = Refusal::default();
    }

    fn due(&self, now: Instant, every: Duration) -> bool {
        self.refused.is_some() && self.tried.is_none_or(|t| now.saturating_duration_since(t) >= every)
    }

    fn tried(&mut self, now: Instant) {
        self.tried = Some(now);
    }

    /// Whether `token`, the one in use, is not the refused one; the refusal is over then.
    fn settled(&mut self, token: &str) -> bool {
        let over = self.refused.as_deref().is_some_and(|r| r != token);
        if over {
            self.clear();
        }
        over
    }
}

async fn terminated(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The next state change of Trouter; once its channel has ended this waits for ever, so a loop that selects on it does
/// not spin.
async fn next_link(links: &mut Option<mpsc::UnboundedReceiver<Link>>) -> Link {
    if let Some(rx) = links.as_mut() {
        if let Some(link) = rx.recv().await {
            return link;
        }
        eprintln!("calling: trouter link channel closed");
        *links = None;
    }
    std::future::pending().await
}

/// The stages of a failure that a log line or a report may name, longer ones before the shorter they start with. They are
/// the fixed beginnings of the errors of the calling code; nothing after one is kept but a three-digit status.
const STAGES: &[&str] = &[
    "registrar unreachable",
    "registrar",
    "attach",
    "ringing",
    "accept",
    "decline",
    "call create",
    "relay token",
    "ECS relay config",
    "mute",
    "leave",
    "webrtc",
    "no relay token service in ECS",
    "no TURN relay in ECS",
    "no local description",
    "offer without audio or candidates",
    "answer without audio",
    "no Skype token",
    "call payload too large",
    "no call payload",
    "meeting resolve",
    "meeting subscribe",
    "meeting join",
    "meeting not found",
];

/// A failure as a log line and a report carry it: a known stage and, for a service answer, its numeric status, else
/// `error`. Never the text of the error, which can carry a link, a body or whatever a server or a library wrote.
fn safe(err: &Fail) -> String {
    let text = match err {
        Fail::Status { status, .. } => return format!("http {status}"),
        Fail::SignedOut(_) => return "signed out".into(),
        Fail::NeedsSignIn(_) => return "needs sign in".into(),
        Fail::Other(text) => text.lines().next().unwrap_or(""),
    };
    let known = STAGES.iter().find_map(|stage| {
        let rest = text.strip_prefix(stage)?;
        (rest.is_empty() || rest.starts_with([' ', ':'])).then_some((*stage, rest))
    });
    let Some((stage, rest)) = known else {
        let link = text.starts_with("no ") && text.ends_with(" link") && !text.contains([':', '/']);
        return if link { "missing link" } else { "error" }.into();
    };
    let status: String = rest.strip_prefix(' ').unwrap_or("").chars().take_while(char::is_ascii_digit).collect();
    if status.len() == 3 { format!("{stage} {status}") } else { stage.to_string() }
}

/// Acknowledges a media answer of the far end on `ack`; a failure is logged and nothing else.
async fn acknowledge_media_answer(e: &Endpoint, conv: &Conversation, ack: &str) {
    match conv.acknowledge_media(e, ack).await {
        Ok(s) if (200..300).contains(&s) => {}
        Ok(s) => eprintln!("calling: media answer acknowledgement {s}"),
        Err(e) => eprintln!("calling: media answer acknowledgement: {}", safe(&e)),
    }
}

/// The Trouter loss as a report names it: one of four words, never the text of a socket error.
fn lost_reason(reason: &str) -> &'static str {
    match reason {
        "closed" => "closed",
        "silent" => "silent",
        "unauthorized" => "unauthorized",
        _ => "error",
    }
}

/// The log line of a Trouter connection lost. A refused token is not sent again before the host has given another one, so
/// the wait of such a loss is the earliest next try and not the time of it.
fn lost_line(kind: &str, retry_in: Duration) -> String {
    let secs = retry_in.as_secs();
    if kind == "unauthorized" {
        format!("calling: trouter lost ({kind}), next try in {secs} s at the earliest, once the Skype token is replaced")
    } else {
        format!("calling: trouter lost ({kind}), next try in {secs} s")
    }
}

/// Writes the report of a call that is over; one that fails to write is logged, with the kind of the error, and does not stop
/// the worker.
fn write_report(report: &Report, state_dir: &Path, end: &str, answered: bool, media: Value) {
    if let Err(err) = report.finish(state_dir, end, answered, media) {
        eprintln!("calling: call report not written ({:?})", err.kind());
    }
}

/// Why an answer failed, as the app and the call report get it: the stage and, for the accept, the status; never the text
/// of the error, which can carry a link or a body.
fn answer_failure(stage: &str, err: &Fail) -> String {
    let text = crate::agent::text_of(err);
    let status = text
        .strip_prefix("accept ")
        .filter(|_| stage == "accept")
        .map(|rest| rest.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .filter(|s| !s.is_empty());
    match status {
        Some(s) => format!("answer failed: accept {s}"),
        None => format!("answer failed: {stage}"),
    }
}

impl Worker {
    fn send(&self, v: Value) {
        self.out.send(&v);
    }

    fn account_now(&self) -> Account {
        let mut a = self.e.account.clone();
        a.token = self.e.token();
        a
    }

    /// Whether the light host is to be asked for a Skype token at `now`: no answer is awaited, and the token in use was
    /// refused or ends within 5 minutes, idle or in a call: a call that rings needs it at once (attach, progress,
    /// accept), and the lifetime of a Skype token follows the access token it came from (1260 s seen, 2026-11-15).
    fn refresh_due(&self, now: Instant) -> bool {
        let ending = now + Duration::from_secs(300) >= self.token_expiry;
        self.asking.is_none() && (self.refusal.due(now, self.retry) || (ending && self.asked.is_none_or(|t| now.saturating_duration_since(t) >= self.retry)))
    }

    /// Asks the host; its {tokenUpdated} comes through the inbox, and `refresh_timed_out` ends the wait. Nothing waits here.
    fn begin_refresh(&mut self, now: Instant) {
        self.send(json!({ "refreshToken": true }));
        self.asking = Some(tokio::time::Instant::now() + self.wait);
        self.asked = Some(now);
        self.refusal.tried(now);
    }

    /// The host answered, in time or not: the token of its discovery is the one in use from now.
    fn token_arrived(&mut self) {
        self.asking = None;
        let Some((token, expiry)) = granted(&self.state_dir) else { return };
        self.e.set_token(&token);
        self.token_expiry = expiry;
        if self.refusal.settled(&token) {
            eprintln!("calling: Skype token replaced");
        } else if self.refusal.refused.is_some() {
            eprintln!("calling: no new Skype token, next try in {} s", self.retry.as_secs());
        }
    }

    fn refresh_timed_out(&mut self) {
        self.asking = None;
        if self.refusal.refused.is_some() {
            eprintln!("calling: no answer for the Skype token, next try in {} s", self.retry.as_secs());
        }
    }

    /// Registers the current callback from a task of its own; a failure is logged and the endpoint tries again a minute
    /// later. A renewal leaves one that is on its way alone, a new socket replaces it.
    fn register_in_background(&mut self, kind: &'static str, replace: bool) {
        if !replace && self.registering.as_ref().is_some_and(Task::running) {
            return;
        }
        let e = self.e.clone();
        self.registering = Some(Task::spawn(async move {
            match e.register().await {
                Ok(()) => eprintln!("calling: registered ({kind})"),
                Err(err) => eprintln!("calling: registration failed ({})", safe(&err)),
            }
        }));
    }

    /// A state change of the Trouter connection. A new socket needs the registration again and a call in progress its links
    /// on that socket, and neither waits for the other or for the loop; no change of the connection ends the call or the
    /// worker.
    fn on_link(&mut self, link: Link) {
        match link {
            Link::Up { surl, reconnected } => {
                self.refusal.clear();
                if !reconnected {
                    return;
                }
                self.register_in_background("reconnect", true);
                let now = (self.clock)();
                let Some(call) = self.call.as_mut().filter(|c| c.state != State::Ended) else { return };
                let moved = call.surl != surl;
                call.surl = surl;
                call.report.step("trouter-up", if moved { "surl changed" } else { "same surl" });
                let links = match &call.meeting {
                    Some(meeting) => CallLinks::in_scope(&self.e, meeting.scope),
                    None => CallLinks::new(&self.e),
                };
                call.relink(links);
                call.keep_alive(&self.e, "reconnect");
                if let Some(meeting) = call.meeting.as_mut() {
                    meeting.kept_at = now;
                }
            }
            Link::Lost { reason, retry_in } => {
                let kind = lost_reason(&reason);
                eprintln!("{}", lost_line(kind, retry_in));
                if reason == "unauthorized" {
                    self.refusal.refused(self.e.token());
                }
                if let Some(call) = self.call.as_mut().filter(|c| c.state != State::Ended) {
                    call.report.lost();
                    call.report.step("trouter-lost", kind);
                }
            }
        }
    }

    /// A media session through the relay of the tenant, `cached` when given, else fetched now; the speaker goes to the
    /// hub of the call. `chosen` has the relay source as soon as it is picked, whether or not the session then comes up.
    /// The ICE servers it was made with come back with it.
    async fn media(&self, hub: Option<Arc<Hub>>, cached: Option<Relay>, chosen: &mut Option<RelaySource>) -> R<(Arc<Media>, Vec<IceServer>)> {
        make_media(&self.e, &self.account_now(), hub, cached, chosen).await
    }

    async fn hub() -> Option<Arc<Hub>> {
        hub_of(hub_target()).await
    }

    fn start_audio(media: &Media, hub: Option<Arc<Hub>>) {
        media.start_sending(Box::new(move || match &hub {
            Some(h) => h.microphone(),
            None => vec![0; FRAME_20],
        }));
    }

    /// What a request is to the worker: a call that rings, a call event that does not (a call is on, the push is a repeat)
    /// or cannot be read, or something else. A push that rings is entered in `seen`.
    fn judge(&mut self, body: &Value, now: Instant) -> Push {
        let evt = body["evt"].as_i64().unwrap_or(0);
        match Incoming::read(body) {
            None => Push::Other,
            Some(Err(cause)) => Push::Unreadable(not_rung(evt, cause)),
            Some(Ok(_)) if self.call.is_some() || self.teardown.is_some() => Push::Skipped(not_rung(evt, "busy")),
            Some(Ok(inc)) if !first_time(&mut self.seen, &inc, now) => Push::Skipped(not_rung(evt, "repeat")),
            Some(Ok(inc)) => Push::Ring(Box::new(inc)),
        }
    }

    /// A request of the service on Trouter: answered at once, then acted on.
    async fn on_request(&mut self, req: Request) {
        self.collect_meeting();
        let body = req.json();
        match self.judge(&body, Instant::now()) {
            Push::Ring(inc) => {
                self.e.trouter.answer(&req, 200, "");
                let key = (inc.call_id.clone(), inc.participant.clone());
                // a delivery that left no call can be tried again by the next one
                if !self.ring(*inc).await {
                    self.seen.remove(&key);
                }
                return;
            }
            Push::Skipped(line) => {
                eprintln!("{line}");
                self.e.trouter.answer(&req, 200, "");
                return;
            }
            Push::Unreadable(line) => eprintln!("{line}"),
            Push::Other => {}
        }
        let ev = event_of(&req);
        let scope = self.call.as_ref().and_then(|c| c.meeting.as_ref()).map(|m| m.scope);
        let issued = scope.is_none_or(|s| self.e.accepts(s, &req.url));
        let ack = match (&ev, scope) {
            (Event::Accepted { .. }, Some(scope)) if issued => CallLinks::acknowledgement_in(&self.e, scope).to_string(),
            (Event::Accepted { .. }, None) => CallLinks::acknowledgement(&self.e).to_string(),
            _ => String::new(),
        };
        self.e.trouter.answer(&req, 200, &ack);
        let now = (self.clock)();
        let Some(call) = self.call.as_mut() else { return };
        if !issued {
            call.stale_callback(callback_kind(&req.url).as_deref().unwrap_or("other"));
            return;
        }
        let resolver = scope.is_some_and(|s| self.e.is_resolver(s, &req.url));
        match ev {
            Event::Ended(_) | Event::Roster(_) if resolver => call.resolver_callback(&ev),
            Event::MediaAnswer { endpoint, answer, ack } => {
                if let Side::Outgoing { conv } = &call.side {
                    call.early.add(&endpoint, &answer);
                    if call.meeting.is_some() {
                        // the loop does not wait for a POST of a meeting call
                        let (e, conv, limit) = (self.e.clone(), conv.clone(), self.join_limits.post);
                        call.posting.retain(Task::running);
                        call.posting.push(Task::spawn(async move {
                            if tokio::time::timeout(limit, acknowledge_media_answer(&e, &conv, &ack)).await.is_err() {
                                eprintln!("calling: media answer acknowledgement timed out");
                            }
                        }));
                    } else {
                        acknowledge_media_answer(&self.e, conv, &ack).await;
                    }
                }
            }
            Event::Accepted { endpoint, answer, .. } if call.meeting.is_some() => call.on_acceptance(&req.json(), &endpoint, &answer, now),
            Event::Accepted { endpoint, answer, .. } => {
                if let (Side::Outgoing { .. }, Some(media)) = (&call.side, call.media.clone()) {
                    let answer = call.early.of_acceptance(&endpoint, &answer);
                    match media.answer(&answer).await {
                        Ok(()) => {
                            call.state = State::Connected;
                            call.answered = true;
                            call.call_leg = req.json()["callAcceptance"]["links"]["callLeg"].as_str().map(String::from);
                            call.report.step("accepted", &media.sending().unwrap_or_default());
                        }
                        Err(e) => {
                            eprintln!("calling: answer of the far end: {}", safe(&e));
                            call.end("answer failed: far end");
                        }
                    }
                }
            }
            Event::Roster(update) if call.meeting.is_some() => call.on_roster(&update, now),
            Event::MediaRenegotiation { sdp, new_offer, escalation, links } if call.meeting.is_some() && !call.takes_offers() => {
                call.hold_offer((sdp, new_offer, escalation, links));
            }
            Event::MediaRenegotiation { sdp, new_offer, escalation, links } => {
                let ctx = Negotiating { e: &self.e, limits: &self.limits, done: &self.outcome_tx };
                call.on_offer(ctx, sdp, new_offer, escalation, links);
            }
            event @ (Event::MediaAcknowledgement { .. } | Event::Retarget { .. }) => call.on_callback(event).await,
            Event::Ended(_) if call.meeting.is_some() => call.on_remote_end(&req.json()),
            Event::Ended(_) => call.end("remote end"),
            _ => {}
        }
        call.follow(&self.e, &self.join_limits, now);
        call.answer_held_offer(Negotiating { e: &self.e, limits: &self.limits, done: &self.outcome_tx });
    }

    /// An incoming call: attached, ringing, reported until answered, declined, or gone. False when the attach failed and
    /// no call was made.
    async fn ring(&mut self, inc: Incoming) -> bool {
        let since = crate::agent::now_ms();
        let mut report = Report::new(since, "in", &inc.caller, inc.group, inc.video);
        report.step("ring", "");
        let links = CallLinks::new(&self.e);
        let attached = match attach(&self.e, &inc, &links).await {
            Ok(a) => a,
            Err(e) => {
                let why = safe(&e);
                eprintln!("calling: attach: {why}");
                report.step("attached", &format!("failed: {why}"));
                report.step("end", "attach failed");
                write_report(&report, &self.state_dir, "attach failed", false, Value::Null);
                return false;
            }
        };
        report.step("attached", "");
        let rang = attached.ringing(&self.e).await;
        match &rang {
            Ok(()) => report.step("ringing-sent", "ok"),
            Err(e) => {
                let why = safe(e);
                eprintln!("calling: ringing: {why}");
                report.step("ringing-sent", &format!("failed: {why}"));
            }
        }
        let prefetch = rang.is_ok().then(|| {
            let (http, account) = (self.e.http.clone(), self.account_now());
            Prefetch::start(async move { relay(&http, &account).await })
        });
        let caller = if inc.caller.is_empty() { "Incoming call".to_string() } else { inc.caller.clone() };
        self.call = Some(Call {
            caller,
            since,
            state: State::Ringing,
            answered: false,
            muted: false,
            side: Side::Incoming { inc: Box::new(inc), attached: Box::new(attached) },
            early: EarlyAnswers::default(),
            links,
            media: None,
            hub: None,
            call_leg: None,
            started: Instant::now(),
            kept: Instant::now(),
            keepalive: None,
            outcomes: Arc::default(),
            prefetch,
            report,
            ended: None,
            surl: self.e.trouter.surl(),
            negotiator: Arc::default(),
            negotiation: None,
            awaiting: None,
            posting: Vec::new(),
            handed_answers: Vec::new(),
            sending: true,
            ice: Vec::new(),
            next_leg: None,
            meeting: None,
        });
        true
    }

    /// An answer that failed: the media and the hub it started are released, and when `end` the call ends here without a
    /// decline, so the other devices of the account keep ringing. The error is the safe reason, for the app and the report.
    async fn answer_failed(&mut self, hub: Option<Arc<Hub>>, media: Option<Arc<Media>>, stage: &str, err: &Fail, end: bool) -> Fail {
        if let Some(h) = &hub {
            h.close();
        }
        if let Some(m) = &media {
            m.close().await;
        }
        let reason = answer_failure(stage, err);
        eprintln!("calling: {reason}");
        if let Some(call) = self.call.as_mut() {
            call.report.step("answer", &reason);
            if end {
                call.end(&reason);
            }
        }
        other(reason)
    }

    /// The media, the offer and the conversation of an outgoing call; it always fetches its relay.
    async fn dial(&self, peer: &str, report: &mut Report) -> R<Dialed> {
        let hub = Self::hub().await;
        let mut chosen = None;
        let made = self.media(hub.clone(), None, &mut chosen).await;
        if let Some(source) = chosen {
            report.step("relay", source.name());
        }
        let (media, ice) = made?;
        let offer = media.offer().await?;
        let links = CallLinks::new(&self.e);
        let conv = Conversation::create(&self.e, &links, &[json!({ "id": peer, "participantId": uuid() })], &offer).await?;
        Self::start_audio(&media, hub.clone());
        Ok(Dialed { media, ice, hub, conv, links })
    }

    /// What the join task of a meeting call has made since the last look, applied to the call in the order it came: the media,
    /// the steps it passed, the answer of the join with its roster and the instant it returned, the end the task gave. The
    /// clocks of the session run on the worker clock. An ended call stays in `call` until the tick moves it into the record.
    fn collect_meeting(&mut self) {
        let now = (self.clock)();
        let Some(call) = self.call.as_mut() else { return };
        let Some(meeting) = call.meeting.as_mut() else { return };
        let taken = meeting.staged.take_all();
        if let Some(a) = taken.acquired {
            call.media = Some(a.media().clone());
            call.hub = a.hub().cloned();
            call.ice = a.ice().to_vec();
            if let Side::Outgoing { conv } = &mut call.side {
                conv.media_leg = a.media_leg().to_string();
            }
            call.report.step("acquired", "");
        }
        for step in taken.steps {
            call.report.step(step, "");
        }
        if let Some(j) = taken.joined {
            if meeting.session.phase() == Phase::Ended {
                // an answer that came after the end is stale: the call does not take it and no leave follows it
                meeting.stale_join = true;
            } else {
                call.side = Side::Outgoing { conv: j.conversation.with_scope(meeting.scope) };
                meeting.joined = true;
                call.report.step("joined", "");
                if j.roster.is_object() {
                    meeting.session.roster_snapshot(&j.roster);
                }
                meeting.session.joined(j.at.unwrap_or(now));
            }
        }
        if let Some(end) = taken.end {
            meeting.session.fail(end);
        }
        meeting.session.tick(now);
        call.follow(&self.e, &self.join_limits, now);
        call.answer_held_offer(Negotiating { e: &self.e, limits: &self.limits, done: &self.outcome_tx });
    }

    /// The ended meeting call goes into the teardown record. Its cancel flag went up with its end; the drain gives the join
    /// task the cancel wait, leaves what is owed once, and closes the media and the hub, under a real deadline of its own.
    async fn begin_teardown(&mut self, mut call: Call) {
        call.collect();
        let media = call.media_summary().await;
        let (media_now, hub) = (call.media.clone(), call.hub.clone());
        let held = match &call.side {
            Side::Outgoing { conv } => Some(conv.clone()),
            Side::Incoming { .. } => None,
        };
        let Some(meeting) = call.meeting.as_mut() else { return };
        let _ = meeting.cancel.send(true);
        let finished = meeting.finished.take().unwrap_or_else(|| oneshot::channel().1);
        let how = if meeting.session.end() == Some(End::Left) { Leave::Hangup } else { Leave::Cancel };
        let scope = meeting.scope;
        let drain = Drain {
            finished,
            staged: meeting.staged.clone(),
            endpoint: self.e.clone(),
            limits: self.join_limits,
            how,
            ending: Ending { remote: meeting.remote_end, joined: meeting.joined, late: meeting.stale_join },
            joined_conv: held.filter(|_| meeting.joined),
            media: media_now,
            hub,
        };
        self.teardown = Some(Teardown::begin(call, media, scope, drain));
    }

    /// Whether the drain of the record has ended, by itself or at its deadline.
    fn teardown_done(&mut self) -> bool {
        self.teardown.as_ref().is_some_and(Teardown::done)
    }

    /// The report of the teardown, written once: the three counts of the leaves, then the `end` step. The record is dropped,
    /// which retires the scope of the call and ends what the call still owned, and the idle time starts again.
    fn finalize_teardown(&mut self) {
        let Some(mut record) = self.teardown.take() else { return };
        if let Some(tally) = record.finalize() {
            let media = record.media.clone();
            let call = &mut record.call;
            if let Some(meeting) = &call.meeting {
                for (name, n) in [("roster", meeting.roster_n), ("renegotiation", meeting.reneg_n), ("stale callback", meeting.stale), ("resolver callback", meeting.resolver_n)] {
                    if n > NOISY_STEPS {
                        call.report.step(&format!("{name} omitted"), &(n - NOISY_STEPS).to_string());
                    }
                }
            }
            call.report.step("left", &tally.words());
            let reason = call.ended.clone().unwrap_or_else(|| "ended".into());
            call.report.step("end", &reason);
            write_report(&call.report, &self.state_dir, &reason, call.answered, media);
        }
        drop(record);
        self.idle_since = Instant::now();
    }

    /// The stop path of the teardown, idempotent: waits for the drain at most `remaining`, then finalizes.
    async fn finish_teardown(&mut self, remaining: Duration) {
        if let Some(record) = self.teardown.as_mut() {
            record.wait(remaining).await;
        }
        self.finalize_teardown();
    }

    async fn command(&mut self, m: &Map<String, Value>) -> R<()> {
        self.collect_meeting();
        let op = m.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "call" => {
                if self.call.is_some() || self.teardown.is_some() {
                    return Err(other("call already active"));
                }
                let peer = m.get("peer").and_then(Value::as_str).unwrap_or("");
                if !regex::Regex::new(r"(?i)^8:orgid:[a-f0-9-]{36}$").expect("fixed").is_match(peer) {
                    return Err(other("invalid peer"));
                }
                let since = crate::agent::now_ms();
                let mut report = Report::new(since, "out", peer, false, false);
                let Dialed { media, ice, hub, conv, links } = match self.dial(peer, &mut report).await {
                    Ok(d) => d,
                    Err(err) => {
                        let reason = format!("call failed: {}", safe(&err));
                        report.step("end", &reason);
                        write_report(&report, &self.state_dir, &reason, false, Value::Null);
                        return Err(err);
                    }
                };
                let name = m.get("name").and_then(Value::as_str).unwrap_or(peer).to_string();
                self.call = Some(Call {
                    caller: name,
                    since,
                    state: State::Connecting,
                    answered: false,
                    muted: false,
                    side: Side::Outgoing { conv },
                    early: EarlyAnswers::default(),
                    links,
                    media: Some(media),
                    hub,
                    call_leg: None,
                    started: Instant::now(),
                    kept: Instant::now(),
                    keepalive: None,
                    outcomes: Arc::default(),
                    prefetch: None,
                    report,
                    ended: None,
                    surl: self.e.trouter.surl(),
                    negotiator: Arc::default(),
                    negotiation: None,
                    awaiting: None,
                    posting: Vec::new(),
                    handed_answers: Vec::new(),
                    sending: true,
                    ice,
                    next_leg: None,
                    meeting: None,
                });
                Ok(())
            }
            "answer" => {
                if self.call.is_none() && self.teardown.is_some() {
                    return Err(other("call already active"));
                }
                let Some(call) = self.call.as_ref() else { return Err(other("no current call")) };
                if m.get("since").and_then(Value::as_i64) != Some(call.since) {
                    return Err(other("stale call"));
                }
                let Side::Incoming { inc, attached } = &call.side else { return Err(other("not an incoming call")) };
                if call.state != State::Ringing {
                    return Err(other("call not ringing"));
                }
                let (offer, leg) = attached.media_for(inc).ok_or_else(|| other("no offer to answer"))?;
                if let Some(call) = self.call.as_mut() {
                    call.report.step("answer", "requested");
                }
                let hub = Self::hub().await;
                let cached = self.call.as_mut().and_then(|c| c.take_relay(Instant::now()));
                let mut chosen = None;
                let made = self.media(hub.clone(), cached, &mut chosen).await;
                if let Some(call) = self.call.as_mut() {
                    call.note_relay(chosen);
                }
                let (media, ice) = match made {
                    Ok(m) => m,
                    Err(err) => return Err(self.answer_failed(hub, None, "media", &err, false).await),
                };
                let answer = match media.accept_offer(&offer).await {
                    Ok(a) => a,
                    Err(err) => return Err(self.answer_failed(hub, Some(media), "offer", &err, true).await),
                };
                let accepted = match self.call.as_ref().map(|c| &c.side) {
                    Some(Side::Incoming { attached, .. }) => attached.accept(&self.e, &answer, &leg).await,
                    _ => Err(other("call gone")),
                };
                let links = match accepted {
                    Ok(l) => l,
                    Err(err) => return Err(self.answer_failed(hub, Some(media), "accept", &err, true).await),
                };
                let call = self.call.as_mut().ok_or_else(|| other("call gone"))?;
                Self::start_audio(&media, hub.clone());
                call.call_leg = links.get("callLeg").and_then(Value::as_str).map(String::from);
                call.report.step("accepted", &media.sending().unwrap_or_default());
                call.media = Some(media);
                call.ice = ice;
                call.hub = hub;
                call.state = State::Connected;
                call.answered = true;
                Ok(())
            }
            "join" => {
                if self.call.is_some() || self.teardown.is_some() {
                    return Err(other("call already active"));
                }
                let bad = || other("bad target");
                let via = m.get("via").and_then(Value::as_str).unwrap_or("");
                let expect = m.get("expect").and_then(Value::as_str);
                let name = m.get("name").and_then(Value::as_str);
                let target = m.get("target").and_then(join::target_of).filter(|t| t.validate()).ok_or_else(bad)?;
                let shaped = match via {
                    "chat" => expect.is_some(),
                    "link" => expect.is_none(),
                    _ => false,
                };
                if !shaped || !expect.is_none_or(is_meeting_thread) || name.is_some_and(|n| n.chars().count() > 200) {
                    return Err(bad());
                }
                let since = crate::agent::now_ms();
                let mut report = Report::new(since, "out", "", true, false);
                report.step("join", via);
                let scope = self.e.new_scope();
                let links = CallLinks::in_scope(&self.e, scope);
                let ids = JoinIds { chain: uuid(), participant: uuid(), media_leg: uuid().replace('-', "").to_uppercase() };
                let env: Arc<dyn JoinEnv> = match &self.join_env {
                    Some(env) => env.clone(),
                    None => Arc::new(ProdEnv { e: self.e.clone(), hub: hub_target(), media_leg: ids.media_leg.clone() }),
                };
                let mut conv = Conversation::joined(&ids.chain, &ids.participant, Map::new());
                conv.media_leg = ids.media_leg.clone();
                let staged = Arc::new(Staged::default());
                let (cancel, cancelled) = watch::channel(false);
                let now = (self.clock)();
                let session = Session::new(&self.e.account.mri(), now, self.join_limits);
                let work = JoinWork {
                    env: env.clone(),
                    endpoint: self.e.clone(),
                    links: links.clone(),
                    scope,
                    ids,
                    target,
                    expect: expect.map(String::from),
                    limits: self.join_limits,
                    clock: self.clock.clone(),
                    staged: staged.clone(),
                };
                let (finished_tx, finished) = oneshot::channel();
                let task = Task::spawn(async move {
                    join::run(work, cancelled).await;
                    let _ = finished_tx.send(());
                });
                self.call = Some(Call {
                    caller: name.unwrap_or("Teams meeting").to_string(),
                    since,
                    state: State::Connecting,
                    answered: false,
                    muted: true,
                    side: Side::Outgoing { conv: conv.with_scope(scope) },
                    early: EarlyAnswers::default(),
                    links,
                    media: None,
                    hub: None,
                    call_leg: None,
                    started: Instant::now(),
                    kept: Instant::now(),
                    keepalive: None,
                    outcomes: Arc::default(),
                    prefetch: None,
                    report,
                    ended: None,
                    surl: self.e.trouter.surl(),
                    negotiator: Arc::default(),
                    negotiation: None,
                    awaiting: None,
                    posting: Vec::new(),
                    handed_answers: Vec::new(),
                    sending: true,
                    ice: Vec::new(),
                    next_leg: None,
                    meeting: Some(Meeting {
                        session,
                        staged,
                        _task: task,
                        finished: Some(finished),
                        cancel,
                        scope,
                        env,
                        kept_at: now,
                        joined: false,
                        admitted: false,
                        remote_end: false,
                        stale: 0,
                        resolver_n: 0,
                        stale_join: false,
                        roster_n: 0,
                        reneg_n: 0,
                        results: Arc::default(),
                        applying: None,
                        _muting: None,
                        deferred: None,
                        held_offer: None,
                    }),
                });
                Ok(())
            }
            "hangup" => {
                let Some(call) = self.call.as_mut() else { return Err(other("no current call")) };
                if let Some(meeting) = call.meeting.as_mut() {
                    if meeting.session.local_leave().is_some() {
                        call.sync_meeting();
                    }
                    return Ok(());
                }
                match (&call.side, call.state) {
                    (Side::Incoming { attached, .. }, State::Ringing) => attached.decline(&self.e).await?,
                    _ => call.conversation().leave(&self.e).await?,
                }
                call.end("hangup");
                Ok(())
            }
            "mute" => {
                let on = m.get("on").and_then(Value::as_bool).ok_or_else(|| other("mute: on"))?;
                let Some(call) = self.call.as_mut() else { return Err(other("no current call")) };
                if let Some(meeting) = call.meeting.as_mut() {
                    if meeting.session.phase() == Phase::Ended {
                        return Err(other("call ended"));
                    }
                    let post = meeting.session.set_muted(on);
                    if let Some(value) = post {
                        if meeting.joined {
                            call.post_mute(&self.e, self.join_limits.post, value, Duration::ZERO);
                        } else {
                            meeting.deferred = Some(value);
                        }
                    }
                    call.follow(&self.e, &self.join_limits, (self.clock)());
                    return Ok(());
                }
                if call.state != State::Connected {
                    return Err(other("call not connected"));
                }
                if call.muted != on {
                    call.conversation().set_muted(&self.e, on).await?;
                    if let Some(media) = &call.media {
                        media.muted.store(on, Ordering::Relaxed);
                    }
                    call.muted = on;
                }
                Ok(())
            }
            _ => Err(other("unknown command")),
        }
    }

    /// A command of the app, answered {command: id, ok, error}.
    async fn run(&mut self, m: &Map<String, Value>) {
        let id = m.get("id").cloned().unwrap_or(Value::Null);
        match self.command(m).await {
            Ok(()) => self.send(json!({ "command": id, "ok": true })),
            Err(err) => self.send(json!({ "command": id, "ok": false, "error": crate::agent::text_of(&err) })),
        }
    }

    /// Every 500 ms: the call reported, ended when its media failed or it rang too long, kept alive, cleared once ended. An
    /// ended meeting call goes into the teardown record, which is collected here once its drain has ended.
    async fn tick(&mut self) {
        if self.e.registration_due_now() {
            self.register_in_background("renewal", false);
        }
        self.collect_meeting();
        if self.teardown_done() {
            self.finalize_teardown();
        }
        let now = (self.clock)();
        let Some(call) = self.call.as_mut() else { return };
        call.collect();
        if call.state == State::Ringing && call.started.elapsed() > RING_FOR {
            call.end("ring expired");
        }
        if call.state != State::Ended {
            call.tick_peers(Negotiating { e: &self.e, limits: &self.limits, done: &self.outcome_tx }).await;
        }
        // a next peer still on its way keeps the call, until it is dropped at its limit
        if let Some(media) = &call.media
            && matches!(media.state(), LinkState::Failed | LinkState::Closed)
            && media.next_state().is_none_or(|s| matches!(s, LinkState::Failed | LinkState::Closed))
            && call.state != State::Ringing
        {
            match call.meeting.as_mut() {
                Some(meeting) => {
                    meeting.session.fail(End::Media);
                    call.sync_meeting();
                }
                None => call.end("media failed"),
            }
        }
        let meeting_due = call.meeting.as_ref().is_some_and(|m| {
            matches!(m.session.phase(), Phase::Lobby | Phase::In) && join::keepalive_due(m.kept_at, now, m.session.keepalive_period())
        });
        if meeting_due {
            call.keep_alive(&self.e, "timer");
            if let Some(meeting) = call.meeting.as_mut() {
                meeting.kept_at = now;
            }
        } else if call.meeting.is_none() && call.state == State::Connected && call.kept.elapsed() > KEEP_ALIVE {
            call.keep_alive(&self.e, "timer");
        }
        let report = call.report();
        self.out.send(&report);
        if call.state == State::Ended {
            if let Some(a) = call.audio_summary() {
                self.out.send(&a);
            }
            if let Some(m) = &call.media {
                let c = &m.counters;
                eprintln!(
                    "calling: media {:?}, pair {}, rtp sent {} received {} undecoded {} decoded {} ms",
                    m.state(),
                    m.selected_pair().await.unwrap_or_else(|| "none".into()),
                    c.sent.load(Ordering::Relaxed),
                    c.received.load(Ordering::Relaxed),
                    c.undecoded.load(Ordering::Relaxed),
                    c.decoded_samples.load(Ordering::Relaxed) / 48
                );
            }
            if call.meeting.is_some() {
                if let Some(ended) = self.call.take() {
                    self.begin_teardown(ended).await;
                }
                return;
            }
            call.collect();
            call.finish(&self.state_dir).await;
            if let Some(h) = &call.hub {
                h.close();
            }
            call.close_media().await;
            self.call = None;
            self.idle_since = Instant::now();
        }
    }

    /// The end of the worker: the call left, the registration removed with its marker. A meeting call, or a record that the
    /// tick began, is torn down under the one deadline of the record, counted from its creation on the real clock, and the
    /// stop of the endpoint is bounded; no tick runs after the loop has ended.
    async fn stop(&mut self) {
        self.registering = None;
        self.asking = None;
        self.collect_meeting();
        let mut bounded = self.teardown.is_some();
        if let Some(mut call) = self.call.take() {
            if call.meeting.is_some() {
                bounded = true;
                if let Some(meeting) = call.meeting.as_mut()
                    && meeting.session.local_leave().is_some()
                {
                    call.sync_meeting();
                }
                self.begin_teardown(call).await;
            } else {
                if call.state != State::Ended {
                    let _ = match (&call.side, call.state) {
                        (Side::Incoming { attached, .. }, State::Ringing) => attached.decline(&self.e).await,
                        _ => call.conversation().leave(&self.e).await,
                    };
                    call.end("worker stopped");
                }
                call.collect();
                call.finish(&self.state_dir).await;
                if let Some(h) = &call.hub {
                    h.close();
                }
                call.close_media().await;
            }
        }
        let remaining = self.teardown.as_ref().map(|t| t.remaining()).unwrap_or_default();
        self.finish_teardown(remaining).await;
        if bounded {
            if tokio::time::timeout(self.join_limits.endpoint_stop, self.e.stop()).await.is_err() {
                self.e.trouter.close();
            }
        } else {
            self.e.stop().await;
        }
        let _ = std::fs::remove_file(self.state_dir.join("owned-registration.json"));
    }
}

/// The worker until SIGTERM, the end of its channel or 45 idle minutes. Exit code 0 then; 1 when it could not start.
pub async fn serve() -> i32 {
    let state_dir = PathBuf::from(std::env::var("HOST_STATE").unwrap_or_else(|_| "/state".into()));
    let Some(stream) = crate::agent::ipc::from_env() else {
        eprintln!("calling: no IPC channel (NODE_CHANNEL_FD)");
        return 1;
    };
    let (out, mut inbox) = crate::agent::ipc::open(stream);
    let started = async {
        Backend::from_env().map_err(Fail::Other)?;
        let (discovery, token_expiry) = discovery_of(&state_dir)?;
        let account = Account::of(&discovery, &std::env::var("CALLING_NAME").unwrap_or_else(|_| "TeamsRelay".into()))?;
        let (e, requests, links) = Endpoint::start(account).await?;
        eprintln!("calling: registered (start)");
        // the light host removes a registration a dead worker left behind (owned_registration of agent/calls.rs)
        let marker = json!({ "endpoint": e.registration, "registrar": e.registrar() });
        crate::agent::write_private(&state_dir.join("owned-registration.json"), marker.to_string().as_bytes()).map_err(other)?;
        Ok::<_, Fail>((e, requests, links, token_expiry))
    };
    let (e, mut requests, links, token_expiry) = match started.await {
        Ok(s) => s,
        Err(err) => {
            out.send(&json!({ "fatal": crate::agent::text_of(&err) }));
            return 1;
        }
    };
    let (term_tx, mut stop) = watch::channel(false);
    if let Ok(mut term) = crate::agent::terminate() {
        tokio::spawn(async move {
            term.recv().await;
            term_tx.send_replace(true);
        });
    }
    let mut links = Some(links);
    let mut w = Worker::new(Arc::new(e), out, state_dir, token_expiry);
    run_worker(&mut w, &mut requests, &mut links, &mut inbox, &mut stop, Duration::from_millis(500)).await;
    0
}

impl Worker {
    fn new(e: Arc<Endpoint>, out: Out, state_dir: PathBuf, token_expiry: Instant) -> Worker {
        let (outcome_tx, outcomes) = mpsc::unbounded_channel();
        Worker {
            e,
            out,
            state_dir,
            call: None,
            idle_since: Instant::now(),
            token_expiry,
            seen: HashMap::new(),
            refusal: Refusal::default(),
            asking: None,
            asked: None,
            wait: REFRESH_WAIT,
            retry: REGISTER_RETRY,
            registering: None,
            clock: Arc::new(Instant::now),
            limits: Limits::default(),
            outcome_tx,
            outcomes,
            join_env: None,
            join_limits: JoinLimits::default(),
            teardown: None,
        }
    }

    /// The outcome of a negotiation task of a call, applied if it is still the one of the call and of its attempt.
    async fn apply_outcome(&mut self, since: i64, o: Outcome) {
        let Some(call) = self.call.as_mut().filter(|c| c.since == since) else { return };
        call.on_outcome(Negotiating { e: &self.e, limits: &self.limits, done: &self.outcome_tx }, o).await;
    }

    /// Receives one outcome and applies it as the loop does.
    #[cfg(test)]
    async fn next_outcome(&mut self) {
        if let Some((since, o)) = self.outcomes.recv().await {
            self.apply_outcome(since, o).await;
        }
    }
}

#[derive(Clone)]
struct HubTarget {
    url: String,
    token: Option<String>,
}

fn hub_target() -> Option<HubTarget> {
    let url = std::env::var("CALL_AUDIO_URL").ok();
    #[cfg(test)]
    let url = HUB_URL.try_with(Clone::clone).ok().or(url);
    let url = url.filter(|u| !u.is_empty())?;
    let token = std::env::var("CALL_AUDIO_TOKEN_FILE").ok().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| t.trim().to_string());
    Some(HubTarget { url, token })
}

async fn hub_of(target: Option<HubTarget>) -> Option<Arc<Hub>> {
    let HubTarget { url, token } = target?;
    match Hub::connect(&url, token.as_deref()).await {
        Ok(h) => Some(Arc::new(h)),
        Err(_) => {
            eprintln!("calling: audio hub unavailable");
            None
        }
    }
}

async fn make_media(e: &Endpoint, account: &Account, hub: Option<Arc<Hub>>, cached: Option<Relay>, chosen: &mut Option<RelaySource>) -> R<(Arc<Media>, Vec<IceServer>)> {
    let backend = Backend::from_env().map_err(Fail::Other)?;
    let (r, source) = relay_or(cached, relay(&e.http, account)).await?;
    *chosen = Some(source);
    let (speaker, mut heard) = mpsc::unbounded_channel::<Vec<i16>>();
    let ice = relay_servers(&r);
    let media = Arc::new(Media::new(backend, ice.clone(), speaker).await?);
    tokio::spawn(async move {
        while let Some(pcm) = heard.recv().await {
            if let Some(h) = &hub {
                h.speaker(&pcm);
            }
        }
    });
    eprintln!("calling: relay {source:?}");
    Ok((media, ice))
}

async fn run_worker(
    w: &mut Worker,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    links: &mut Option<mpsc::UnboundedReceiver<Link>>,
    inbox: &mut mpsc::UnboundedReceiver<Value>,
    stop: &mut watch::Receiver<bool>,
    every: Duration,
) {
    w.announce_ready();
    drive(w, requests, links, inbox, stop, every).await;
    w.stop().await;
}

/// The readiness message of the worker: `stage` is what the light host reads, `caps` names what the worker can do.
pub fn ready_message() -> Value {
    json!({ "stage": "worker-ready", "caps": ["join"] })
}

impl Worker {
    /// Tells the light host the worker is ready, once, at its start; the only place that sends `worker-ready`.
    fn announce_ready(&self) {
        self.send(ready_message());
    }
}

/// The production environment of a join: the endpoint, the hub target read on the loop when the command came, and the media
/// leg of the join.
struct ProdEnv {
    e: Arc<Endpoint>,
    hub: Option<HubTarget>,
    media_leg: String,
}

/// The media and the hub an acquisition has made and not yet handed over: closed when this is dropped, whether the
/// acquisition failed or its future was dropped at its bound.
struct Unhanded {
    media: Option<Arc<Media>>,
    hub: Option<Arc<Hub>>,
}

impl Unhanded {
    fn disarm(&mut self) {
        self.media = None;
        self.hub = None;
    }
}

impl Drop for Unhanded {
    fn drop(&mut self) {
        if let Some(h) = self.hub.take() {
            h.close();
        }
        if let (Some(media), Ok(runtime)) = (self.media.take(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(JoinLimits::default().media_close, media.close()).await;
            });
        }
    }
}

#[async_trait]
impl JoinEnv for ProdEnv {
    async fn acquire(&self) -> R<Acquired> {
        let hub = hub_of(self.hub.clone()).await;
        let mut unhanded = Unhanded { media: None, hub: hub.clone() };
        let mut chosen = None;
        let (media, ice) = make_media(&self.e, &join::account_now(&self.e), hub.clone(), None, &mut chosen).await?;
        unhanded.media = Some(media.clone());
        let offer = media.offer().await?;
        unhanded.disarm();
        let acquired = Acquired::new(media, hub.clone(), ice, offer, self.media_leg.clone());
        Worker::start_audio(acquired.media(), hub);
        Ok(acquired)
    }

    async fn apply_answer(&self, media: Arc<Media>, ngc: String) -> R<()> {
        media.answer(&ngc).await
    }

    fn service_url(&self) -> R<String> {
        self.e.account.gtms("calling_conversationServiceUrl")
    }
}

/// The loop of the worker, until SIGTERM, the end of the inbox or of the requests, a token that cannot be renewed or
/// `RECYCLE` idle. Nothing in it waits for the light host, the registrar or the keepalive of a call: the host's answer is
/// a deadline of this select, the registration and the keepalive run as tasks of the worker, so a command, a request, the
/// ring timer and a stop are seen within a tick whatever those are doing.
async fn drive(
    w: &mut Worker,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    links: &mut Option<mpsc::UnboundedReceiver<Link>>,
    inbox: &mut mpsc::UnboundedReceiver<Value>,
    stop: &mut watch::Receiver<bool>,
    every: Duration,
) {
    let mut tick = tokio::time::interval(every);
    loop {
        let now = (w.clock)();
        if w.refresh_due(now) {
            w.begin_refresh(now);
        }
        if now >= w.token_expiry && w.asking.is_none() {
            eprintln!("calling: no fresh Skype token, worker ended");
            break;
        }
        let deadline = w.asking;
        tokio::select! {
            req = requests.recv() => match req {
                Some(r) => w.on_request(r).await,
                None => {
                    eprintln!("calling: Trouter connection lost");
                    break;
                }
            },
            link = next_link(links) => w.on_link(link),
            outcome = w.outcomes.recv() => {
                if let Some((since, o)) = outcome {
                    w.apply_outcome(since, o).await;
                }
            }
            msg = inbox.recv() => match msg {
                Some(Value::Object(m)) if m.contains_key("op") => w.run(&m).await,
                Some(m) if m.get("tokenUpdated").is_some() => w.token_arrived(),
                Some(_) => {}
                None => break,
            },
            _ = tick.tick() => {
                w.tick().await;
                if join::recycle_due(w.call.is_none(), w.teardown.is_none(), w.idle_since.elapsed(), RECYCLE) {
                    break;
                }
            }
            _ = async { match deadline { Some(d) => tokio::time::sleep_until(d).await, None => std::future::pending::<()>().await } } => w.refresh_timed_out(),
            _ = terminated(stop) => break,
        }
    }
}

#[cfg(all(test, feature = "libwebrtc"))]
#[path = "serve_native_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::super::signaling::tests::{LocalRegistrar, LocalTrouter, local_registrar, local_trouter, started_calm};
    use super::*;
    use super::super::media::fake::Script;
    use super::super::media::{NextAnswer, Reanswer};
    use super::super::sdp::{self, Hold};
    use super::super::signaling::callback_tag;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
    use tokio::net::UnixStream;
    use tokio::task::LocalSet;

    fn incoming(call: &str, participant: &str) -> Incoming {
        Incoming {
            call_id: call.into(),
            caller: "8:orgid:caller".into(),
            caller_name: "Caller".into(),
            participant: participant.into(),
            links: Map::new(),
            offer: String::new(),
            media_leg: String::new(),
            conversation: String::new(),
            group: false,
            video: false,
        }
    }

    /// A state directory whose discovery.json holds `token`.
    fn state_with(token: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("serve-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).expect("dir");
        grant(&dir, token);
        dir
    }

    fn grant(dir: &Path, token: &str) {
        std::fs::write(dir.join("discovery.json"), json!({ "tokens": { "skypeToken": token, "expiresIn": 3600 } }).to_string()).expect("discovery");
    }

    fn call_of(state: State) -> Call {
        let past = Instant::now().checked_sub(Duration::from_secs(30)).expect("uptime");
        Call {
            caller: "Caller".into(),
            since: 7,
            state,
            answered: state == State::Connected,
            muted: true,
            side: Side::Outgoing { conv: Conversation::joined("chain", "p-1", Map::new()) },
            early: EarlyAnswers::default(),
            links: CallLinks { conversation: Map::new(), invitation: Map::new(), media_controller: Map::new() },
            media: None,
            hub: None,
            call_leg: Some("https://leg".into()),
            started: past,
            kept: past,
            keepalive: None,
            outcomes: Arc::default(),
            prefetch: None,
            report: Report::new(7, "in", "8:orgid:caller", false, false),
            ended: None,
            surl: "https://s/v4/f/1/".into(),
            negotiator: Arc::default(),
            negotiation: None,
            awaiting: None,
            posting: Vec::new(),
            handed_answers: Vec::new(),
            sending: true,
            ice: Vec::new(),
            next_leg: None,
            meeting: None,
        }
    }

    #[test]
    fn the_call_audio_report_takes_the_feeder_figures_from_the_counters_and_keeps_its_keys() {
        let counters = Counters::default();
        counters.mic_skipped.store(6, Ordering::Relaxed);
        counters.sent.store(11, Ordering::Relaxed);
        for _ in 0..99 {
            counters.loop_delay.record(Duration::from_millis(3));
        }
        counters.loop_delay.record(Duration::from_micros(250_400));
        let report = call_audio(&Stats { up: 1, ..Stats::default() }, 4_800, Some(&counters));
        let audio = &report["callAudio"];
        assert_eq!((audio["micSkippedMs"].as_u64(), audio["loopP99Ms"].as_u64(), audio["loopMaxMs"].as_u64()), (Some(60), Some(3), Some(250)));
        assert_eq!((audio["upPackets"].as_u64(), audio["targetMs"].as_u64(), audio["rtpSent"].as_u64()), (Some(1), Some(100), Some(11)));
        let mut keys: Vec<&str> = audio.as_object().expect("an object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = [
            "upPackets", "downPackets", "underruns", "targetMs", "maxTargetMs", "quietDroppedMs", "droppedMs", "micSkippedMs", "loopP99Ms", "loopMaxMs", "rtpSent", "rtpReceived", "rtpUndecoded",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(report.as_object().map(|o| o.len()), Some(1), "callAudio is the only key");
    }

    #[test]
    fn the_call_audio_report_of_a_call_without_feeder_samples_or_media_keeps_the_three_figures_at_zero() {
        for counters in [Some(Counters::default()), None] {
            let report = call_audio(&Stats::default(), 0, counters.as_ref());
            let audio = &report["callAudio"];
            assert_eq!((audio["micSkippedMs"].as_u64(), audio["loopP99Ms"].as_u64(), audio["loopMaxMs"].as_u64()), (Some(0), Some(0), Some(0)));
        }
    }

    #[test]
    fn a_push_rings_once_per_two_minutes() {
        let mut seen = HashMap::new();
        let t0 = Instant::now();
        let inc = incoming("call-1", "p-1");
        assert!(first_time(&mut seen, &inc, t0));
        assert!(!first_time(&mut seen, &inc, t0 + Duration::from_secs(119)));
        assert!(first_time(&mut seen, &incoming("call-1", "p-2"), t0 + Duration::from_secs(1)));
        assert!(first_time(&mut seen, &inc, t0 + Duration::from_secs(121)));
    }

    #[test]
    fn a_repeat_does_not_move_the_window_of_the_first_push() {
        let mut seen = HashMap::new();
        let t0 = Instant::now();
        let inc = incoming("call-1", "p-1");
        assert!(first_time(&mut seen, &inc, t0));
        assert!(!first_time(&mut seen, &inc, t0 + Duration::from_secs(100)));
        assert!(first_time(&mut seen, &inc, t0 + Duration::from_secs(121)));
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn a_refused_token_is_due_at_once_then_once_a_minute_until_another_one_is_current() {
        let (mut r, minute) = (Refusal::default(), Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(!r.due(t0, minute));
        r.refused("old".into());
        assert!(r.due(t0, minute));
        r.tried(t0);
        assert!(!r.due(t0 + Duration::from_secs(59), minute));
        assert!(r.due(t0 + Duration::from_secs(60), minute));
        r.tried(t0 + Duration::from_secs(60));
        assert!(!r.settled("old"));
        assert!(!r.due(t0 + Duration::from_secs(61), minute));
        assert!(r.settled("new"));
        assert!(!r.due(t0 + Duration::from_secs(600), minute));
    }

    #[test]
    fn a_reconnect_rebuilds_the_links_of_a_call_and_keeps_the_rest_of_it() {
        for state in [State::Ringing, State::Connecting, State::Connected] {
            let mut call = call_of(state);
            let (started, kept) = (call.started, call.kept);
            let mut links = CallLinks { conversation: Map::new(), invitation: Map::new(), media_controller: Map::new() };
            links.invitation.insert("progress".into(), json!("https://new/call/progress/"));
            call.relink(links);
            assert_eq!(call.links.invitation["progress"], "https://new/call/progress/");
            assert!(call.kept > kept);
            assert_eq!(call.started, started);
            assert_eq!((call.state, call.since, call.muted), (state, 7, true));
            assert_eq!((call.answered, call.call_leg.as_deref()), (state == State::Connected, Some("https://leg")));
            assert!(call.media.is_none() && call.hub.is_none());
        }
    }

    #[test]
    fn an_answer_failure_names_the_stage_and_the_status_and_nothing_else() {
        let accept = other("accept 500: {\"callback\":\"https://cb.example/x\",\"blob\":\"v=0\"}");
        assert_eq!(answer_failure("accept", &accept), "answer failed: accept 500");
        let offer = other("sdp: v=0\r\no=- 1 1 IN IP4 10.0.0.1 token=abc");
        assert_eq!(answer_failure("offer", &offer), "answer failed: offer");
        assert_eq!(answer_failure("accept", &other("no acceptance link https://x")), "answer failed: accept");
        assert_eq!(answer_failure("media", &other("relay 401 secret")), "answer failed: media");
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_link_channel_waits_instead_of_spinning() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut links = Some(rx);
        tx.send(Link::Lost { reason: "closed".into(), retry_in: Duration::from_secs(1) }).expect("open");
        assert!(matches!(next_link(&mut links).await, Link::Lost { .. }));
        drop(tx);
        assert!(tokio::time::timeout(Duration::from_secs(3600), next_link(&mut links)).await.is_err());
        assert!(links.is_none());
        assert!(tokio::time::timeout(Duration::from_secs(3600), next_link(&mut links)).await.is_err());
    }

    /// Waits, in short looks and at most 3 s, until `done`.
    pub(super) async fn settled(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("not in 3 s: {what}");
    }

    #[tokio::test]
    async fn a_task_ends_with_its_owner() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(dropped.clone());
        let task = Task::spawn(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        assert!(task.running());
        drop(task);
        settled("the work was dropped", || dropped.load(Ordering::SeqCst)).await;
    }

    fn relay(fqdn: &str) -> Relay {
        Relay { fqdn: fqdn.into(), udp_host: "udp.example".into(), udp: 3478, tcp: 443, username: "user".into(), credential: "secret".into() }
    }

    /// A fetch that ends when the test sends its result, or fails when the sender is dropped.
    fn held() -> (tokio::sync::oneshot::Sender<R<Relay>>, impl Future<Output = R<Relay>> + Send + 'static) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (tx, async move { rx.await.map_err(other)? })
    }

    #[test]
    fn a_relay_fetched_while_ringing_serves_the_answer_for_two_minutes() {
        let t0 = Instant::now();
        let cached = Some((relay("turn.example"), t0));
        assert_eq!(fresh_relay(&cached, t0 + Duration::from_secs(119)).map(|r| r.fqdn), Some("turn.example".into()));
        assert!(fresh_relay(&cached, t0 + Duration::from_secs(121)).is_none());
        assert!(fresh_relay(&None, t0).is_none());
    }

    #[test]
    fn a_relay_is_fresh_only_while_younger_than_the_limit() {
        let t0 = Instant::now();
        let cached = Some((relay("turn.example"), t0));
        assert!(fresh_relay(&cached, t0).is_some());
        assert!(fresh_relay(&cached, t0 + RELAY_FRESH - Duration::from_millis(1)).is_some());
        assert!(fresh_relay(&cached, t0 + RELAY_FRESH).is_none());
        assert!(fresh_relay(&cached, t0 - Duration::from_secs(1)).is_some());
    }

    #[tokio::test]
    async fn an_answer_takes_the_cached_relay_without_fetching_and_otherwise_fetches() {
        let polled = Arc::new(AtomicBool::new(false));
        let seen = polled.clone();
        let fetch = async move {
            seen.store(true, Ordering::SeqCst);
            Ok(relay("fetched.example"))
        };
        let (r, source) = relay_or(Some(relay("cached.example")), fetch).await.expect("relay");
        assert_eq!((r.fqdn.as_str(), source), ("cached.example", RelaySource::Cached));
        assert!(!polled.load(Ordering::SeqCst));
        let (r, source) = relay_or(None, async { Ok(relay("fetched.example")) }).await.expect("relay");
        assert_eq!((r.fqdn.as_str(), source), ("fetched.example", RelaySource::Fetched));
        assert!(relay_or(None, async { Err(other("down")) }).await.is_err());
    }

    #[tokio::test]
    async fn a_prefetch_serves_its_own_ring_once_it_has_completed() {
        let (done, fetch) = held();
        let prefetch = Prefetch::start(fetch);
        tokio::task::yield_now().await;
        assert!(prefetch.fresh(Instant::now()).is_none());
        done.send(Ok(relay("ring.example"))).ok();
        settled("the relay was kept", || prefetch.fresh(Instant::now()).is_some()).await;
        assert_eq!(prefetch.fresh(Instant::now()).map(|r| r.fqdn), Some("ring.example".into()));
        assert!(prefetch.fresh(Instant::now() + RELAY_FRESH + Duration::from_secs(1)).is_none());
    }

    #[tokio::test]
    async fn a_failed_prefetch_keeps_nothing() {
        let prefetch = Prefetch::start(async { Err(other("relay 500 secret")) });
        settled("the fetch ended", || Arc::strong_count(&prefetch.slot) == 1).await;
        assert!(prefetch.slot.lock().expect("slot").is_none());
        assert!(prefetch.fresh(Instant::now()).is_none());
    }

    #[tokio::test]
    async fn a_prefetch_dropped_with_its_ring_leaves_no_late_result() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(dropped.clone());
        let (done, fetch) = held();
        let prefetch = Prefetch::start(async move {
            let _flag = flag;
            fetch.await
        });
        let slot = prefetch.slot.clone();
        tokio::task::yield_now().await;
        drop(prefetch);
        settled("the fetch was dropped", || dropped.load(Ordering::SeqCst)).await;
        assert!(done.send(Ok(relay("late.example"))).is_err());
        tokio::task::yield_now().await;
        assert!(slot.lock().expect("slot").is_none());
    }

    #[tokio::test]
    async fn a_new_ring_does_not_see_the_relay_of_an_earlier_ring() {
        let (first_done, first) = held();
        let (second_done, second) = held();
        let earlier = Prefetch::start(first);
        let later = Prefetch::start(second);
        first_done.send(Ok(relay("first.example"))).ok();
        settled("the first relay was kept", || earlier.fresh(Instant::now()).is_some()).await;
        assert!(later.fresh(Instant::now()).is_none());
        second_done.send(Ok(relay("second.example"))).ok();
        settled("the second relay was kept", || later.fresh(Instant::now()).is_some()).await;
        assert_eq!(earlier.fresh(Instant::now()).map(|r| r.fqdn), Some("first.example".into()));
        assert_eq!(later.fresh(Instant::now()).map(|r| r.fqdn), Some("second.example".into()));
    }

    /// The time of the worker's decisions: moved by the test.
    #[derive(Clone)]
    struct Clock {
        base: Instant,
        ms: Arc<AtomicU64>,
    }

    impl Clock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.ms.load(Ordering::SeqCst))
        }

        fn advance(&self, by: Duration) {
            self.ms.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }
    }

    /// A worker on fake services: a registrar, a second server that stands for the call controller (a keepalive posts to
    /// it), and the light host at the other end of the IPC channel.
    pub(super) struct Rig {
        pub(super) w: Worker,
        endpoint: Arc<Endpoint>,
        requests: mpsc::UnboundedReceiver<Request>,
        links: Option<mpsc::UnboundedReceiver<Link>>,
        links_tx: mpsc::UnboundedSender<Link>,
        inbox: mpsc::UnboundedReceiver<Value>,
        from_worker: mpsc::UnboundedReceiver<Value>,
        to_worker: crate::agent::ipc::Sender,
        registrar: Arc<LocalRegistrar>,
        controller: Arc<LocalRegistrar>,
        dir: PathBuf,
        clock: Clock,
        stop_tx: Arc<watch::Sender<bool>>,
        stop: watch::Receiver<bool>,
        _trouter: LocalTrouter,
    }

    async fn new_rig() -> Rig {
        new_rig_with(None).await
    }

    /// A rig whose endpoint sends its HTTP requests through `http` when given.
    pub(super) async fn new_rig_with(http: Option<reqwest::Client>) -> Rig {
        new_rig_as(http, None).await
    }

    /// `new_rig_with`, with the account of the endpoint named `oid` when given, so that its MRI is the one of a roster.
    pub(super) async fn new_rig_as(http: Option<reqwest::Client>, oid: Option<&str>) -> Rig {
        let (trouter, registrar, controller) = (local_trouter().await, local_registrar(200).await, local_registrar(200).await);
        let (mut e, requests, _links) = started_calm(&trouter, &registrar).await.expect("started");
        if let Some(http) = http {
            e.http = http;
        }
        if let Some(oid) = oid {
            e.account.oid = oid.to_string();
        }
        let (worker_end, host_end) = UnixStream::pair().expect("pair");
        let (out, inbox) = crate::agent::ipc::open(worker_end);
        let (to_worker, from_worker) = crate::agent::ipc::open(host_end);
        let dir = state_with("tok-1");
        let endpoint = Arc::new(e);
        let clock = Clock { base: Instant::now(), ms: Arc::new(AtomicU64::new(0)) };
        let mut w = Worker::new(endpoint.clone(), out, dir.clone(), clock.base + Duration::from_secs(3600));
        w.wait = Duration::from_millis(50);
        w.clock = Arc::new({
            let clock = clock.clone();
            move || clock.now()
        });
        let (links_tx, links) = mpsc::unbounded_channel();
        let (stop_tx, stop) = watch::channel(false);
        Rig {
            w,
            endpoint,
            requests,
            links: Some(links),
            links_tx,
            inbox,
            from_worker,
            to_worker,
            registrar: Arc::new(registrar),
            controller: Arc::new(controller),
            dir,
            clock,
            stop_tx: Arc::new(stop_tx),
            stop,
            _trouter: trouter,
        }
    }

    /// The light host and the services, as the scenario of a test sees them.
    struct Host {
        to_worker: crate::agent::ipc::Sender,
        from_worker: mpsc::UnboundedReceiver<Value>,
        log: Vec<Value>,
        links: mpsc::UnboundedSender<Link>,
        endpoint: Arc<Endpoint>,
        registrar: Arc<LocalRegistrar>,
        controller: Arc<LocalRegistrar>,
        dir: PathBuf,
        clock: Clock,
        ids: u64,
    }

    fn asks(m: &Value) -> bool {
        m.get("refreshToken").is_some()
    }

    impl Host {
        fn send(&self, v: Value) {
            self.to_worker.send(&v);
        }

        fn up(&self) {
            self.links.send(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true }).expect("open");
        }

        fn unauthorized(&self) {
            self.links.send(Link::Lost { reason: "unauthorized".into(), retry_in: Duration::from_secs(1) }).expect("open");
        }

        /// The next message of the worker that `pred` accepts, within 3 s.
        async fn message(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
            loop {
                if let Some(i) = self.log.iter().position(&pred) {
                    return self.log.remove(i);
                }
                match tokio::time::timeout(Duration::from_secs(3), self.from_worker.recv()).await {
                    Ok(Some(v)) => self.log.push(v),
                    _ => panic!("no message in 3 s: {what}"),
                }
            }
        }

        /// How many requests for a token have come since the last count.
        fn take_asks(&mut self) -> usize {
            while let Ok(v) = self.from_worker.try_recv() {
                self.log.push(v);
            }
            let before = self.log.len();
            self.log.retain(|m| !asks(m));
            before - self.log.len()
        }

        /// A command the worker answers at once (a stale answer): it did, so its loop is running.
        async fn round_trip(&mut self) {
            self.ids += 1;
            let id = json!(self.ids);
            self.send(json!({ "id": id, "op": "answer", "since": 0 }));
            let reply = self.message("the answer to a command", |m| m.get("command") == Some(&id)).await;
            assert_eq!(reply["ok"], false);
        }

        /// Two round trips: the loop went round at least once after what came before.
        async fn sync(&mut self) {
            self.round_trip().await;
            self.round_trip().await;
        }

        /// Closes the channel to the worker, as a light host that ended does.
        fn close(self) {
            drop(self.to_worker);
        }
    }

    /// Runs the loop of the rig while `scenario` plays the host; true when the loop ended by itself before the scenario
    /// did. Otherwise the loop is stopped as SIGTERM does and must end at once.
    async fn play<Fut: Future<Output = ()>>(rig: Rig, scenario: impl FnOnce(Host) -> Fut) -> (bool, Worker) {
        play_with(rig, false, scenario).await
    }

    /// `play`, and with `start` the loop is what `serve()` runs once the worker is built (`run_worker`: the readiness
    /// message, the loop, the stop) instead of the bare loop.
    async fn play_with<Fut: Future<Output = ()>>(rig: Rig, start: bool, scenario: impl FnOnce(Host) -> Fut) -> (bool, Worker) {
        let Rig {
            mut w,
            endpoint,
            mut requests,
            mut links,
            links_tx,
            mut inbox,
            from_worker,
            to_worker,
            registrar,
            controller,
            dir,
            clock,
            stop_tx,
            mut stop,
            _trouter,
        } = rig;
        let host = Host { to_worker, from_worker, log: vec![], links: links_tx, endpoint, registrar, controller, dir, clock, ids: 0 };
        let ended = {
            let every = Duration::from_millis(10);
            let mut driving: std::pin::Pin<Box<dyn Future<Output = ()> + '_>> = if start {
                Box::pin(run_worker(&mut w, &mut requests, &mut links, &mut inbox, &mut stop, every))
            } else {
                Box::pin(drive(&mut w, &mut requests, &mut links, &mut inbox, &mut stop, every))
            };
            let ended = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    _ = &mut driving => true,
                    _ = scenario(host) => false,
                }
            })
            .await
            .expect("the scenario and the loop ended in time");
            if !ended {
                stop_tx.send_replace(true);
                tokio::time::timeout(Duration::from_secs(3), &mut driving).await.expect("the loop ends on SIGTERM at once");
            }
            ended
        };
        (ended, w)
    }

    pub(super) async fn in_local<F: Future>(f: F) -> F::Output {
        LocalSet::new().run_until(f).await
    }

    fn ringing_for(mut call: Call, secs: u64) -> Call {
        call.started = Instant::now().checked_sub(Duration::from_secs(secs)).expect("uptime");
        call
    }

    #[tokio::test]
    async fn a_new_socket_registers_and_keeps_alive_without_stalling_the_loop() {
        in_local(async {
            let mut rig = new_rig().await;
            let mut call = call_of(State::Connected);
            call.call_leg = Some(rig.controller.url.clone());
            rig.w.call = Some(call);
            let (registrar, controller) = (rig.registrar.clone(), rig.controller.clone());
            let (ended, mut w) = play(rig, |mut h| async move {
                h.registrar.hold();
                h.controller.hold();
                let (r0, k0) = (h.registrar.count(), h.controller.count());
                h.up();
                settled("the registration and the keepalive sent, neither answered", || h.registrar.count() == r0 + 1 && h.controller.count() == k0 + 1).await;
                // neither is answered: the loop answers commands, reports the call and takes a second socket
                h.sync().await;
                h.message("the report of the call", |m| m["call"]["active"] == true).await;
                h.up();
                settled("the work of the new socket sent again", || h.registrar.count() == r0 + 2 && h.controller.count() == k0 + 2).await;
                h.sync().await;
            })
            .await;
            assert!(!ended);
            registrar.release();
            controller.release();
            w.stop().await;
            assert!(w.registering.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_ringing_call_expires_while_its_registration_and_keepalive_are_held() {
        in_local(async {
            let mut rig = new_rig().await;
            let mut call = ringing_for(call_of(State::Ringing), 61);
            call.call_leg = Some(rig.controller.url.clone());
            rig.w.call = Some(call);
            let (registrar, controller) = (rig.registrar.clone(), rig.controller.clone());
            let (ended, mut w) = play(rig, |mut h| async move {
                h.registrar.hold();
                h.controller.hold();
                h.up();
                h.message("the ring ended", |m| m["call"]["ended"] == true).await;
                h.sync().await;
            })
            .await;
            assert!(!ended);
            assert!(w.call.is_none());
            registrar.release();
            controller.release();
            w.stop().await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_token_is_asked_for_without_stopping_the_loop_and_again_each_minute_until_replaced() {
        in_local(async {
            let mut rig = new_rig().await;
            rig.w.wait = Duration::from_secs(3600);
            rig.w.call = Some(ringing_for(call_of(State::Ringing), 61));
            let (ended, _w) = play(rig, |mut h| async move {
                h.unauthorized();
                h.message("the request for a token", asks).await;
                // the host has not answered: a command, the ring timer and the next tick are served meanwhile
                h.sync().await;
                h.message("the ring ended", |m| m["call"]["ended"] == true).await;
                assert_eq!(h.take_asks(), 0, "one request is on its way");
                // the host answers with the token the worker had
                h.send(json!({ "tokenUpdated": true }));
                h.sync().await;
                assert_eq!((h.take_asks(), h.endpoint.token().as_str()), (0, "tok-1"));
                h.clock.advance(Duration::from_secs(59));
                h.sync().await;
                assert_eq!(h.take_asks(), 0, "not within the minute");
                h.clock.advance(Duration::from_secs(1));
                h.message("the second request", asks).await;
                h.send(json!({ "tokenUpdated": true }));
                h.sync().await;
                h.clock.advance(Duration::from_secs(60));
                h.message("the third request", asks).await;
                // the host answers with another token
                grant(&h.dir, "tok-2");
                h.send(json!({ "tokenUpdated": true }));
                settled("the new token in use", || h.endpoint.token() == "tok-2").await;
                h.clock.advance(Duration::from_secs(600));
                h.sync().await;
                assert_eq!(h.take_asks(), 0, "a replaced token is not asked for again");
            })
            .await;
            assert!(!ended);
        })
        .await;
    }

    #[tokio::test]
    async fn a_host_that_stays_silent_is_asked_again_a_minute_after_the_first_request() {
        in_local(async {
            let mut rig = new_rig().await;
            rig.w.wait = Duration::from_millis(50);
            let (ended, _w) = play(rig, |mut h| async move {
                h.unauthorized();
                h.message("the request for a token", asks).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                h.clock.advance(Duration::from_secs(59));
                h.sync().await;
                assert_eq!(h.take_asks(), 0, "not within the minute");
                h.clock.advance(Duration::from_secs(1));
                h.message("the second request", asks).await;
                grant(&h.dir, "tok-2");
                h.send(json!({ "tokenUpdated": true }));
                settled("the new token in use", || h.endpoint.token() == "tok-2").await;
            })
            .await;
            assert!(!ended);
        })
        .await;
    }
    #[tokio::test]
    async fn a_token_near_its_end_is_asked_for_without_stopping_the_loop() {
        in_local(async {
            let mut rig = new_rig().await;
            rig.w.token_expiry = rig.clock.base + Duration::from_secs(200);
            rig.w.wait = Duration::from_secs(3600);
            let (ended, _w) = play(rig, |mut h| async move {
                h.message("the request for a token", asks).await;
                h.sync().await;
                grant(&h.dir, "tok-2");
                h.send(json!({ "tokenUpdated": true }));
                settled("the new token in use", || h.endpoint.token() == "tok-2").await;
                h.sync().await;
                assert_eq!(h.take_asks(), 0);
            })
            .await;
            assert!(!ended);
        })
        .await;
    }

    #[tokio::test]
    async fn an_ended_token_ends_the_worker_only_after_the_host_had_its_time_to_answer() {
        in_local(async {
            let mut rig = new_rig().await;
            rig.w.token_expiry = rig.clock.base;
            let (ended, _w) = play(rig, |mut h| async move {
                h.message("the request for a token", asks).await;
                std::future::pending::<()>().await;
            })
            .await;
            assert!(ended);

            let mut rig = new_rig().await;
            rig.w.token_expiry = rig.clock.base;
            let (ended, _w) = play(rig, |mut h| async move {
                h.message("the request for a token", asks).await;
                grant(&h.dir, "tok-2");
                h.send(json!({ "tokenUpdated": true }));
                settled("the new token in use", || h.endpoint.token() == "tok-2").await;
                h.sync().await;
            })
            .await;
            assert!(!ended);
        })
        .await;
    }

    #[tokio::test]
    async fn the_end_of_the_inbox_ends_the_loop_while_the_registration_is_held() {
        in_local(async {
            let rig = new_rig().await;
            let registrar = rig.registrar.clone();
            let (ended, mut w) = play(rig, |h| async move {
                h.registrar.hold();
                let r0 = h.registrar.count();
                h.up();
                settled("the registration sent", || h.registrar.count() == r0 + 1).await;
                h.close();
                std::future::pending::<()>().await;
            })
            .await;
            assert!(ended);
            registrar.release();
            w.stop().await;
        })
        .await;
    }

    /// The reports in a state directory, by name.
    fn written(dir: &Path) -> Vec<Value> {
        let Ok(entries) = std::fs::read_dir(dir.join("call-reports")) else { return vec![] };
        let mut files: Vec<PathBuf> = entries.map(|e| e.expect("entry").path()).collect();
        files.sort();
        files.iter().map(|f| serde_json::from_slice(&std::fs::read(f).expect("report")).expect("json")).collect()
    }

    fn step_names(v: &Value) -> Vec<String> {
        v["steps"].as_array().expect("steps").iter().map(|s| s[1].as_str().expect("name").to_string()).collect()
    }

    struct Flag(Arc<AtomicBool>);

    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_failure_is_a_known_stage_with_a_numeric_status_and_otherwise_error() {
        let known = [
            ("accept 500: {\"callback\":\"https://cb.example/x\",\"blob\":\"v=0\"}", "accept 500"),
            ("attach 404: gone elsewhere", "attach 404"),
            ("ringing 503", "ringing 503"),
            ("decline 500", "decline 500"),
            ("relay token 401", "relay token 401"),
            ("ECS relay config 500", "ECS relay config 500"),
            ("call create 403: forbidden words", "call create 403"),
            ("registrar 502", "registrar 502"),
            ("registrar unreachable", "registrar unreachable"),
            ("webrtc: ice failed https://x/?token=abc", "webrtc"),
            ("no TURN relay in ECS", "no TURN relay in ECS"),
            ("no attach link", "missing link"),
            ("accept 5000: too many digits", "accept"),
            ("accept 5x", "accept"),
            ("accept", "accept"),
        ];
        for (text, kind) in known {
            assert_eq!(safe(&other(text)), kind, "{text}");
        }
        let opaque = [
            "unauthorized",
            "secretvalue",
            "connection refused by peer",
            "error sending request for url (https://x/y?token=abc)",
            "trouter: error: io secret",
            "attached 500",
            "acceptable 500",
            "accept-bearer 500",
            "Bearer abc.def",
            "no https://x/y?token=abc link",
            "no secret value",
            "",
        ];
        let long = "a".repeat(300);
        for text in opaque.into_iter().chain([long.as_str()]) {
            let kind = safe(&other(text));
            assert_eq!(kind, "error", "{text}");
        }
        assert_eq!(safe(&Fail::Status { status: 503, what: "https://x/y?token=abc".into() }), "http 503");
        assert_eq!(safe(&Fail::SignedOut("secret".into())), "signed out");
        assert_eq!(safe(&Fail::NeedsSignIn("secret".into())), "needs sign in");
    }

    #[test]
    fn a_trouter_loss_is_one_of_four_words() {
        for known in ["closed", "silent", "unauthorized"] {
            assert_eq!(lost_reason(known), known);
        }
        assert_eq!(lost_reason("error: io ConnectionReset wss://x/?token=abc"), "error");
    }

    #[tokio::test]
    async fn an_answer_takes_the_slot_of_its_ring_and_a_pending_fetch_ends_with_it() {
        let (done, fetch) = held();
        let mut call = call_of(State::Ringing);
        call.prefetch = Some(Prefetch::start(fetch));
        done.send(Ok(relay("ring.example"))).ok();
        settled("the relay was kept", || call.prefetch.as_ref().is_some_and(|p| p.fresh(Instant::now()).is_some())).await;
        assert_eq!(call.take_relay(Instant::now()).map(|r| r.fqdn), Some("ring.example".into()));
        assert!(call.prefetch.is_none());
        assert!(call.take_relay(Instant::now()).is_none());

        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(dropped.clone());
        let (late, fetch) = held();
        let mut call = call_of(State::Ringing);
        call.prefetch = Some(Prefetch::start(async move {
            let _flag = flag;
            fetch.await
        }));
        tokio::task::yield_now().await;
        assert!(call.take_relay(Instant::now()).is_none());
        assert!(call.prefetch.is_none());
        settled("the pending fetch was dropped", || dropped.load(Ordering::SeqCst)).await;
        assert!(late.send(Ok(relay("late.example"))).is_err());

        let (done, fetch) = held();
        let mut call = call_of(State::Ringing);
        call.prefetch = Some(Prefetch::start(fetch));
        done.send(Ok(relay("old.example"))).ok();
        settled("the relay was kept", || call.prefetch.as_ref().is_some_and(|p| p.fresh(Instant::now()).is_some())).await;
        assert!(call.take_relay(Instant::now() + RELAY_FRESH + Duration::from_secs(1)).is_none());
        assert!(call.prefetch.is_none());
    }

    #[tokio::test]
    async fn a_ring_that_expires_is_reported_once_with_its_steps_and_the_link_events() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            let mut call = call_of(State::Ringing);
            call.call_leg = Some(rig.controller.url.clone());
            rig.w.call = Some(call);
            rig.w.on_link(Link::Lost { reason: "error: io secret-detail".into(), retry_in: Duration::from_secs(1) });
            rig.w.on_link(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true });
            rig.w.on_link(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true });
            rig.w.call.as_mut().expect("call").started = Instant::now().checked_sub(Duration::from_secs(61)).expect("uptime");
            rig.w.tick().await;
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            let v = &all[0];
            assert_eq!(step_names(v), ["trouter-lost", "trouter-up", "keepalive", "trouter-up", "keepalive", "end"]);
            let detail = |i: usize| v["steps"][i][2].as_str().expect("detail").to_string();
            assert_eq!([detail(0), detail(1), detail(2), detail(3), detail(5)], ["error", "surl changed", "reconnect", "same surl", "ring expired"]);
            assert_eq!((v["trouterLost"].clone(), v["end"].clone(), v["answered"].clone()), (json!(1), json!("ring expired"), json!(false)));
            assert_eq!((v["since"].clone(), v["direction"].clone(), v["peer"].clone()), (json!(7), json!("in"), json!("8:orgid:caller")));
            assert_eq!(v["media"], Value::Null);
            assert!(!v.to_string().contains("secret-detail"));
            rig.w.stop().await;
            assert_eq!(written(&dir).len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_answer_ends_the_call_locally_and_the_report_has_the_relay_and_a_safe_reason() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            rig.w.call = Some(call_of(State::Ringing));
            let call = rig.w.call.as_mut().expect("call");
            call.note_relay(None);
            call.note_relay(Some(RelaySource::Fetched));
            let err = other("accept 500: {\"callback\":\"https://cb.example/x\",\"blob\":\"v=0 token=abc\"}");
            let reply = rig.w.answer_failed(None, None, "accept", &err, true).await;
            assert_eq!(crate::agent::text_of(&reply), "answer failed: accept 500");
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Ended));
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            let v = &all[0];
            assert_eq!(step_names(v), ["relay", "answer", "end"]);
            assert_eq!(v["steps"][0][2], "fetched");
            assert_eq!((v["end"].clone(), v["answered"].clone()), (json!("answer failed: accept 500"), json!(false)));
            let text = v.to_string();
            assert!(!text.contains("https") && !text.contains("token") && !text.contains("v=0"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_call_that_ends_in_the_loop_is_reported_once_and_a_later_stop_adds_nothing() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            rig.w.call = Some(ringing_for(call_of(State::Ringing), 61));
            let (ended, mut w) = play(rig, |mut h| async move {
                h.message("the ring ended", |m| m["call"]["ended"] == true).await;
                h.sync().await;
            })
            .await;
            assert!(!ended);
            assert!(w.call.is_none());
            w.stop().await;
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            assert_eq!(all[0]["end"], "ring expired");
        })
        .await;
    }

    #[tokio::test]
    async fn a_stop_during_a_call_reports_it_once_and_keeps_the_reason_it_already_had() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            rig.w.call = Some(call_of(State::Connected));
            let (ended, mut w) = play(rig, |mut h| async move {
                h.message("the call", |m| m["call"]["active"] == true).await;
            })
            .await;
            assert!(!ended);
            assert!(written(&dir).is_empty());
            w.stop().await;
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            assert_eq!((all[0]["end"].clone(), all[0]["answered"].clone()), (json!("worker stopped"), json!(true)));
            assert_eq!(step_names(&all[0]), ["end"]);

            let rig = new_rig().await;
            let dir = rig.dir.clone();
            let mut w = rig.w;
            let mut call = call_of(State::Connected);
            call.end("remote end");
            w.call = Some(call);
            w.stop().await;
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            assert_eq!(all[0]["end"], "remote end");
            assert_eq!(step_names(&all[0]), ["end"]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_worker_report_read_back_after_the_call_with_the_oldest_reports_pruned() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            let reports = dir.join("call-reports");
            std::fs::create_dir_all(&reports).expect("dir");
            for n in 0..30u64 {
                std::fs::write(reports.join(format!("{}-in.json", 1_000 + n)), b"{}").expect("old report");
            }
            std::fs::write(reports.join("notes.json"), b"keep").expect("foreign file");
            let mut call = ringing_for(call_of(State::Ringing), 61);
            call.report = Report::new(1_700_000_000_000, "in", "8:orgid:0a1b2c3d-0000-4000-8000-123456789abc", true, false);
            for (step, detail) in [("ring", ""), ("attached", ""), ("ringing-sent", "ok")] {
                call.report.step(step, detail);
            }
            call.note_relay(Some(RelaySource::Cached));
            rig.w.call = Some(call);
            rig.w.on_link(Link::Lost { reason: "closed".into(), retry_in: Duration::from_secs(1) });
            rig.w.tick().await;
            let path = reports.join("1700000000000-in.json");
            let entries = std::fs::read_dir(&reports).expect("dir");
            let mut left: Vec<String> = entries.map(|e| e.expect("entry").file_name().into_string().expect("name")).collect();
            left.sort();
            assert_eq!(left.len(), 31);
            assert!(left.contains(&"notes.json".to_string()));
            assert!(!left.contains(&"1000-in.json".to_string()));
            assert!(left.contains(&"1001-in.json".to_string()));
            let v: Value = serde_json::from_slice(&std::fs::read(&path).expect("report")).expect("json");
            assert_eq!((v["group"].clone(), v["trouterLost"].clone(), v["end"].clone()), (json!(true), json!(1), json!("ring expired")));
        })
        .await;
    }

    #[tokio::test]
    async fn an_incoming_call_that_fails_to_attach_is_reported_once_by_the_ring_itself() {
        let refused = json!({ "attach": "https://127.0.0.1:1/attach" }).as_object().cloned().expect("links");
        for (links, detail) in [(Map::new(), "failed: missing link"), (refused, "failed: error")] {
            in_local(async {
                let mut rig = new_rig().await;
                let dir = rig.dir.clone();
                let mut inc = incoming("call-1", "p-1");
                inc.group = true;
                inc.video = true;
                inc.links = links;
                rig.w.ring(inc).await;
                assert!(rig.w.call.is_none());
                let all = written(&dir);
                assert_eq!(all.len(), 1);
                let v = &all[0];
                assert_eq!(
                    (v["direction"].clone(), v["peer"].clone(), v["group"].clone(), v["video"].clone()),
                    (json!("in"), json!("8:orgid:caller"), json!(true), json!(true))
                );
                assert_eq!((v["answered"].clone(), v["end"].clone(), v["media"].clone()), (json!(false), json!("attach failed"), Value::Null));
                assert_eq!(step_names(v), ["ring", "attached", "end"]);
                assert_eq!(v["steps"][1][2], detail);
                let since = v["since"].as_i64().expect("since");
                assert!(dir.join("call-reports").join(format!("{since}-in.json")).is_file());
                rig.w.tick().await;
                rig.w.stop().await;
                assert_eq!(written(&dir).len(), 1);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_outgoing_call_that_fails_before_it_exists_is_reported_once_by_the_command() {
        in_local(async {
            let dead = reqwest::Client::builder().proxy(reqwest::Proxy::all("http://127.0.0.1:1").expect("proxy")).build().expect("client");
            let mut rig = new_rig_with(Some(dead)).await;
            let dir = rig.dir.clone();
            let peer = "8:orgid:0a1b2c3d-0000-4000-8000-123456789abc";
            let command = json!({ "op": "call", "peer": peer, "name": "Someone" });
            let failed = rig.w.command(command.as_object().expect("command")).await;
            assert!(failed.is_err());
            assert!(rig.w.call.is_none());
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            let v = &all[0];
            assert_eq!(
                (v["direction"].clone(), v["peer"].clone(), v["group"].clone(), v["video"].clone()),
                (json!("out"), json!(peer), json!(false), json!(false))
            );
            assert_eq!((v["answered"].clone(), v["end"].clone(), v["media"].clone()), (json!(false), json!("call failed: error"), Value::Null));
            assert_eq!(step_names(v), ["end"]);
            assert!(!v.to_string().contains("https") && !v.to_string().contains("microsoft"));
            rig.w.tick().await;
            rig.w.stop().await;
            assert_eq!(written(&dir).len(), 1);
        })
        .await;
    }

    /// A push of `evt` for `call`, as Trouter delivers it, whose attach link is `attach`.
    fn push(evt: i64, call: &str, attach: &str) -> Value {
        use base64::Engine;
        let payload = json!({
            "callNotification": { "from": { "id": "8:orgid:caller", "displayName": "Caller" }, "to": { "participantId": "p-1" }, "links": { "attach": attach } },
            "conversationInvitation": { "conversationController": "https://127.0.0.1:1/join" },
            "debugContent": { "callId": call },
        });
        json!({ "evt": evt, "gp": base64::engine::general_purpose::STANDARD.encode(payload.to_string()) })
    }

    /// The request `id` of the first socket of a rig that carries `body`.
    pub(super) fn request(id: u64, body: &Value) -> Request {
        Request::arriving(id, 1, "/v4/f/x/call/progress/", &body.to_string())
    }

    /// Whether the local Trouter has received the answer of request `id` with status 200.
    fn answered(rig: &Rig, id: u64) -> bool {
        let frames = rig._trouter.frames.lock().expect("frames");
        frames.iter().any(|f| f.starts_with("3:::") && f.contains(&format!("\"id\":{id},")) && f.contains("\"status\":200"))
    }

    #[tokio::test]
    async fn a_call_event_that_does_not_ring_is_named_by_its_number_and_a_fixed_cause() {
        in_local(async {
            let mut rig = new_rig().await;
            let now = Instant::now();
            let hostile = "https://evil.example/join?token=abc";
            let line = |p: Push| match p {
                Push::Unreadable(l) | Push::Skipped(l) => l,
                Push::Ring(_) => "ring".to_string(),
                Push::Other => "other".to_string(),
            };
            let mut lines = vec![];
            for (body, expected) in [
                (json!({ "evt": 107, "gp": hostile }), "calling: push 107 not rung: payload is not base64"),
                (json!({ "evt": 109, "cp": hostile }), "calling: push 109 not rung: payload is not base64"),
                (json!({ "evt": 109 }), "calling: push 109 not rung: no call payload"),
                (json!({ "evt": 115, "gp": hostile }), "other"),
            ] {
                let got = line(rig.w.judge(&body, now));
                assert_eq!(got, expected);
                lines.push(got);
            }
            assert!(rig.w.seen.is_empty());
            assert_eq!(line(rig.w.judge(&push(109, "call-1", "https://x/attach"), now)), "ring");
            lines.push(line(rig.w.judge(&push(109, "call-1", "https://x/attach"), now + Duration::from_secs(1))));
            assert_eq!(lines[4], "calling: push 109 not rung: repeat");
            rig.w.call = Some(call_of(State::Ringing));
            lines.push(line(rig.w.judge(&push(107, "call-2", "https://x/attach"), now + Duration::from_secs(2))));
            assert_eq!(lines[5], "calling: push 107 not rung: busy");
            assert_eq!(rig.w.seen.len(), 1, "a push that found the worker busy is not entered");
            assert!(lines.iter().all(|l| !l.contains("evil") && !l.contains("token") && !l.contains("call-")));
        })
        .await;
    }

    #[tokio::test]
    async fn a_push_that_does_not_ring_is_still_acknowledged_and_starts_nothing() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            rig.w.on_request(request(7, &json!({ "evt": 107, "gp": "https://evil.example/?token=abc" }))).await;
            settled("the answer to the unreadable push", || answered(&rig, 7)).await;
            assert!(rig.w.call.is_none() && rig.w.seen.is_empty());
            rig.w.call = Some(call_of(State::Connected));
            rig.w.on_request(request(8, &push(107, "call-2", "https://127.0.0.1:1/attach"))).await;
            settled("the answer to the push of a busy worker", || answered(&rig, 8)).await;
            let call = rig.w.call.as_ref().expect("the call goes on");
            assert_eq!((call.since, call.state), (7, State::Connected));
            assert!(rig.w.seen.is_empty());
            assert!(written(&dir).is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn a_delivery_whose_attach_failed_may_be_tried_again_and_a_push_that_rang_may_not() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            let body = push(107, "call-1", "https://127.0.0.1:1/attach");
            rig.w.on_request(request(7, &body)).await;
            assert!(rig.w.call.is_none() && rig.w.seen.is_empty());
            assert_eq!(written(&dir).len(), 1);
            // another millisecond, so the second attempt has a report file of its own
            tokio::time::sleep(Duration::from_millis(5)).await;
            rig.w.on_request(request(8, &body)).await;
            assert!(rig.w.call.is_none() && rig.w.seen.is_empty());
            assert_eq!(written(&dir).len(), 2, "the second delivery was attached to as well");
            settled("both deliveries answered", || answered(&rig, 7) && answered(&rig, 8)).await;
            // a push that rang stays entered, also after its call ended
            assert!(matches!(rig.w.judge(&body, Instant::now()), Push::Ring(_)));
            rig.w.call = Some(call_of(State::Ringing));
            rig.w.call.as_mut().expect("call").end("remote end");
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            assert!(matches!(rig.w.judge(&body, Instant::now()), Push::Skipped(line) if line.ends_with("repeat")));
            assert_eq!(rig.w.seen.len(), 1);
        })
        .await;
    }

    #[test]
    fn a_lost_connection_with_a_refused_token_does_not_promise_the_next_try() {
        let secs = Duration::from_secs(4);
        assert_eq!(lost_line("closed", secs), "calling: trouter lost (closed), next try in 4 s");
        assert_eq!(lost_line("error", secs), "calling: trouter lost (error), next try in 4 s");
        assert_eq!(lost_line("unauthorized", secs), "calling: trouter lost (unauthorized), next try in 4 s at the earliest, once the Skype token is replaced");
    }

    #[tokio::test]
    async fn a_keepalive_reports_what_each_leg_came_to_and_a_ringing_call_is_no_exception() {
        in_local(async {
            let failing = local_registrar(500).await;
            let cases = [
                (State::Connected, "failing", true, "leg 500, conversation transport"),
                (State::Connected, "answering", false, "leg 200, conversation absent"),
                (State::Ringing, "none", false, "leg absent, conversation absent"),
                (State::Ringing, "none", true, "leg absent, conversation transport"),
            ];
            for (state, leg, notify, expected) in cases {
                let mut rig = new_rig().await;
                let dir = rig.dir.clone();
                let mut links = Map::new();
                if notify {
                    links.insert("notificationLinks".into(), json!("https://127.0.0.1:1/notify"));
                }
                let mut call = call_of(state);
                call.call_leg = match leg {
                    "failing" => Some(failing.url.clone()),
                    "answering" => Some(rig.controller.url.clone()),
                    _ => None,
                };
                call.side = Side::Outgoing { conv: Conversation::joined("chain", "p-1", links) };
                rig.w.call = Some(call);
                rig.w.on_link(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true });
                settled("the keepalive completed", || rig.w.call.as_ref().is_some_and(|c| c.outcomes.lock().is_ok_and(|o| o.len() == 1))).await;
                rig.w.tick().await;
                rig.w.call.as_mut().expect("call").end("remote end");
                rig.w.tick().await;
                let all = written(&dir);
                assert_eq!(all.len(), 1);
                assert_eq!(step_names(&all[0]), ["trouter-up", "keepalive", "keepalive-result", "end"], "{expected}");
                assert_eq!(all[0]["steps"][2][2], expected);
                assert!(!all[0].to_string().contains("127.0.0.1"));
            }
        })
        .await;
    }

    /// An incoming call that rings, whose attach answer and whose push carry the offers given.
    fn ringing_in(attach_offer: Option<&str>, push_offer: &str) -> Call {
        let mut call = call_of(State::Ringing);
        let mut inc = incoming("call-1", "p-1");
        inc.offer = push_offer.into();
        inc.media_leg = "push-leg".into();
        let attached = Attached {
            call: Map::new(),
            conversation: Conversation::joined("call-1", "p-1", Map::new()),
            offer: attach_offer.map(String::from),
            media_leg: None,
        };
        call.side = Side::Incoming { inc: Box::new(inc), attached: Box::new(attached) };
        call
    }

    fn answer_op(since: i64) -> Map<String, Value> {
        json!({ "id": 1, "op": "answer", "since": since }).as_object().cloned().expect("command")
    }

    /// The next message of the worker to the light host.
    async fn reply(rig: &mut Rig) -> Value {
        tokio::time::timeout(Duration::from_secs(3), rig.from_worker.recv()).await.expect("a reply in time").expect("channel")
    }

    #[tokio::test]
    async fn the_answer_command_refuses_a_call_it_cannot_answer_and_leaves_it_as_it_was() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            let mut call = ringing_in(None, "");
            let (_late, fetch) = held();
            call.prefetch = Some(Prefetch::start(fetch));
            rig.w.call = Some(call);
            rig.w.run(&answer_op(7)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": false, "error": "no offer to answer" }));
            let call = rig.w.call.as_mut().expect("call");
            assert_eq!(call.state, State::Ringing);
            assert!(call.prefetch.is_some() && call.media.is_none() && call.hub.is_none());
            rig.w.run(&answer_op(8)).await;
            assert_eq!(reply(&mut rig).await["error"], "stale call");
            rig.w.call.as_mut().expect("call").state = State::Connected;
            rig.w.run(&answer_op(7)).await;
            assert_eq!(reply(&mut rig).await["error"], "call not ringing");
            rig.w.call = Some(call_of(State::Ringing));
            rig.w.run(&answer_op(7)).await;
            assert_eq!(reply(&mut rig).await["error"], "not an incoming call");
            rig.w.call = Some(ringing_in(None, ""));
            rig.w.stop().await;
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            assert_eq!(step_names(&all[0]), ["end"]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_media_failure_keeps_the_call_ringing_frees_its_prefetch_and_the_expiry_is_reported() {
        in_local(async {
            let dead = reqwest::Client::builder().proxy(reqwest::Proxy::all("http://127.0.0.1:1").expect("proxy")).build().expect("client");
            let mut rig = new_rig_with(Some(dead)).await;
            let dir = rig.dir.clone();
            let dropped = Arc::new(AtomicBool::new(false));
            let flag = Flag(dropped.clone());
            let (_late, fetch) = held();
            let mut call = ringing_in(Some("v=0\r\n"), "");
            call.prefetch = Some(Prefetch::start(async move {
                let _flag = flag;
                fetch.await
            }));
            rig.w.call = Some(call);
            tokio::task::yield_now().await;
            rig.w.run(&answer_op(7)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": false, "error": "answer failed: media" }));
            let call = rig.w.call.as_mut().expect("call");
            assert_eq!(call.state, State::Ringing);
            assert!(call.prefetch.is_none() && call.media.is_none() && call.hub.is_none());
            settled("the pending fetch was dropped", || dropped.load(Ordering::SeqCst)).await;
            call.started = Instant::now().checked_sub(Duration::from_secs(61)).expect("uptime");
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            let v = &all[0];
            assert_eq!(step_names(v), ["answer", "answer", "end"]);
            let details: Vec<&str> = v["steps"].as_array().expect("steps").iter().map(|s| s[2].as_str().expect("detail")).collect();
            assert_eq!(details, ["requested", "answer failed: media", "ring expired"]);
            assert_eq!((v["end"].clone(), v["answered"].clone(), v["media"].clone()), (json!("ring expired"), json!(false), Value::Null));
        })
        .await;
    }

    #[tokio::test]
    async fn an_answer_from_the_offer_of_the_attach_that_fails_after_the_relay_was_chosen_ends_the_call_locally() {
        in_local(async {
            let mut rig = new_rig().await;
            let dir = rig.dir.clone();
            let mut call = ringing_in(Some("not an sdp"), "");
            call.prefetch = Some(Prefetch::start(async { Ok(relay("turn.example")) }));
            settled("the relay was kept", || call.prefetch.as_ref().is_some_and(|p| p.fresh(Instant::now()).is_some())).await;
            rig.w.call = Some(call);
            rig.w.run(&answer_op(7)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": false, "error": "answer failed: offer" }));
            let call = rig.w.call.as_ref().expect("call");
            assert!(call.state == State::Ended && call.prefetch.is_none() && call.media.is_none() && call.hub.is_none());
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let all = written(&dir);
            assert_eq!(all.len(), 1);
            let v = &all[0];
            assert_eq!(step_names(v), ["answer", "relay", "answer", "end"]);
            let details: Vec<&str> = v["steps"].as_array().expect("steps").iter().map(|s| s[2].as_str().expect("detail")).collect();
            assert_eq!(details, ["requested", "cached", "answer failed: offer", "answer failed: offer"]);
            assert_eq!((v["end"].clone(), v["answered"].clone(), v["media"].clone()), (json!("answer failed: offer"), json!(false), Value::Null));
            assert!(!v.to_string().contains("not an sdp"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_report_that_cannot_be_written_does_not_stop_the_worker() {
        in_local(async {
            let mut rig = new_rig().await;
            let file = rig.dir.join("not-a-directory");
            std::fs::write(&file, b"x").expect("file");
            rig.w.state_dir = file;
            let mut call = call_of(State::Connected);
            call.end("remote end");
            rig.w.call = Some(call);
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            rig.w.stop().await;
        })
        .await;
    }

    /// A loopback stand-in for the call controller: it records the JSON body of each POST to `/<kind>/` and answers it with
    /// the status set for that kind (200 by default) and the body set for it (none by default), once the kind is no longer
    /// held.
    pub(super) struct LocalCallService {
        base: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        status: Arc<Mutex<HashMap<String, u16>>>,
        replies: Arc<Mutex<HashMap<String, String>>>,
        held: Arc<watch::Sender<HashSet<String>>>,
    }

    impl LocalCallService {
        pub(super) async fn start() -> LocalCallService {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let base = format!("http://{}", listener.local_addr().expect("addr"));
            let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
            let status: Arc<Mutex<HashMap<String, u16>>> = Arc::default();
            let replies: Arc<Mutex<HashMap<String, String>>> = Arc::default();
            let held = Arc::new(watch::channel(HashSet::<String>::new()).0);
            let (sn, st, rp, hd) = (seen.clone(), status.clone(), replies.clone(), held.clone());
            tokio::spawn(async move {
                while let Ok((mut tcp, _)) = listener.accept().await {
                    let (sn, st, rp, hd) = (sn.clone(), st.clone(), rp.clone(), hd.clone());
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
                        let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                        let kind = path.trim_matches('/').split('/').next().unwrap_or("").to_string();
                        let body = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
                        sn.lock().expect("seen").push((kind.clone(), body));
                        let _ = hd.subscribe().wait_for(|held| !held.contains(&kind)).await;
                        let code = st.lock().expect("status").get(&kind).copied().unwrap_or(200);
                        let text = rp.lock().expect("replies").get(&kind).cloned().unwrap_or_default();
                        let _ = tcp.write_all(format!("HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes()).await;
                    });
                }
            });
            LocalCallService { base, seen, status, replies, held }
        }

        /// The link of `kind` ("mediaAnswer", "rejection", "leave"...) on this service.
        pub(super) fn link(&self, kind: &str) -> String {
            format!("{}/{kind}/", self.base)
        }

        /// The bodies posted to the link of `kind`, in order.
        pub(super) fn posts(&self, kind: &str) -> Vec<Value> {
            self.seen.lock().expect("seen").iter().filter(|(k, _)| k == kind).map(|(_, b)| b.clone()).collect()
        }

        /// The tag of the acknowledgement link inside the body of the `n`-th answer.
        pub(super) fn ack_tag(&self, n: usize) -> String {
            let posts = self.posts("mediaAnswer");
            let link = posts[n]["mediaAnswer"]["links"]["mediaAcknowledgement"].as_str().expect("an acknowledgement link in the answer");
            callback_tag(link).expect("a tag in the acknowledgement link")
        }

        /// The status the next replies to POSTs of `kind` carry.
        fn set_status(&self, kind: &str, code: u16) {
            self.status.lock().expect("status").insert(kind.into(), code);
        }

        /// The JSON body the replies to POSTs of `kind` carry.
        pub(super) fn set_reply(&self, kind: &str, body: &Value) {
            self.replies.lock().expect("replies").insert(kind.into(), body.to_string());
        }

        /// POSTs of `kind` are received and recorded but not answered until `release`.
        pub(super) fn hold(&self, kind: &str) {
            self.held.send_modify(|h| {
                h.insert(kind.into());
            });
        }

        pub(super) fn release(&self, kind: &str) {
            self.held.send_modify(|h| {
                h.remove(kind);
            });
        }
    }

    /// The `{command, ok}` answer the worker sent to the light host for command `id`; messages sent before it are skipped, so
    /// commands are asked for in the order they ran. None when it did not come in 3 s.
    pub(super) async fn sent_to(rig: &mut Rig, id: u64) -> Option<Value> {
        let answer = async {
            while let Some(m) = rig.from_worker.recv().await {
                if m["command"] == json!(id) {
                    return Some(m);
                }
            }
            None
        };
        tokio::time::timeout(Duration::from_secs(3), answer).await.unwrap_or(None)
    }

    /// The status the worker answered the Trouter request `id` with; None when no answer went out in 3 s.
    pub(super) async fn trouter_status(rig: &Rig, id: u64) -> Option<u16> {
        for _ in 0..600 {
            let status = rig._trouter.frames.lock().expect("frames").iter().find_map(|f| {
                let v: Value = serde_json::from_str(f.strip_prefix("3:::")?).ok()?;
                (v["id"].as_u64() == Some(id)).then(|| v["status"].as_u64().map(|s| s as u16)).flatten()
            });
            if status.is_some() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        None
    }

    fn next_id() -> u64 {
        static N: AtomicU64 = AtomicU64::new(100);
        N.fetch_add(1, Ordering::Relaxed)
    }

    /// A synthetic offer of the dialect: one audio line with `direction`, and a live receive-only video line when asked.
    fn offer_ngc(direction: &str, video: bool) -> String {
        let group = if video { " video_1" } else { "" };
        let mut o = format!(
            "v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=session\r\nc=IN IP4 192.0.2.1\r\nt=0 0\r\na=group:BUNDLE audio_0{group}\r\nm=audio 3480 RTP/SAVP 102\r\na=mid:audio_0\r\na={direction}\r\na=rtpmap:102 opus/48000/2\r\n"
        );
        if video {
            o.push_str("m=video 3480 RTP/SAVP 100\r\na=mid:video_1\r\na=recvonly\r\n");
        }
        o
    }

    /// The answer to `offer_ngc(_, video)` in the shape of `to_ngc_answer`: the audio live, every other line declined.
    fn answer_ngc(video: bool) -> String {
        let mut a = String::from("v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=-\r\nt=0 0\r\nm=audio 9 RTP/SAVP 102\r\na=mid:audio_0\r\na=sendrecv\r\n");
        if video {
            a.push_str("m=video 0 RTP/SAVP 100\r\na=mid:video_1\r\n");
        }
        a
    }

    /// The mediaRenegotiation callback of the first socket carrying `offer_ngc`, with its reply links on `svc`.
    pub(super) fn renegotiation_request_for(svc: &LocalCallService, offer_ngc: &str, escalation: bool) -> Request {
        let body = json!({ "mediaRenegotiation": {
            "mediaContent": { "blob": offer_ngc, "newOffer": escalation, "isTwoPartyToMultiPartyEscalation": escalation },
            "links": { "mediaAnswer": svc.link("mediaAnswer"), "rejection": svc.link("rejection") },
        }});
        Request::arriving(next_id(), 1, "https://s/callAgent/c/ab12cd34/call/mediaRenegotiation/", &body.to_string())
    }

    /// The same callback without a `mediaAnswer` link.
    fn renegotiation_request_without_answer_link(svc: &LocalCallService, escalation: bool) -> Request {
        let body = json!({ "mediaRenegotiation": {
            "mediaContent": { "blob": offer_ngc("sendrecv", true), "newOffer": escalation, "isTwoPartyToMultiPartyEscalation": escalation },
            "links": { "rejection": svc.link("rejection") },
        }});
        Request::arriving(next_id(), 1, "https://s/callAgent/c/ab12cd34/call/mediaRenegotiation/", &body.to_string())
    }

    pub(super) fn renegotiation_request(svc: &LocalCallService, direction: &str, video: bool, escalation: bool) -> Request {
        renegotiation_request_for(svc, &offer_ngc(direction, video), escalation)
    }

    /// The mediaAcknowledgement callback on the link whose tag is `tag`.
    pub(super) fn acknowledgement_request(tag: &str) -> Request {
        Request::arriving(next_id(), 1, &format!("https://s/callAgent/c/{tag}/call/mediaAcknowledgement/"), "{}")
    }

    /// The retargetCompletion callback with `retargetCompleted.code`.
    pub(super) fn retarget_request(code: i64) -> Request {
        let body = json!({ "retargetCompleted": { "code": code } });
        Request::arriving(next_id(), 1, "https://s/callAgent/c/ab12cd34/call/retargetCompletion/", &body.to_string())
    }

    /// (code, subCode) of every body posted to the rejection link.
    fn rejection_codes(svc: &LocalCallService) -> Vec<(i64, i64)> {
        let f = |b: &Value, k: &str| b["mediaNegotiationFailure"][k].as_i64().unwrap_or(-1);
        svc.posts("rejection").iter().map(|b| (f(b, "code"), f(b, "subCode"))).collect()
    }

    /// A client whose requests outside loopback go to a dead proxy, so a relay fetch fails instead of reaching a host.
    pub(super) fn offline_http() -> reqwest::Client {
        reqwest::Client::builder()
            .proxy(reqwest::Proxy::custom(|url| (url.host_str() != Some("127.0.0.1")).then_some("http://127.0.0.1:1")))
            .build()
            .expect("client")
    }

    /// A rig whose worker has a connected incoming call on the scripted media. Its conversation links point at the service,
    /// the media leg of the acceptance is LEGATTACH1 (the push names LEGPUSH1), the limits are the default ones.
    async fn rig_with_fake_call(script: Script) -> (Rig, LocalCallService) {
        let svc = LocalCallService::start().await;
        let mut rig = new_rig_with(Some(offline_http())).await;
        let links: Map<String, Value> = ["leave", "updateEndpointState"].iter().map(|k| (k.to_string(), json!(svc.link(k)))).collect();
        let mut inc = incoming("call-1", "p-1");
        inc.media_leg = "LEGPUSH1".into();
        let attached = Attached { call: Map::new(), conversation: Conversation::joined("chain-1", "p-1", links), offer: Some("OFFER".into()), media_leg: Some("LEGATTACH1".into()) };
        rig.w.call = Some(Call {
            side: Side::Incoming { inc: Box::new(inc), attached: Box::new(attached) },
            media: Some(Arc::new(Media::fake(script))),
            muted: false,
            ..call_of(State::Connected)
        });
        (rig, svc)
    }

    /// A rig whose worker has a connected outgoing call on the scripted media, as `dial` makes one: the conversation is
    /// created on the service by `Conversation::create_at`, which mints the media leg of the invitation, and the call goes
    /// on with that conversation.
    async fn rig_with_outgoing_call(script: Script) -> (Rig, LocalCallService) {
        let svc = LocalCallService::start().await;
        let links: Map<String, Value> = ["leave", "updateEndpointState"].iter().map(|k| (k.to_string(), json!(svc.link(k)))).collect();
        svc.set_reply("create", &json!({ "links": links }));
        let mut rig = new_rig_with(Some(offline_http())).await;
        let call_links = CallLinks::new(&rig.w.e);
        let to = [json!({ "id": "8:orgid:00000000-0000-4000-8000-000000000001", "participantId": "p-2" })];
        let conv = Conversation::create_at(&rig.w.e, &svc.link("create"), &call_links, &to, "OFFER").await.expect("created on the service");
        rig.w.call = Some(Call {
            side: Side::Outgoing { conv },
            media: Some(Arc::new(Media::fake(script))),
            links: call_links,
            muted: false,
            ..call_of(State::Connected)
        });
        (rig, svc)
    }

    /// The media leg the invitation of the outgoing call carried.
    fn invited_leg(svc: &LocalCallService) -> String {
        let posts = svc.posts("create");
        assert_eq!(posts.len(), 1, "one invitation");
        posts[0]["callInvitation"]["mediaContent"]["mediaLegId"].as_str().expect("a media leg in the invitation").to_string()
    }

    /// The request is handled within 2 s.
    pub(super) async fn feed(w: &mut Worker, req: Request) {
        tokio::time::timeout(Duration::from_secs(2), w.on_request(req)).await.expect("on_request returns");
    }

    /// The next outcome of a negotiation, applied as the loop does; none within 5 s fails the test.
    async fn outcome(w: &mut Worker) {
        tokio::time::timeout(Duration::from_secs(5), w.next_outcome()).await.expect("an outcome in time");
    }

    /// The scripted media has been entered `n` times by `name`: the operation under test is on its way, not merely spawned.
    async fn entered(script: &Script, name: &str, n: usize) {
        settled(&format!("{name} entered the media {n} time(s)"), || script.count(name) == n).await;
    }

    fn media_of(w: &Worker) -> &Arc<Media> {
        w.call.as_ref().expect("call").media.as_ref().expect("media")
    }

    /// At least `n` POSTs of `kind` reached the service.
    async fn posted(svc: &LocalCallService, kind: &str, n: usize) {
        settled(&format!("{n} post(s) to {kind}"), || svc.posts(kind).len() >= n).await;
    }

    /// The details of the renegotiation steps that record an outcome, not those of a callback that was ignored.
    fn outcome_steps(w: &Worker) -> Vec<String> {
        let steps = w.call.as_ref().expect("call").report.steps();
        steps.iter().filter(|s| s.1 == "renegotiation" && !s.2.starts_with("retarget")).map(|s| s.2.clone()).collect()
    }

    fn leg_of(answer: &Value) -> Option<&str> {
        answer["mediaAnswer"]["mediaContent"]["mediaLegId"].as_str()
    }

    /// A callback that arrives while the answer POST is withheld.
    enum Early {
        Ack,
        OtherAck,
        Zero,
    }

    async fn arrive(w: &mut Worker, tag: &str, early: &Early) {
        match early {
            Early::Ack => feed(w, acknowledgement_request(tag)).await,
            Early::OtherAck => feed(w, acknowledgement_request("zzzzzzzz")).await,
            Early::Zero => feed(w, retarget_request(0)).await,
        }
    }

    /// An escalation whose answer the service received and holds without a reply: the attempt is sent and its outcome is
    /// still to come. The rig, the service and the tag of the acknowledgement link of that answer.
    async fn escalation_awaiting_its_post(script: &Script) -> (Rig, LocalCallService, String) {
        let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
        svc.hold("mediaAnswer");
        feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
        posted(&svc, "mediaAnswer", 1).await;
        let tag = svc.ack_tag(0);
        (rig, svc, tag)
    }

    #[tokio::test]
    async fn a_hold_is_answered_on_the_media_answer_link_and_reported_without_blocking_the_loop() {
        in_local(async {
            let (script, gate) = Script::new().reoffer(Ok(Reanswer { ngc: "ANSWER".into(), hold: Hold::Remote, sending: false })).gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            tokio::time::timeout(Duration::from_millis(200), rig.w.on_request(renegotiation_request(&svc, "inactive", false, false))).await.expect("on_request returns at once");
            entered(&script, "reoffer", 1).await;
            let mute = json!({ "id": 1, "op": "mute", "on": true });
            rig.w.run(mute.as_object().unwrap()).await;
            assert_eq!(sent_to(&mut rig, 1).await, Some(json!({ "command": 1, "ok": true })), "commands run while the negotiation waits");
            assert!(svc.posts("mediaAnswer").is_empty(), "nothing is posted while the gate is closed");
            gate.open();
            outcome(&mut rig.w).await;
            let posts = svc.posts("mediaAnswer");
            assert_eq!((posts.len(), posts[0]["mediaAnswer"]["mediaContent"]["blob"].as_str()), (1, Some("ANSWER")));
            assert_eq!(leg_of(&posts[0]), Some("LEGATTACH1"), "the answer carries the media leg of the acceptance");
            let c = rig.w.call.as_ref().unwrap();
            assert!(c.report.has_step("renegotiation", "hold") && c.state == State::Connected && c.muted);
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_offer_while_one_is_in_flight_is_rejected_as_glare_and_the_first_is_answered_once() {
        in_local(async {
            let (script, gate) = Script::new().reoffer(Ok(Reanswer { ngc: "FIRST".into(), hold: Hold::Remote, sending: false })).gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer", 1).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            posted(&svc, "rejection", 1).await;
            assert_eq!(rejection_codes(&svc), [(491, 3118)]);
            assert!(svc.posts("mediaAnswer").is_empty());
            gate.open();
            outcome(&mut rig.w).await;
            assert_eq!(svc.posts("mediaAnswer").len(), 1);
            assert_eq!(rejection_codes(&svc), [(491, 3118)], "no other rejection");
            assert_eq!(script.count("reoffer"), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_negotiation_that_never_returns_is_rejected_at_the_limit_and_the_call_goes_on() {
        in_local(async {
            let script = Script::new().reoffer_never().reoffer(Ok(Reanswer { ngc: "LATER".into(), hold: Hold::Active, sending: true }));
            let (mut rig, svc) = rig_with_fake_call(script).await;
            rig.w.limits = Limits { negotiation: Duration::from_millis(300), ..Limits::default() };
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)]);
            let c = rig.w.call.as_ref().unwrap();
            assert!(c.state == State::Connected && c.report.has_step("renegotiation", "rejected: timeout"));
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            outcome(&mut rig.w).await;
            assert_eq!(svc.posts("mediaAnswer").len(), 1, "the next offer is answered, not glare");
        })
        .await;
    }

    #[tokio::test]
    async fn an_unanswerable_offer_is_rejected_and_the_report_holds_no_sdp() {
        in_local(async {
            let (mut rig, svc) = rig_with_fake_call(Script::new().reoffer(Err("boom v=0\r\nm=audio secret-token".into()))).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)]);
            let steps = rig.w.call.as_ref().unwrap().report.steps().to_vec();
            assert!(steps.iter().any(|s| s.1 == "renegotiation" && s.2.starts_with("rejected")));
            assert!(steps.iter().all(|s| !s.2.contains("v=0") && !s.2.contains("secret-token")), "a step of the report carries the error text");
        })
        .await;
    }

    #[tokio::test]
    async fn an_escalation_is_promoted_only_after_its_acknowledgement_and_a_connected_zero_completion() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connected);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag = svc.ack_tag(0);
            assert_eq!((script.count("next_peer"), svc.posts("mediaAnswer").len()), (1, 1));
            assert_eq!(leg_of(&svc.posts("mediaAnswer")[0]), Some("LEGATTACH1"), "the answer on the next peer carries the same media leg");
            feed(&mut rig.w, acknowledgement_request("zzzzzzzz")).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 0);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: not acknowledged"));
            feed(&mut rig.w, acknowledgement_request(&tag)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 1);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
        })
        .await;
    }

    #[tokio::test]
    async fn an_acknowledgement_alone_promotes_a_connected_next_peer() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connected);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            assert_eq!((script.count("next_peer"), script.count("reoffer"), script.count("reoffer_next")), (1, 0, 0), "the escalation was answered on a new peer");
            assert_eq!(svc.posts("mediaAnswer").len(), 1);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "escalation"));
            assert!(media_of(&rig.w).next_state() == Some(LinkState::Connected) && media_of(&rig.w).next_age().is_some(), "a connected next peer is pending");
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            rig.w.tick().await;
            assert_eq!((script.count("promote"), script.count("drop_next")), (1, 0), "the mixer of a meeting sends no completion");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
        })
        .await;
    }

    #[tokio::test]
    async fn the_next_peer_is_dropped_at_its_limit_and_a_late_completion_changes_nothing() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connecting);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag = svc.ack_tag(0);
            feed(&mut rig.w, acknowledgement_request(&tag)).await;
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!(script.count("drop_next"), 1);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "rejected: next peer timeout"));
            feed(&mut rig.w, acknowledgement_request(&tag)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!((script.count("promote"), script.count("close")), (0, 0), "the original media was never touched");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: no pending attempt"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_late_success_or_failure_of_a_dropped_attempt_cannot_promote_or_drop_the_next() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "A".into() })).next_peer(Ok(NextAnswer { ngc: "B".into() })).next_state(LinkState::Connecting);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag_a = svc.ack_tag(0);
            feed(&mut rig.w, acknowledgement_request(&tag_a)).await;
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!(script.count("drop_next"), 1);
            script.set_next_age(Duration::ZERO);
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag_b = svc.ack_tag(1);
            assert_ne!(tag_a, tag_b);
            feed(&mut rig.w, acknowledgement_request(&tag_b)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 0);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: ambiguous after a dropped attempt"));
            feed(&mut rig.w, retarget_request(1)).await;
            assert_eq!(script.count("drop_next"), 1, "B is not dropped by it");
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!((script.count("drop_next"), script.count("close")), (2, 0));
        })
        .await;
    }

    #[tokio::test]
    async fn a_hold_after_the_promotion_is_answered_on_the_promoted_peer() {
        in_local(async {
            let script = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "HELD".into(), hold: Hold::Remote, sending: false }));
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 1);
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            assert_eq!((script.count("reoffer"), script.count("reoffer_next"), script.count("next_peer")), (1, 0, 1), "after the swap the offer goes to the peer, not to a next peer");
            let posts = svc.posts("mediaAnswer");
            assert_eq!(posts.len(), 2);
            assert_eq!((leg_of(&posts[0]), leg_of(&posts[1])), (Some("LEGATTACH1"), Some("LEGATTACH1")), "one media leg for the call, whichever peer answers");
        })
        .await;
    }

    #[tokio::test]
    async fn an_offer_for_the_same_peer_while_the_new_peer_waits_is_answered_on_the_new_peer_and_only_the_attempt_acknowledgement_promotes() {
        in_local(async {
            let (script, gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .reoffer(Ok(Reanswer { ngc: "AFTER".into(), hold: Hold::Active, sending: true }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag_attempt = svc.ack_tag(0);
            assert_eq!((script.count("next_peer"), script.count("reoffer"), script.count("reoffer_next")), (1, 0, 0), "the escalation was answered on a new peer");
            assert!(media_of(&rig.w).next_state() == Some(LinkState::Connected), "a connected next peer is pending");
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            assert_eq!((script.count("reoffer"), script.count("next_peer"), svc.posts("mediaAnswer").len()), (0, 1, 1), "the offer went to the next peer and nothing was posted for it yet");
            assert!(rig.w.call.as_ref().unwrap().negotiation.as_ref().is_some_and(Task::running));
            gate.open();
            outcome(&mut rig.w).await;
            let posts = svc.posts("mediaAnswer");
            assert!(posts.len() == 2 && posts[1]["mediaAnswer"]["mediaContent"]["blob"].as_str() == Some("ONNEXT"), "the second answer is the one of the next peer");
            assert!(leg_of(&posts[0]) == Some("LEGATTACH1") && leg_of(&posts[1]) == Some("LEGATTACH1"), "one media leg for the call, whichever peer answers");
            let tag_next = svc.ack_tag(1);
            assert_ne!(tag_attempt, tag_next);
            assert_eq!(outcome_steps(&rig.w), ["escalation", "hold"]);
            assert!(media_of(&rig.w).next_state() == Some(LinkState::Connected) && script.count("drop_next") == 0, "the answer on the next peer left it pending");
            feed(&mut rig.w, acknowledgement_request(&tag_next)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 0, "the acknowledgement of the second answer is not the one of the attempt");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: not acknowledged"));
            feed(&mut rig.w, acknowledgement_request(&tag_attempt)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 1);
            assert!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            outcome(&mut rig.w).await;
            let counts = [script.count("reoffer"), script.count("reoffer_next"), script.count("next_peer"), script.count("drop_next"), script.count("close")];
            assert_eq!(counts, [1, 1, 1, 0, 0], "after the swap the offer goes to the peer, and nothing was dropped or closed");
            let posts = svc.posts("mediaAnswer");
            assert!(posts.len() == 3 && posts[2]["mediaAnswer"]["mediaContent"]["blob"].as_str() == Some("AFTER") && leg_of(&posts[2]) == Some("LEGATTACH1"), "the offer after the swap was answered on the peer with the media leg of the call");
        })
        .await;
    }

    #[tokio::test]
    async fn hangup_cancels_the_negotiation_and_closes_the_peers() {
        in_local(async {
            let (script, gate) = Script::new().reoffer(Ok(Reanswer { ngc: "LATE".into(), hold: Hold::Remote, sending: false })).gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer", 1).await;
            assert!(rig.w.call.as_ref().unwrap().negotiation.as_ref().is_some_and(Task::running));
            let hangup = json!({ "id": 2, "op": "hangup" });
            rig.w.run(hangup.as_object().unwrap()).await;
            assert_eq!(sent_to(&mut rig, 2).await, Some(json!({ "command": 2, "ok": true })));
            settled("the task was cancelled", || !rig.w.call.as_ref().unwrap().negotiation.as_ref().is_some_and(Task::running)).await;
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let calls = script.calls();
            assert_eq!(&calls[calls.len() - 2..], ["drop_next", "close"]);
            gate.open();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(svc.posts("mediaAnswer").is_empty() && svc.posts("leave").len() == 1);
        })
        .await;
    }

    #[tokio::test]
    async fn stop_cancels_the_negotiation_and_closes_the_peers() {
        in_local(async {
            let (script, gate) = Script::new().reoffer(Ok(Reanswer { ngc: "LATE".into(), hold: Hold::Remote, sending: false })).gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer", 1).await;
            rig.w.stop().await;
            let calls = script.calls();
            assert_eq!(&calls[calls.len() - 2..], ["drop_next", "close"]);
            gate.open();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(svc.posts("mediaAnswer").is_empty() && svc.posts("leave").len() == 1);
        })
        .await;
    }

    #[tokio::test]
    async fn the_webrtc_rs_backend_ignores_renegotiation_as_before() {
        in_local(async {
            let script = Script { renegotiation: false, ..Script::new() };
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            let req = renegotiation_request(&svc, "inactive", false, false);
            let id = req.id;
            feed(&mut rig.w, req).await;
            assert_eq!(trouter_status(&rig, id).await, Some(200));
            assert!(svc.posts("mediaAnswer").is_empty() && svc.posts("rejection").is_empty() && script.count("reoffer") == 0);
            assert!(rig.w.call.as_ref().unwrap().report.steps().iter().all(|s| s.1 != "renegotiation"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_receive_only_offer_a_resume_and_added_video_are_reported() {
        in_local(async {
            assert!(sdp::declines_every_other_line(&offer_ngc("sendrecv", true), &answer_ngc(true)), "the fixture answer is the shape of to_ngc_answer");
            let script = Script::new()
                .reoffer(Ok(Reanswer { ngc: answer_ngc(false), hold: Hold::Active, sending: false }))
                .reoffer(Ok(Reanswer { ngc: answer_ngc(false), hold: Hold::Active, sending: true }))
                .reoffer(Ok(Reanswer { ngc: answer_ngc(true), hold: Hold::Active, sending: true }));
            let (mut rig, svc) = rig_with_fake_call(script).await;
            for (direction, video) in [("sendonly", false), ("sendrecv", false), ("sendrecv", true)] {
                feed(&mut rig.w, renegotiation_request(&svc, direction, video, false)).await;
                outcome(&mut rig.w).await;
            }
            let c = rig.w.call.as_ref().unwrap();
            let details: Vec<&str> = c.report.steps().iter().filter(|s| s.1 == "renegotiation").map(|s| s.2.as_str()).collect();
            assert_eq!(details, ["receive-only", "resume", "video-declined"]);
            assert!(c.sending && svc.posts("mediaAnswer").len() == 3);
            let media = c.media_summary().await;
            assert_eq!(media["backend"], json!(c.media.as_ref().unwrap().backend().name()));
        })
        .await;
    }

    #[tokio::test]
    async fn a_matching_acknowledgement_survives_the_answer_post_and_only_a_sent_successful_connected_attempt_promotes() {
        in_local(async {
            let script = || Script::new().next_peer(Ok(NextAnswer { ngc: "A".into() })).next_peer(Ok(NextAnswer { ngc: "B".into() })).next_state(LinkState::Connected);
            let cases = [
                ("acknowledgement then zero", vec![Early::Ack, Early::Zero], 1, 1),
                ("acknowledgement alone", vec![Early::Ack], 1, 1),
                ("zero then acknowledgement", vec![Early::Zero, Early::Ack], 1, 1),
                ("another tag then zero", vec![Early::OtherAck, Early::Zero], 0, 0),
            ];
            for (label, early, by_outcome, by_next_zero) in cases {
                let s = script();
                let (mut rig, svc, tag) = escalation_awaiting_its_post(&s).await;
                for e in &early {
                    arrive(&mut rig.w, &tag, e).await;
                }
                rig.w.tick().await;
                assert_eq!(s.count("promote"), 0, "{label}: promoted while its answer POST was withheld");
                svc.release("mediaAnswer");
                outcome(&mut rig.w).await;
                rig.w.tick().await;
                rig.w.tick().await;
                assert_eq!(s.count("promote"), by_outcome, "{label}: after the successful outcome");
                feed(&mut rig.w, retarget_request(0)).await;
                rig.w.tick().await;
                assert_eq!((s.count("promote"), s.count("close")), (by_next_zero, 0), "{label}: after a zero completion that follows the outcome");
                assert_eq!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""), by_next_zero == 1, "{label}");
            }

            let s = script();
            let (mut rig, svc, tag_a) = escalation_awaiting_its_post(&s).await;
            arrive(&mut rig.w, &tag_a, &Early::Ack).await;
            arrive(&mut rig.w, &tag_a, &Early::Zero).await;
            svc.set_status("mediaAnswer", 500);
            svc.release("mediaAnswer");
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            rig.w.tick().await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)], "a failed POST is rejected once");
            assert_eq!((s.count("drop_next"), s.count("promote"), s.count("close")), (1, 0, 0), "a failed POST drops the next peer and keeps the original media");
            feed(&mut rig.w, retarget_request(0)).await;
            rig.w.tick().await;
            assert_eq!(s.count("promote"), 0, "a completion after a failed POST");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: no pending attempt"));

            svc.set_status("mediaAnswer", 200);
            svc.hold("mediaAnswer");
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            posted(&svc, "mediaAnswer", 2).await;
            let tag_b = svc.ack_tag(1);
            assert_ne!(tag_a, tag_b);
            arrive(&mut rig.w, &tag_b, &Early::Ack).await;
            arrive(&mut rig.w, &tag_b, &Early::Zero).await;
            svc.release("mediaAnswer");
            outcome(&mut rig.w).await;
            rig.w.tick().await;
            assert_eq!((s.count("promote"), s.count("close")), (1, 0), "the acknowledgement names its attempt, whatever failed before it");
            feed(&mut rig.w, retarget_request(0)).await;
            rig.w.tick().await;
            assert_eq!(s.count("promote"), 1, "a completion after the promotion changes nothing");

            let s = script();
            let (mut rig, svc, tag) = escalation_awaiting_its_post(&s).await;
            let since = rig.w.call.as_ref().unwrap().since;
            arrive(&mut rig.w, &tag, &Early::Ack).await;
            arrive(&mut rig.w, &tag, &Early::Zero).await;
            rig.w.apply_outcome(since + 1, Outcome::Answered { id: 1, ack_tag: Some(tag.clone()), step: "escalation".into() }).await;
            rig.w.apply_outcome(since, Outcome::Answered { id: 99, ack_tag: None, step: "escalation".into() }).await;
            rig.w.apply_outcome(since, Outcome::Failed { id: 99, reason: "timeout".into() }).await;
            rig.w.tick().await;
            assert!(outcome_steps(&rig.w).is_empty(), "an outcome of another call or of no attempt was recorded");
            assert_eq!((s.count("promote"), s.count("drop_next")), (0, 0), "an outcome of another call or of no attempt acted");
            assert!(svc.posts("rejection").is_empty(), "an outcome of another call or of no attempt was rejected");
            svc.release("mediaAnswer");
            outcome(&mut rig.w).await;
            rig.w.tick().await;
            assert_eq!(outcome_steps(&rig.w), ["escalation", "acknowledged"], "the outcome of the attempt itself was lost after the stale ones");
            assert_eq!(s.count("promote"), 1, "the early acknowledgement and completion were lost after the stale outcomes");
            rig.w.apply_outcome(since, Outcome::Answered { id: 1, ack_tag: Some(tag.clone()), step: "escalation".into() }).await;
            rig.w.apply_outcome(since, Outcome::Failed { id: 1, reason: "timeout".into() }).await;
            rig.w.tick().await;
            assert_eq!(outcome_steps(&rig.w), ["escalation", "acknowledged"], "a repeated outcome was recorded");
            assert_eq!((s.count("promote"), s.count("drop_next"), s.count("close")), (1, 0, 0), "a repeated outcome acted");
            assert!(svc.posts("rejection").is_empty(), "a repeated outcome was rejected");
        })
        .await;
    }

    #[tokio::test]
    async fn an_outgoing_call_answers_every_renegotiation_with_the_media_leg_of_its_invitation() {
        in_local(async {
            let script = Script::new()
                .reoffer(Ok(Reanswer { ngc: "HELD".into(), hold: Hold::Remote, sending: false }))
                .reoffer(Ok(Reanswer { ngc: "BACK".into(), hold: Hold::Active, sending: true }))
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected);
            let (mut rig, svc) = rig_with_outgoing_call(script.clone()).await;
            let invited = invited_leg(&svc);
            assert!(invited.len() == 32 && invited.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()), "the invitation carries a media leg minted for the call");
            assert!(rig.w.call.as_ref().unwrap().call_leg.as_deref() != Some(invited.as_str()), "the media leg is not the call leg");
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(1))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 1);
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            outcome(&mut rig.w).await;
            let posts = svc.posts("mediaAnswer");
            assert_eq!(posts.len(), 3, "an answer on the peer, one on the next peer and one on the promoted peer");
            assert!(posts.iter().all(|p| leg_of(p) == Some(invited.as_str())), "an answer carries another media leg than the invitation");
            assert_eq!(svc.posts("create").len(), 1, "the call was invited once");
        })
        .await;
    }

    #[tokio::test]
    async fn a_completed_next_peer_waits_for_the_offer_in_flight_and_is_promoted_after_its_outcome() {
        in_local(async {
            let (script, gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connecting)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            let waiting = rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: waiting for connection");
            assert!(waiting, "the completion came before the connection");
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            script.next.lock().expect("next").link = LinkState::Connected;
            rig.w.tick().await;
            assert_eq!(script.count("promote"), 0, "the next peer was promoted while an offer was in flight on it");
            assert!(!rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
            gate.open();
            outcome(&mut rig.w).await;
            assert_eq!(svc.posts("mediaAnswer").len(), 2, "the offer in flight was answered");
            rig.w.tick().await;
            assert_eq!(script.count("promote"), 1, "the promotion did not follow the outcome of the offer");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
        })
        .await;
    }

    #[tokio::test]
    async fn the_next_peer_at_its_limit_rejects_the_offer_in_flight_on_it_and_that_offer_is_not_answered_later() {
        in_local(async {
            let (script, gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!(script.count("drop_next"), 1);
            posted(&svc, "rejection", 1).await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)]);
            let c = rig.w.call.as_ref().unwrap();
            assert!(c.report.has_step("renegotiation", "rejected: next peer timeout") && c.negotiation.is_none());
            gate.open();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(svc.posts("mediaAnswer").len(), 1, "the offer that was rejected was answered as well");
            assert_eq!(rejection_codes(&svc), [(488, 3102)], "no other rejection");
        })
        .await;
    }

    #[tokio::test]
    async fn a_rejection_that_the_service_does_not_answer_does_not_stall_the_loop() {
        in_local(async {
            let (script, _gate) = Script::new().reoffer(Ok(Reanswer { ngc: "FIRST".into(), hold: Hold::Remote, sending: false })).gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer", 1).await;
            svc.hold("rejection");
            tokio::time::timeout(Duration::from_millis(200), rig.w.on_request(renegotiation_request(&svc, "sendrecv", false, false)))
                .await
                .expect("on_request returns at once while the rejection is pending");
            posted(&svc, "rejection", 1).await;
            let hangup = json!({ "id": 2, "op": "hangup" });
            let handled = tokio::time::timeout(Duration::from_millis(200), rig.w.run(hangup.as_object().unwrap())).await;
            assert!(handled.is_ok(), "a command is handled while the rejection is pending");
            assert_eq!(sent_to(&mut rig, 2).await, Some(json!({ "command": 2, "ok": true })));
            svc.release("rejection");
        })
        .await;
    }

    #[tokio::test]
    async fn the_next_peer_at_its_limit_leaves_an_answer_handed_to_its_post_alone_and_rejects_nothing() {
        in_local(async {
            let (script, gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            svc.hold("mediaAnswer");
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            gate.open();
            posted(&svc, "mediaAnswer", 2).await;
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!(script.count("drop_next"), 1, "the next peer is dropped at its limit");
            assert!(svc.posts("rejection").is_empty(), "an answer handed to its post was rejected");
            svc.release("mediaAnswer");
            outcome(&mut rig.w).await;
            rig.w.tick().await;
            assert_eq!((script.count("drop_next"), script.count("promote"), script.count("close")), (1, 0, 0), "the late outcome acted");
            assert!(svc.posts("rejection").is_empty(), "the late outcome was rejected");
            assert_eq!(outcome_steps(&rig.w), ["escalation", "rejected: next peer timeout"], "the late outcome was recorded");
        })
        .await;
    }

    #[tokio::test]
    async fn a_kept_answer_whose_post_fails_is_rejected_and_nothing_else_changes() {
        in_local(async {
            let (script, gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            svc.hold("mediaAnswer");
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            gate.open();
            posted(&svc, "mediaAnswer", 2).await;
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert!(svc.posts("rejection").is_empty(), "an answer handed to its post was rejected at the limit");
            svc.set_status("mediaAnswer", 500);
            svc.release("mediaAnswer");
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            rig.w.tick().await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)], "the failed post is rejected once");
            assert_eq!((script.count("drop_next"), script.count("promote"), script.count("close")), (1, 0, 0), "the failed post acted on the peers");
            assert_eq!(outcome_steps(&rig.w), ["escalation", "rejected: next peer timeout", "rejected: post 500"]);
        })
        .await;
    }

    #[tokio::test]
    async fn the_callbacks_held_while_an_offer_is_in_flight_are_applied_when_the_next_peer_reaches_its_limit() {
        in_local(async {
            let (script, _gate) = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false }))
                .gated();
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag = svc.ack_tag(0);
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            entered(&script, "reoffer_next", 1).await;
            feed(&mut rig.w, acknowledgement_request(&tag)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            let ignored = |w: &Worker| w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: no pending attempt");
            assert!(!ignored(&rig.w), "a callback was applied while the offer was in flight");
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert!(ignored(&rig.w), "the held completion was lost at the limit");
            assert_eq!((script.count("promote"), script.count("drop_next")), (0, 1), "a held callback promoted or dropped again");
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_re_offer_on_the_next_peer_drops_it_and_a_later_offer_is_answered() {
        in_local(async {
            let script = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Err("refused".into()))
                .reoffer(Ok(Reanswer { ngc: "AFTER".into(), hold: Hold::Active, sending: true }));
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            let tag = svc.ack_tag(0);
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            assert_eq!(script.count("reoffer_next"), 1, "the offer went to the next peer");
            assert_eq!(rejection_codes(&svc), [(488, 3102)]);
            assert_eq!(script.count("drop_next"), 1, "the failed offer dropped the next peer");
            feed(&mut rig.w, acknowledgement_request(&tag)).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!((script.count("promote"), script.count("close")), (0, 0), "a completion after the drop promoted the dropped peer");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: no pending attempt"));
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            outcome(&mut rig.w).await;
            assert_eq!((script.count("reoffer"), svc.posts("mediaAnswer").len()), (1, 2), "the next offer is answered on the peer, not refused");
            assert_eq!(rejection_codes(&svc), [(488, 3102)], "no other rejection");
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_peer_does_not_end_the_call_in_the_tick_its_waiting_next_peer_connects() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connecting);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "retarget ignored: waiting for connection"));
            script.set_state(LinkState::Failed);
            script.set_next_link(LinkState::Connected);
            rig.w.tick().await;
            assert_eq!(script.count("promote"), 1, "the connected next peer was promoted");
            assert!(rig.w.call.as_ref().is_some_and(|c| c.state != State::Ended), "the call ended on the failed peer it had just left");
        })
        .await;
    }

    #[tokio::test]
    async fn a_next_peer_that_is_ready_is_promoted_in_the_tick_that_finds_it_past_its_limit() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connecting);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            script.set_next_age(Duration::from_secs(41));
            script.set_next_link(LinkState::Connected);
            rig.w.tick().await;
            assert_eq!((script.count("promote"), script.count("drop_next")), (1, 0), "the limit dropped a next peer that was ready to take over");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("peer-promoted", ""));
        })
        .await;
    }

    #[tokio::test]
    async fn an_escalation_without_an_answer_link_is_refused_before_its_media_work_and_leaves_no_doubt() {
        in_local(async {
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "A".into() })).next_state(LinkState::Connected);
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request_without_answer_link(&svc, true)).await;
            outcome(&mut rig.w).await;
            posted(&svc, "rejection", 1).await;
            assert_eq!(rejection_codes(&svc), [(488, 3102)]);
            assert!(svc.posts("mediaAnswer").is_empty() && script.count("next_peer") == 0, "nothing was built or posted without a link");
            assert!(rig.w.call.as_ref().unwrap().report.has_step("renegotiation", "rejected: no mediaAnswer link"));
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(0))).await;
            feed(&mut rig.w, retarget_request(0)).await;
            assert_eq!(script.count("promote"), 1, "an attempt that sent no answer left doubt");
        })
        .await;
    }

    #[tokio::test]
    async fn the_direction_of_a_dropped_next_peer_does_not_change_what_the_next_answer_is_reported_as() {
        in_local(async {
            let script = Script::new()
                .next_peer(Ok(NextAnswer { ngc: "NEXT".into() }))
                .next_state(LinkState::Connected)
                .reoffer(Ok(Reanswer { ngc: "HELD".into(), hold: Hold::Remote, sending: false }))
                .reoffer(Ok(Reanswer { ngc: "BACK".into(), hold: Hold::Active, sending: true }));
            let (mut rig, svc) = rig_with_fake_call(script.clone()).await;
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", true, true)).await;
            outcome(&mut rig.w).await;
            feed(&mut rig.w, renegotiation_request(&svc, "inactive", false, false)).await;
            outcome(&mut rig.w).await;
            assert_eq!(script.count("reoffer_next"), 1, "the hold went to the next peer");
            script.set_next_age(Duration::from_secs(41));
            rig.w.tick().await;
            assert_eq!(script.count("drop_next"), 1);
            feed(&mut rig.w, renegotiation_request(&svc, "sendrecv", false, false)).await;
            outcome(&mut rig.w).await;
            assert_eq!(script.count("reoffer"), 1, "the offer after the drop went to the peer");
            assert_eq!(outcome_steps(&rig.w), ["escalation", "hold", "rejected: next peer timeout"], "the first peer never held and its answer is no resume");
        })
        .await;
    }

    /// A loopback audio hub: the first connection is read to its end and each message is noted as a fixed word.
    struct LocalHub {
        url: String,
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    impl LocalHub {
        async fn start() -> LocalHub {
            use futures_util::StreamExt;
            use tokio_tungstenite::tungstenite::Message;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let url = format!("ws://{}/api/call/audio/socket", listener.local_addr().expect("addr"));
            let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
            let kept = seen.clone();
            tokio::spawn(async move {
                let note = |word: &'static str| kept.lock().expect("seen").push(word);
                let Ok((tcp, _)) = listener.accept().await else { return };
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                note("open");
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Text(t))) => note(match t.as_str() {
                            "CHANNELS 1" => "channels",
                            "CAPTURE_DEMAND microphone 1" => "demand 1",
                            "CAPTURE_DEMAND microphone 0" => "demand 0",
                            _ => "other text",
                        }),
                        Some(Ok(Message::Close(_))) => return note("close"),
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(_)) => note("other frame"),
                        Some(Err(_)) => return note("error"),
                        None => return note("end"),
                    }
                }
            });
            LocalHub { url, seen }
        }

        fn words(&self) -> Vec<&'static str> {
            self.seen.lock().expect("seen").clone()
        }
    }

    #[tokio::test]
    async fn stop_releases_the_microphone_and_closes_the_hub_socket_while_another_owner_holds_the_hub() {
        in_local(async {
            let peer = LocalHub::start().await;
            let (mut rig, _svc) = rig_with_fake_call(Script::new()).await;
            let hub = Arc::new(Hub::connect(&peer.url, None).await.expect("a loopback hub"));
            settled("the hub opened its socket and asked for the microphone", || peer.words() == ["open", "channels", "demand 1"]).await;
            rig.w.call.as_mut().expect("call").hub = Some(hub.clone());
            let begun = Instant::now();
            rig.w.stop().await;
            assert_eq!(Arc::strong_count(&hub), 1, "the call let go of the hub and only the test holds it");
            settled("the microphone was released and the socket closed", || peer.words().ends_with(&["demand 0", "close"])).await;
            assert!(begun.elapsed() < Duration::from_secs(3), "the hub was closed later than 3 s after stop began");
            assert_eq!(peer.words(), ["open", "channels", "demand 1", "demand 0", "close"], "the socket saw something else than a release and a close frame");
            drop(hub);
        })
        .await;
    }

    use super::super::meeting::testing::{MeetingService, ORGANIZER, OWN, TENANT, THREAD, delta, member, muted, waiting};

    /// The environment of a join task in a test: the service it names, the scripted media it hands over, and what holds it.
    struct TestEnv {
        url: String,
        script: Script,
        hub: Option<Arc<Hub>>,
        gate: Option<watch::Receiver<bool>>,
        entered: std::sync::atomic::AtomicUsize,
        /// holds `apply_answer` until it opens
        answer_gate: Option<watch::Receiver<bool>>,
        answer_fails: bool,
        applied: std::sync::atomic::AtomicUsize,
        /// set when the future of `apply_answer` is dropped, whether it returned or was aborted
        answer_dropped: Arc<AtomicBool>,
    }

    impl TestEnv {
        fn on(svc: &MeetingService) -> TestEnv {
            TestEnv {
                url: svc.url("/conversations"),
                script: Script::new(),
                hub: None,
                gate: None,
                entered: Default::default(),
                answer_gate: None,
                answer_fails: false,
                applied: Default::default(),
                answer_dropped: Arc::default(),
            }
        }
    }

    #[async_trait]
    impl JoinEnv for TestEnv {
        async fn acquire(&self) -> R<Acquired> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                let _ = gate.clone().wait_for(|open| *open).await.is_ok();
            }
            let ice = vec![IceServer { urls: vec!["turn:t.example".into()], username: "u".into(), credential: "c".into() }];
            Ok(Acquired::new(Arc::new(Media::fake(self.script.clone())), self.hub.clone(), ice, "OFFER".into(), "LEGJOIN1".into()))
        }

        async fn apply_answer(&self, _media: Arc<Media>, _ngc: String) -> R<()> {
            self.applied.fetch_add(1, Ordering::SeqCst);
            let _held = Flag(self.answer_dropped.clone());
            if let Some(gate) = &self.answer_gate {
                let _ = gate.clone().wait_for(|open| *open).await.is_ok();
            }
            if self.answer_fails { Err(other("answer")) } else { Ok(()) }
        }

        fn service_url(&self) -> R<String> {
            Ok(self.url.clone())
        }
    }

    fn with_env(rig: &mut Rig, env: TestEnv) -> Arc<TestEnv> {
        let env = Arc::new(env);
        let shared: Arc<dyn JoinEnv> = env.clone();
        rig.w.join_env = Some(shared);
        env
    }

    /// The service answers a resolve, a subscribe and a join that leaves the client in the lobby, and every leave.
    fn answers(svc: &MeetingService) {
        svc.answer("/conversations#resolve", 201, &svc.conversation_answer());
        svc.answer("/conversations#subscribe", 201, &svc.subscribed_answer());
        svc.answer("/controller", 200, &svc.joined_answer(true));
        for path in ["/resolver/leave", "/subscription/leave", "/joined/leave", "/joined/state", "/subscription/notify"] {
            svc.answer(path, 200, &json!({}));
        }
    }

    fn join_op(id: u64, via: &str, target: Value, expect: Option<&str>, name: Option<&str>) -> Map<String, Value> {
        let mut op = json!({ "id": id, "op": "join", "via": via, "target": target });
        if let Some(thread) = expect {
            op["expect"] = json!(thread);
        }
        if let Some(name) = name {
            op["name"] = json!(name);
        }
        op.as_object().cloned().expect("command")
    }

    fn op_of(id: u64, op: &str, rest: Value) -> Map<String, Value> {
        let mut v = json!({ "id": id, "op": op });
        for (k, x) in rest.as_object().cloned().unwrap_or_default() {
            v[k] = x;
        }
        v.as_object().cloned().expect("command")
    }

    fn code_json() -> Value {
        json!({ "code": "123456789012", "passcode": "abc123" })
    }

    fn ids_json() -> Value {
        json!({ "thread": THREAD, "tenant": TENANT, "organizer": ORGANIZER })
    }

    fn meeting_of(w: &Worker) -> &Meeting {
        w.call.as_ref().expect("call").meeting.as_ref().expect("a meeting call")
    }

    fn call_report(w: &Worker) -> Value {
        w.call.as_ref().expect("call").report()["call"].clone()
    }

    /// The loop's look at the join task, repeated until `done` holds on the call.
    async fn collected(w: &mut Worker, what: &str, mut done: impl FnMut(&Call) -> bool) {
        settled(what, || {
            w.collect_meeting();
            w.call.as_ref().is_some_and(&mut done)
        })
        .await;
    }

    fn leaves_of(svc: &MeetingService) -> (usize, usize, usize) {
        let leaves = (svc.seen("/resolver/leave").len(), svc.seen("/subscription/leave").len(), svc.seen("/joined/leave").len());
        assert!(leaves.1 == 0 || leaves.2 == 0, "one conversation, one leave: the subscription and the joined link both got one");
        leaves
    }

    #[tokio::test]
    async fn the_join_command_refuses_what_it_cannot_start_and_starts_nothing() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = new_rig_with(Some(offline_http())).await;
            let (open, gate) = watch::channel(false);
            let env = with_env(&mut rig, TestEnv { gate: Some(gate), ..TestEnv::on(&svc) });
            let long = "n".repeat(201);
            let cases = [
                ("a target that does not validate", join_op(1, "link", json!({ "code": "12" }), None, None)),
                ("no target", join_op(2, "link", Value::Null, None, None)),
                ("a name over 200 characters", join_op(3, "link", code_json(), None, Some(&long))),
                ("an expect that is not a meeting thread", join_op(4, "chat", ids_json(), Some("19:aaaaaaaaaaaaaaaa@thread.v2"), None)),
                ("chat without expect", join_op(5, "chat", ids_json(), None, None)),
                ("link with expect", join_op(6, "link", code_json(), Some(THREAD), None)),
                ("a way in that does not exist", join_op(7, "mail", code_json(), None, None)),
                ("a way in that does not exist, with a valid expect", join_op(9, "mail", ids_json(), Some(THREAD), None)),
            ];
            for (what, op) in cases {
                rig.w.run(&op).await;
                assert_eq!(reply(&mut rig).await, json!({ "command": op["id"], "ok": false, "error": "bad target" }), "{what}");
                assert!(rig.w.call.is_none(), "{what}");
            }
            // an ordinary 1:1 call is a call that exists too
            rig.w.call = Some(call_of(State::Connected));
            rig.w.run(&join_op(12, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 12, "ok": false, "error": "call already active" }));
            assert!(rig.w.call.as_ref().is_some_and(|c| c.meeting.is_none()));
            rig.w.call = None;
            // a name of exactly 200 characters is accepted; its acquisition is parked, so no request is made
            let limit = "n".repeat(200);
            rig.w.run(&join_op(10, "chat", ids_json(), Some(THREAD), Some(&limit))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 10, "ok": true }));
            rig.w.run(&join_op(8, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 8, "ok": false, "error": "call already active" }));
            assert!(rig.w.call.as_ref().is_some_and(|c| c.meeting.is_some()));
            settled("the one acquisition is parked", || env.entered.load(Ordering::SeqCst) == 1).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(env.entered.load(Ordering::SeqCst), 1, "no acquisition for the refusals");
            assert!(svc.seen("/conversations").is_empty() && svc.seen("/controller").is_empty(), "no request reached the service");
            rig.w.run(&op_of(11, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 11, "ok": true }));
            open.send_replace(true);
        })
        .await;
    }

    #[tokio::test]
    async fn the_command_answers_at_once_while_the_media_is_still_being_acquired() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = new_rig_with(Some(offline_http())).await;
            let (open, gate) = watch::channel(false);
            let env = with_env(&mut rig, TestEnv { gate: Some(gate), ..TestEnv::on(&svc) });
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), Some("Weekly sync"))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
            settled("the acquisition is parked", || env.entered.load(Ordering::SeqCst) == 1).await;
            let call = call_report(&rig.w);
            assert_eq!((&call["active"], &call["muted"], &call["ended"], &call["answered"]), (&json!(true), &json!(true), &json!(false), &json!(false)));
            assert_eq!((&call["meeting"]["phase"], &call["caller"]), (&json!("joining"), &json!("Weekly sync")));
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting));
            rig.w.run(&op_of(2, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            assert_eq!(call_report(&rig.w)["muted"], false, "the wish is recorded in every phase but the end");
            rig.w.run(&op_of(3, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 3, "ok": true }));
            let call = call_report(&rig.w);
            assert_eq!((&call["ended"], &call["meeting"]["end"]), (&json!(true), &json!("cancelled")));
            rig.w.run(&op_of(4, "mute", json!({ "on": true }))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 4, "ok": false, "error": "call ended" }));
            assert!(svc.seen("/conversations").is_empty() && svc.seen("/controller").is_empty(), "no POST was made");
            open.send_replace(true);
            ticked_out(&mut rig.w).await;
            assert_eq!(env.script.count("close"), 1, "the late media was closed once by the teardown");
        })
        .await;
    }

    #[tokio::test]
    async fn a_join_without_a_name_is_called_teams_meeting() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = new_rig_with(Some(offline_http())).await;
            let (open, gate) = watch::channel(false);
            let env = with_env(&mut rig, TestEnv { gate: Some(gate), ..TestEnv::on(&svc) });
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
            settled("the acquisition is parked", || env.entered.load(Ordering::SeqCst) == 1).await;
            assert_eq!(call_report(&rig.w)["caller"], "Teams meeting", "the call row of a join from a link");
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            let call = call_report(&rig.w);
            assert_eq!((&call["ended"], &call["caller"]), (&json!(true), &json!("Teams meeting")), "and the ended row");
            open.send_replace(true);
            ticked_out(&mut rig.w).await;
        })
        .await;
    }

    /// An environment whose media is a real webrtc-rs session, handed over through `Acquired::new`.
    struct RealEnv {
        url: String,
        before: Arc<AtomicBool>,
    }

    #[async_trait]
    impl JoinEnv for RealEnv {
        async fn acquire(&self) -> R<Acquired> {
            let (speaker, mut heard) = mpsc::unbounded_channel::<Vec<i16>>();
            tokio::spawn(async move { while heard.recv().await.is_some() {} });
            let media = Arc::new(Media::new(Backend::WebrtcRs, vec![], speaker).await?);
            self.before.store(media.muted.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(Acquired::new(media, None, vec![], "OFFER".into(), "LEGJOIN1".into()))
        }

        async fn apply_answer(&self, media: Arc<Media>, ngc: String) -> R<()> {
            media.answer(&ngc).await
        }

        fn service_url(&self) -> R<String> {
            Ok(self.url.clone())
        }
    }

    #[tokio::test]
    async fn a_media_is_handed_over_muted_before_any_answer_or_sender_on_the_real_webrtc_rs_backend() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let before = Arc::new(AtomicBool::new(true));
            let env = RealEnv { url: svc.url("/conversations"), before: before.clone() };
            let acquired = env.acquire().await.expect("acquired");
            assert!(!before.load(Ordering::SeqCst), "the media of the backend starts unmuted");
            assert_eq!(acquired.media().backend(), Backend::WebrtcRs);
            assert!(acquired.media().muted.load(Ordering::SeqCst), "muted when acquire returns, before any answer or sender");
            acquired.media().close().await;
            let mut rig = new_rig_with(Some(offline_http())).await;
            rig.w.join_env = Some(Arc::new(RealEnv { url: svc.url("/conversations"), before }));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            collected(&mut rig.w, "the media reached the call", |c| c.media.is_some()).await;
            let media = media_of(&rig.w);
            assert!(media.muted.load(Ordering::SeqCst), "muted on the call, whatever the wish");
            media.close().await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_acquisition_ends_the_join_with_media_and_leaves_nothing() {
        in_local(async {
            let peer = LocalHub::start().await;
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = new_rig_with(Some(offline_http())).await;
            assert!(rig.w.join_env.is_none(), "the production environment");
            let op = join_op(1, "chat", ids_json(), Some(THREAD), None);
            HUB_URL.scope(peer.url.clone(), rig.w.run(&op)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
            collected(&mut rig.w, "the join ended", |c| c.state == State::Ended).await;
            assert_eq!(meeting_of(&rig.w).session.end(), Some(End::Media));
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "media");
            settled("the hub read at the command was connected to and closed", || peer.words().ends_with(&["demand 0", "close"])).await;
            assert_eq!(peer.words(), ["open", "channels", "demand 1", "demand 0", "close"]);
            assert!(rig.w.call.as_ref().is_some_and(|c| c.media.is_none()));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(leaves_of(&svc), (0, 0, 0));
            assert!(svc.seen("/conversations").is_empty() && svc.seen("/controller").is_empty());
            // an acquisition dropped at its bound closes the media it made and did not hand over; one handed over stays open
            let dropped = Script::new();
            drop(Unhanded { media: Some(Arc::new(Media::fake(dropped.clone()))), hub: None });
            settled("the media that was not handed over was closed", || dropped.count("close") == 1).await;
            let handed = Script::new();
            let mut guard = Unhanded { media: Some(Arc::new(Media::fake(handed.clone()))), hub: None };
            guard.disarm();
            drop(guard);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(handed.count("close"), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn a_chat_join_subscribes_and_joins_without_a_resolve_and_keeps_the_ice_and_the_leg_of_the_call() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = new_rig_with(Some(offline_http())).await;
            let env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            let subscribes = svc.seen("/conversations");
            assert_eq!(subscribes.len(), 1, "one subscribe and no resolve");
            let body: Value = serde_json::from_str(&subscribes[0].body).expect("json");
            assert_eq!((&body["groupChat"]["threadId"], &body["meetingData"]), (&json!(THREAD), &Value::Null));
            let joins = svc.seen("/controller");
            assert_eq!(joins.len(), 1);
            let body: Value = serde_json::from_str(&joins[0].body).expect("json");
            assert_eq!(body["callInvitation"]["mediaContent"]["blob"], "OFFER");
            assert_eq!(body["callInvitation"]["mediaContent"]["mediaLegId"], "LEGJOIN1");
            assert_eq!(env.entered.load(Ordering::SeqCst), 1, "the media is acquired once");
            let call = rig.w.call.as_ref().expect("call");
            assert_eq!(call.ice.len(), 1);
            assert_eq!(call.ice[0].urls, ["turn:t.example"]);
            assert_eq!(call.media_leg(), "LEGJOIN1", "the leg acquire returned is the leg of every answer");
            assert!(call.media.as_ref().is_some_and(|m| m.muted.load(Ordering::SeqCst)));
            assert_eq!(call.state, State::Connecting);
            assert_eq!(leaves_of(&svc), (0, 0, 0));
        })
        .await;
    }

    #[tokio::test]
    async fn a_link_join_by_code_resolves_leaves_the_resolver_subscribes_and_joins() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = new_rig_with(Some(offline_http())).await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            let posts = svc.seen("/conversations");
            assert_eq!(posts.len(), 2);
            let (resolve, subscribe): (Value, Value) = (serde_json::from_str(&posts[0].body).expect("json"), serde_json::from_str(&posts[1].body).expect("json"));
            assert_eq!((&resolve["meetingData"]["meetingCode"], &resolve["groupChat"]), (&json!("123456789012"), &Value::Null), "the resolve comes first");
            assert_eq!(subscribe["groupChat"]["threadId"], THREAD, "the subscribe uses the target of the resolve answer");
            assert_eq!(subscribe["meetingInfo"], json!({ "organizerId": ORGANIZER, "tenantId": TENANT }));
            settled("the resolver was left", || svc.seen("/resolver/leave").len() == 1).await;
            // the clock of the acceptance starts at the join response, not before: the start ceiling is 60 s
            rig.clock.advance(Duration::from_secs(50));
            svc.release("/controller");
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            rig.clock.advance(Duration::from_secs(44));
            rig.w.collect_meeting();
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting), "44 s after the join response");
            rig.clock.advance(Duration::from_secs(1));
            rig.w.collect_meeting();
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "timeout", "45 s after the join response, with no acceptance");
            assert_eq!(svc.seen("/resolver/leave").len(), 1, "the resolver is left once");
        })
        .await;
    }

    #[tokio::test]
    async fn an_end_and_a_roster_of_the_resolver_change_nothing_and_the_call_ends_only_by_its_own_events() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            settled("the resolver was left", || svc.seen("/resolver/leave").len() == 1).await;
            let posts = svc.seen("/conversations");
            let (resolve, subscribe): (Value, Value) = (serde_json::from_str(&posts[0].body).expect("json"), serde_json::from_str(&posts[1].body).expect("json"));
            let link = |body: &Value, path: &[&str]| path.iter().fold(body, |v, k| &v[*k]).as_str().expect("a link").to_string();
            let (end, roster) = (link(&resolve, &["conversationRequest", "links", "conversationEnd"]), link(&resolve, &["conversationRequest", "roster", "rosterUpdate"]));
            let ended = Request::arriving(next_id(), 1, &end, &json!({ "conversationEnd": { "reason": "closed" } }).to_string());
            assert_eq!(deliver(&mut rig, ended).await, Some(200));
            let update = Request::arriving(next_id(), 1, &roster, &delta(3, &[("8:orgid:synthetic-zed", member("Zed", 3))]).to_string());
            assert_eq!(deliver(&mut rig, update).await, Some(200));
            let view = call_report(&rig.w)["meeting"].clone();
            assert_eq!(view["phase"], "joining", "the resolver's end and roster did not touch the session");
            assert_eq!((view["end"].clone(), view["people"].clone()), (Value::Null, json!([])));
            assert_eq!((steps_named(&rig.w, "resolver end"), steps_named(&rig.w, "resolver roster"), steps_named(&rig.w, "stale callback")), (1, 1, 0));
            let (call_end, call_roster) = (link(&subscribe, &["conversationRequest", "links", "conversationEnd"]), link(&subscribe, &["conversationRequest", "roster", "rosterUpdate"]));
            assert_ne!((&end, &roster), (&call_end, &call_roster), "the resolver has links and a roster link of its own");
            let scope = scope_of(&rig.w);
            assert!(rig.w.e.is_resolver(scope, &end) && rig.w.e.is_resolver(scope, &roster) && rig.w.e.accepts(scope, &end));
            assert!(!rig.w.e.is_resolver(scope, &call_end) && !rig.w.e.is_resolver(scope, &call_roster), "the subscription's are the call's");
            svc.release("/controller");
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            assert_eq!(svc.seen("/conversations").len(), 2, "the subscribe and the join followed the resolve");
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby", "the join answer leaves the client in the lobby");
            let own = callback(&rig.w, "conversation/conversationEnd", &json!({ "conversationEnd": { "reason": "closed" } }));
            assert_eq!(deliver(&mut rig, own).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "ended", "an end on the links of the call still ends it");
        })
        .await;
    }

    #[tokio::test]
    async fn the_acknowledgement_of_a_media_answer_of_a_meeting_call_does_not_hold_the_loop() {
        in_local(async {
            let (mut rig, svc, _env) = joined(TestEnv::on, true).await;
            svc.answer("/ack", 200, &json!({}));
            svc.hold("/ack");
            let body = json!({ "mediaAnswer": { "sender": { "endpointId": "ep-1" }, "mediaContent": { "blob": "v=0 early answer" }, "links": { "mediaAcknowledgement": svc.url("/ack") } } });
            let mut req = callback(&rig.w, "call/mediaAnswer", &body);
            req.generation = socket_of(&rig.w);
            let id = req.id;
            // `feed` fails the test when the request is not handled within 2 s: the parked acknowledgement must not hold it
            feed(&mut rig.w, req).await;
            assert_eq!(trouter_status(&rig, id).await, Some(200));
            settled("the acknowledgement is parked", || svc.seen("/ack").len() == 1).await;
            rig.w.run(&op_of(2, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true, "a command is answered while the acknowledgement is parked");
            assert_eq!(svc.seen("/ack").len(), 1);
            svc.release("/ack");
        })
        .await;
    }

    #[tokio::test]
    async fn hang_up_during_acquisition_answers_at_once_and_closes_what_was_staged_once() {
        in_local(async {
            let peer = LocalHub::start().await;
            let svc = MeetingService::start().await;
            answers(&svc);
            let hub = Arc::new(Hub::connect(&peer.url, None).await.expect("a loopback hub"));
            settled("the hub opened", || peer.words() == ["open", "channels", "demand 1"]).await;
            let mut rig = new_rig_with(Some(offline_http())).await;
            let (open, gate) = watch::channel(false);
            let env = with_env(&mut rig, TestEnv { gate: Some(gate), hub: Some(hub), ..TestEnv::on(&svc) });
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the acquisition is parked", || env.entered.load(Ordering::SeqCst) == 1).await;
            let begun = Instant::now();
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            assert!(begun.elapsed() < Duration::from_secs(1), "the hang-up did not wait for the acquisition");
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "cancelled");
            open.send_replace(true);
            ticked_out(&mut rig.w).await;
            settled("the media was closed", || env.script.count("close") == 1).await;
            settled("the hub was released and closed", || peer.words().ends_with(&["demand 0", "close"])).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(env.script.count("close"), 1, "the media is closed once");
            assert_eq!(peer.words(), ["open", "channels", "demand 1", "demand 0", "close"], "the hub is closed once");
            assert!(svc.seen("/conversations").is_empty() && svc.seen("/controller").is_empty(), "no POST was made");
            assert!(rig.w.call.is_none() && rig.w.teardown.is_none(), "the teardown ended and the record was dropped");
        })
        .await;
    }

    #[tokio::test]
    async fn hang_up_during_the_resolve_waits_for_the_post_within_the_cancel_wait_and_leaves_the_resolver_once() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            let mut rig = new_rig_with(Some(offline_http())).await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the resolve is parked", || svc.seen("/conversations").len() == 1).await;
            let begun = Instant::now();
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            assert!(begun.elapsed() < Duration::from_secs(1), "the hang-up answers at once");
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "cancelled");
            assert_eq!(svc.seen("/resolver/leave").len(), 0, "nothing to leave while the resolve is out");
            svc.release("/conversations");
            settled("the resolver was left", || svc.seen("/resolver/leave").len() == 1).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(leaves_of(&svc), (1, 0, 0));
            assert_eq!((svc.seen("/conversations").len(), svc.seen("/controller").len()), (1, 0), "no subscribe and no join");
        })
        .await;
    }

    #[tokio::test]
    async fn resolve_subscribe_and_join_failures_end_with_their_words_and_leave_what_exists_once() {
        in_local(async {
            struct Case {
                label: &'static str,
                code: bool,
                expect: &'static str,
                set: Vec<(&'static str, u16, Value)>,
                dead: bool,
                dead_controller: bool,
                end: &'static str,
                leaves: (usize, usize),
            }
            let case = |label, code, expect, set, end, leaves| Case { label, code, expect, set, dead: false, dead_controller: false, end, leaves };
            let (resolve, subscribe) = ("/conversations#resolve", "/conversations#subscribe");
            let other_thread = "19:meeting_b3RoZXI@thread.v2";
            let mut cases = vec![
                case("a resolve 404", true, "", vec![(resolve, 404, json!({}))], "not-found", (0, 0)),
                case("a resolve answer with no target", true, "", vec![(resolve, 200, json!({}))], "not-found", (0, 0)),
                case("a resolve 403", true, "", vec![(resolve, 403, json!({}))], "refused", (0, 0)),
                case("a resolve 500", true, "", vec![(resolve, 500, json!({}))], "error", (0, 0)),
                case("a subscribe 403 after a resolve", true, "", vec![(subscribe, 403, json!({}))], "refused", (1, 0)),
                case("a join 403 after a resolve", true, "", vec![("/controller", 403, json!({}))], "refused", (1, 1)),
                case("a subscribe 403 by ids", false, THREAD, vec![(subscribe, 403, json!({}))], "refused", (0, 0)),
                case("a join 500 by ids", false, THREAD, vec![("/controller", 500, json!({}))], "error", (0, 1)),
                case("a subscription that names another thread", false, other_thread, vec![], "mismatch", (0, 1)),
            ];
            cases.push(Case { dead: true, ..case("a service that is not there", true, "", vec![], "error", (0, 0)) });
            cases.push(Case { dead: true, ..case("a subscribe that cannot reach the service", false, THREAD, vec![], "error", (0, 0)) });
            cases.push(Case { dead_controller: true, ..case("a join that cannot reach the controller", false, THREAD, vec![], "error", (0, 1)) });
            cases.push(Case { dead_controller: true, ..case("a join that cannot reach the controller after a resolve", true, "", vec![], "error", (1, 1)) });
            let mut rig = new_rig_with(Some(offline_http())).await;
            for (n, c) in cases.into_iter().enumerate() {
                let svc = MeetingService::start().await;
                answers(&svc);
                for (key, status, body) in &c.set {
                    svc.answer(key, *status, body);
                }
                if c.dead_controller {
                    let mut subscribed = svc.subscribed_answer();
                    subscribed["conversationController"] = json!("http://127.0.0.1:1/controller");
                    svc.answer(subscribe, 201, &subscribed);
                }
                let mut env = TestEnv::on(&svc);
                if c.dead {
                    env.url = "http://127.0.0.1:1/x".into();
                }
                with_env(&mut rig, env);
                rig.w.call = None;
                let id = 10 + n as u64;
                let (target, expect) = if c.code { (code_json(), None) } else { (ids_json(), Some(c.expect)) };
                rig.w.run(&join_op(id, if c.code { "link" } else { "chat" }, target, expect, None)).await;
                assert_eq!(reply(&mut rig).await, json!({ "command": id, "ok": true }), "{}", c.label);
                collected(&mut rig.w, c.label, |call| call.state == State::Ended).await;
                assert_eq!(meeting_of(&rig.w).session.end().map(End::word), Some(c.end), "{}", c.label);
                assert_eq!(call_report(&rig.w)["meeting"]["end"], c.end, "{}", c.label);
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(leaves_of(&svc), (c.leaves.0, c.leaves.1, 0), "{}: the leaves of the resolver and of what exists", c.label);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_worker_announces_its_join_capability_once_in_its_readiness_message_and_keeps_its_stage() {
        in_local(async {
            assert_eq!(ready_message(), json!({ "stage": "worker-ready", "caps": ["join"] }));
            let rig = new_rig().await;
            let (ended, _w) = play_with(rig, true, |mut h| async move {
                h.sync().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                h.sync().await;
                while let Ok(v) = h.from_worker.try_recv() {
                    h.log.push(v);
                }
                let staged: Vec<&Value> = h.log.iter().filter(|m| m.get("stage").is_some()).collect();
                assert_eq!(staged.len(), 1, "one message with a stage");
                assert_eq!(h.log.first(), Some(&ready_message()), "and it is the first");
                let mut keys: Vec<&String> = staged[0].as_object().expect("object").keys().collect();
                keys.sort();
                assert_eq!(keys, ["caps", "stage"]);
            })
            .await;
            assert!(!ended);
        })
        .await;
    }

    // The worker follows a meeting and tears it down.

    /// The rig of a meeting call: the account of the endpoint is the client of the synthetic roster.
    async fn meeting_rig() -> Rig {
        new_rig_as(Some(offline_http()), OWN.rsplit(':').next()).await
    }

    /// Limits shortened to real tens of milliseconds, so that a teardown runs out of its deadline inside a test.
    fn quick_limits(wait_ms: u64, leave_ms: u64, teardown_ms: u64) -> JoinLimits {
        let ms = Duration::from_millis;
        JoinLimits { cancel_wait: ms(wait_ms), leave: ms(leave_ms), media_close: ms(leave_ms), teardown: ms(teardown_ms), endpoint_stop: ms(100), ..JoinLimits::default() }
    }

    /// Ticks the worker, as its loop does, until the call is in the record and the record has ended.
    async fn ticked_out(w: &mut Worker) {
        for _ in 0..1200 {
            w.tick().await;
            if w.call.is_none() && w.teardown.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the teardown did not end in 6 s");
    }

    /// `done` holds within `secs`.
    async fn within(secs: u64, what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..secs * 200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("not in {secs} s: {what}");
    }

    fn scope_of(w: &Worker) -> Scope {
        let meeting = w.call.as_ref().and_then(|c| c.meeting.as_ref()).or_else(|| w.teardown.as_ref().and_then(|t| t.call.meeting.as_ref()));
        meeting.expect("a meeting call").scope
    }

    /// A callback of `kind` on a link issued to the call, with `body`.
    fn callback(w: &Worker, kind: &str, body: &Value) -> Request {
        Request::arriving(next_id(), 1, &w.e.link_in(scope_of(w), kind), &body.to_string())
    }

    /// The generation of the socket the endpoint is on now: the local Trouter names its n-th connection `https://s/v4/f/<n>/`,
    /// and the supervisor counts its sockets the same way.
    pub(super) fn socket_of(w: &Worker) -> u64 {
        w.e.trouter.surl().trim_end_matches('/').rsplit('/').next().and_then(|n| n.parse().ok()).unwrap_or(1)
    }

    /// The callback is answered and acted on; the status the worker answered it with. An answer goes out only on the socket that
    /// delivered the request, so the request is stamped with the socket the endpoint is on when it is delivered; the rig does not
    /// declare its socket silent within a minute (`started_calm`), so no reconnect comes between the delivery and the answer.
    async fn deliver(rig: &mut Rig, mut req: Request) -> Option<u16> {
        req.generation = socket_of(&rig.w);
        let id = req.id;
        feed(&mut rig.w, req).await;
        trouter_status(rig, id).await
    }

    /// The body the worker answered the Trouter request `id` with.
    async fn trouter_body(rig: &Rig, id: u64) -> Option<Value> {
        for _ in 0..600 {
            let body = rig._trouter.frames.lock().expect("frames").iter().find_map(|f| {
                let v: Value = serde_json::from_str(f.strip_prefix("3:::")?).ok()?;
                (v["id"].as_u64() == Some(id)).then(|| v["body"].as_str().map(String::from)).flatten()
            });
            if let Some(body) = body {
                return serde_json::from_str(&body).ok();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        None
    }

    fn roster_case(id: &str) -> Value {
        let file: Value = serde_json::from_str(include_str!("meeting/roster.json")).expect("roster.json");
        file["cases"].as_array().expect("cases").iter().find(|c| c["id"].as_str().is_some_and(|i| i.starts_with(id))).expect("the case").clone()
    }

    /// The body of an acceptance with `blob` as its answer, from the lobby or not, with an interval when given.
    fn acceptance_of(blob: &str, lobby: bool, interval: Option<u64>) -> Value {
        let mut a = json!({ "callAcceptance": { "mediaContent": { "blob": blob } } });
        if lobby {
            a["callAcceptance"]["controllerName"] = json!("lobby");
        }
        if let Some(interval) = interval {
            a["callAcceptance"]["callKeepAliveInterval"] = json!(interval);
        }
        a
    }

    fn steps_named(w: &Worker, name: &str) -> usize {
        w.call.as_ref().expect("call").report.steps().iter().filter(|s| s.1 == name).count()
    }

    /// A meeting call whose join answered, on a service that answers everything: the rig, the service and the environment.
    /// `lobby` is where the join answer leaves the client.
    async fn joined(make: impl FnOnce(&MeetingService) -> TestEnv, lobby: bool) -> (Rig, MeetingService, Arc<TestEnv>) {
        joined_with(JoinLimits::default(), make, lobby).await
    }

    /// `joined` with the limits the join starts with: the session takes its copy when the join command runs.
    async fn joined_with(limits: JoinLimits, make: impl FnOnce(&MeetingService) -> TestEnv, lobby: bool) -> (Rig, MeetingService, Arc<TestEnv>) {
        let svc = MeetingService::start().await;
        answers(&svc);
        svc.answer("/controller", 200, &svc.joined_answer(lobby));
        let mut rig = meeting_rig().await;
        rig.w.join_limits = limits;
        let env = with_env(&mut rig, make(&svc));
        rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
        assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": true }));
        collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
        (rig, svc, env)
    }

    /// An environment whose media answers one re-offer of the far end with a hold.
    fn reoffering(svc: &MeetingService) -> TestEnv {
        TestEnv { script: Script::new().reoffer(Ok(Reanswer { ngc: "ANSWER".into(), hold: Hold::Remote, sending: false })), ..TestEnv::on(svc) }
    }

    /// A re-offer of the far end on a link issued to the call, answered on `lsvc`.
    fn reoffer_on(w: &Worker, lsvc: &LocalCallService) -> Request {
        let body = json!({ "mediaRenegotiation": {
            "mediaContent": { "blob": offer_ngc("inactive", false), "newOffer": false, "isTwoPartyToMultiPartyEscalation": false },
            "links": { "mediaAnswer": lsvc.link("mediaAnswer"), "rejection": lsvc.link("rejection") },
        }});
        callback(w, "call/mediaRenegotiation", &body)
    }

    fn state_posts(svc: &MeetingService) -> Vec<bool> {
        svc.seen("/joined/state")
            .iter()
            .map(|p| serde_json::from_str::<Value>(&p.body).expect("json")["endpointState"]["state"]["isMuted"].as_bool().expect("a mute value"))
            .collect()
    }

    #[tokio::test]
    async fn early_events_before_the_join_answer_are_applied_in_arrival_order() {
        in_local(async {
            let case = roster_case("S2");
            let steps = case["steps"].as_array().expect("steps");
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = meeting_rig().await;
            let env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            collected(&mut rig.w, "the media reached the call", |c| c.media.is_some()).await;
            let roster = callback(&rig.w, "conversation/rosterUpdate", &steps[1]["body"]);
            assert_eq!(deliver(&mut rig, roster).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby", "the roster moved the phase before the join answer");
            let acceptance = callback(&rig.w, "call/acceptance", &steps[2]["body"]);
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the early answer was applied", |c| c.meeting.as_ref().is_some_and(|m| m.session.applied())).await;
            assert_eq!(env.applied.load(Ordering::SeqCst), 1);
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby", "the lobby acceptance came before the join answer too");
            let mut answer = svc.joined_answer(true);
            answer["roster"] = steps[3]["snapshot"].clone();
            svc.answer("/controller", 200, &answer);
            svc.release("/controller");
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            let meeting = call_report(&rig.w)["meeting"].clone();
            assert_eq!((&meeting["phase"], &meeting["count"], &meeting["waiting"]), (&json!("lobby"), &json!(2), &json!(1)));
            let mut names: Vec<&str> = meeting["people"].as_array().expect("people").iter().filter_map(|p| p["name"].as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["Hana Example", "Jon Example"], "the older snapshot did not undo the newer delta");
            rig.clock.advance(Duration::from_secs(60));
            rig.w.collect_meeting();
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby", "the acceptance of t 2 satisfied the clock");
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting));
        })
        .await;
    }

    #[tokio::test]
    async fn an_end_before_the_join_answer_ends_the_call_and_the_late_result_is_closed_unused() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = meeting_rig().await;
            let env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            collected(&mut rig.w, "the media reached the call", |c| c.media.is_some()).await;
            let roster = callback(&rig.w, "conversation/rosterUpdate", &delta(2, &[(OWN, waiting("Sam", 2))]));
            assert_eq!(deliver(&mut rig, roster).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby");
            let end = callback(&rig.w, "call/end", &json!({ "callEnd": { "code": 0, "subCode": 5300 } }));
            assert_eq!(deliver(&mut rig, end).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "denied");
            svc.release("/controller");
            settled("the join task returned", || !meeting_of(&rig.w)._task.running()).await;
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 0), "nothing of the joined conversation is left");
            assert_eq!(env.script.count("close"), 1, "the staged media was closed once");
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0]["end"], "meeting denied");
        })
        .await;
    }

    #[tokio::test]
    async fn hang_up_during_the_join_post_leaves_once_when_the_post_completes_within_the_cancel_wait() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            svc.release("/controller");
            settled("the join task returned", || !meeting_of(&rig.w)._task.running()).await;
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 1, 0), "one leave, to the subscription, and none to anything else");
            let body: Value = serde_json::from_str(&svc.seen("/subscription/leave")[0].body).expect("json");
            assert_eq!(body["callTransactionEnd"]["code"], 487, "the cancel body");

            // a code join: the resolve POST is held, the hang-up and a tick come, the POST is released
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the resolve POST is parked", || svc.seen("/conversations").len() == 1).await;
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            rig.w.tick().await;
            assert!(rig.w.call.is_none() && rig.w.teardown.is_some(), "the tick ended the call and cleared it");
            svc.release("/conversations");
            settled("the resolver was left", || svc.seen("/resolver/leave").len() == 1).await;
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (1, 0, 0), "exactly one leave reached the resolver link");
            assert_eq!(svc.seen("/conversations").len(), 1, "no subscribe and no join");
        })
        .await;
    }

    #[tokio::test]
    async fn a_join_post_that_outlives_the_cancel_wait_is_abandoned_and_reported_not_counted_as_left() {
        in_local(async {
            // the record holds the join task: it keeps the cancel wait it started with (6 s), so its POST is still out when the first
            // tick has moved the call into the record, and a record is finalized by a tick and by nothing else
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the POST is parked", || svc.seen("/conversations").len() == 1).await;
            rig.w.join_limits = quick_limits(80, 5000, 10_000);
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            let begun = Instant::now();
            rig.w.tick().await;
            assert!(rig.w.call.is_none());
            let owned = |w: &Worker| w.teardown.as_ref().is_some_and(|t| t.call.meeting.as_ref().is_some_and(|m| m._task.running()));
            assert!(owned(&rig.w), "the record holds the join task, which still waits for its POST");
            // every later tick keeps it; a drop of the task would end the drain at once, before its cancel wait (80 ms) is over
            for _ in 0..40 {
                rig.w.tick().await;
                if rig.w.teardown.as_ref().is_none_or(|t| t.done()) {
                    assert!(begun.elapsed() >= Duration::from_millis(60), "the drain ended before its cancel wait: a later tick dropped the join task");
                    break;
                }
                assert!(owned(&rig.w), "a later tick dropped the join task while the drain was running");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(left_of(&reports[0]), "0 left, 0 failed, 1 abandoned");
            assert_eq!(leaves_of(&svc), (0, 0, 0), "no leave was made or claimed");
            assert_eq!(rig.clock.now(), rig.clock.base, "the worker clock never moved");

            // the POST outlives the cancel wait of the task itself (80 ms): the same count, whichever of the task and the drain gets there first
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            let mut rig = meeting_rig().await;
            rig.w.join_limits = quick_limits(80, 80, 240);
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the POST is parked", || svc.seen("/conversations").len() == 1).await;
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(left_of(&reports[0]), "0 left, 0 failed, 1 abandoned");
            assert_eq!(leaves_of(&svc), (0, 0, 0));
            assert_eq!(rig.clock.now(), rig.clock.base, "the worker clock never moved");
        })
        .await;
    }

    #[tokio::test]
    async fn the_microphone_is_silent_until_admission_and_a_confirmed_unmute() {
        in_local(async {
            // the service refuses the unmute: three retries, then the report says so; the retry wait is shortened to tens of ms
            let retry = JoinLimits { mute_retry: Duration::from_millis(30), ..JoinLimits::default() };
            let (mut rig, svc, _env) = joined_with(retry, TestEnv::on, true).await;
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby");
            svc.answer("/joined/state", 500, &json!({}));
            rig.w.run(&op_of(2, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            assert_eq!(call_report(&rig.w)["muted"], false, "the wish is recorded");
            assert!(media_of(&rig.w).muted.load(Ordering::SeqCst), "silent in the lobby");
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the answer was applied", |c| c.meeting.as_ref().is_some_and(|m| m.session.applied())).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(media_of(&rig.w).muted.load(Ordering::SeqCst), "silent with the answer applied and the client in the lobby");
            assert!(svc.seen("/joined/state").is_empty(), "no state POST in the lobby");
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "in");
            settled("the wish is posted at admission", || svc.seen("/joined/state").len() == 1).await;
            assert_eq!(state_posts(&svc), [false]);
            let rig_w = &mut rig.w;
            within(3, "the report says unmute refused", || {
                rig_w.collect_meeting();
                rig_w.call.as_ref().is_some_and(|c| c.report.has_step("unmute refused", ""))
            })
            .await;
            assert_eq!(state_posts(&svc), [false; 4], "the first post and three retries");
            assert!(media_of(&rig.w).muted.load(Ordering::SeqCst), "a refused unmute keeps the media muted");
            assert_eq!(call_report(&rig.w)["muted"], true, "the button shows muted again");
            // the service takes the next one
            svc.answer("/joined/state", 200, &json!({}));
            rig.w.run(&op_of(3, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            collected(&mut rig.w, "the confirmed unmute reached the media", |c| c.media.as_ref().is_some_and(|m| !m.muted.load(Ordering::SeqCst))).await;
            assert_eq!(state_posts(&svc).len(), 5);
            rig.w.run(&op_of(4, "mute", json!({ "on": true }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("a later mute posts at once", || svc.seen("/joined/state").len() == 6).await;
            assert!(media_of(&rig.w).muted.load(Ordering::SeqCst));

            // admission before the answer, and the lobby acceptance after it: silent until the answer is applied
            let (mut rig, svc, _env) = joined(TestEnv::on, true).await;
            rig.w.run(&op_of(2, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            settled("the wish is posted at admission", || svc.seen("/joined/state").len() == 1).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            rig.w.collect_meeting();
            assert!(media_of(&rig.w).muted.load(Ordering::SeqCst), "admitted and confirmed, but the answer is not applied");
            let late = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic late lobby answer", true, None));
            assert_eq!(deliver(&mut rig, late).await, Some(200));
            collected(&mut rig.w, "the answer was applied and the media unmuted", |c| c.media.as_ref().is_some_and(|m| !m.muted.load(Ordering::SeqCst))).await;
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "in", "a late lobby acceptance does not move the phase");
        })
        .await;
    }

    #[tokio::test]
    async fn leave_in_the_lobby_posts_the_cancel_body_and_in_the_meeting_the_ordinary_one() {
        in_local(async {
            for (lobby, word, code) in [(true, "cancelled", 487_i64), (false, "left", 0_i64)] {
                let (mut rig, svc, _env) = joined(TestEnv::on, lobby).await;
                rig.w.run(&op_of(2, "hangup", json!({}))).await;
                assert_eq!(reply(&mut rig).await["ok"], true, "{word}");
                assert_eq!(call_report(&rig.w)["meeting"]["end"], word);
                ticked_out(&mut rig.w).await;
                assert_eq!(leaves_of(&svc), (0, 0, 1), "{word}: one leave, on the link of the joined conversation");
                let body: Value = serde_json::from_str(&svc.seen("/joined/leave")[0].body).expect("json");
                assert_eq!(body["callTransactionEnd"]["code"], code, "{word}");
                assert_eq!(written(&rig.dir)[0]["end"], format!("meeting {word}"));
            }
        })
        .await;
    }

    /// Plays the steps of a session case of the data through the callbacks of the worker, the join POST held until the step
    /// that answers it, and checks the `session`, `session_view` and `phone_event` keys it expects.
    async fn replay(id: &str) -> (Rig, MeetingService) {
        let case = roster_case(id);
        let svc = MeetingService::start().await;
        answers(&svc);
        svc.hold("/controller");
        let mut rig = meeting_rig().await;
        let _env = with_env(&mut rig, TestEnv::on(&svc));
        for step in case["steps"].as_array().expect("steps") {
            let label = format!("{id} step {}", step["n"]);
            match step["op"].as_str().expect("an op") {
                "command_join" => {
                    rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
                    assert_eq!(reply(&mut rig).await["ok"], true, "{label}");
                    settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
                    collected(&mut rig.w, "the media reached the call", |c| c.media.is_some()).await;
                }
                op @ ("acceptance" | "roster_update" | "remote_end") => {
                    let kind = match op {
                        "acceptance" => "call/acceptance",
                        "roster_update" => "conversation/rosterUpdate",
                        _ => "call/end",
                    };
                    let req = callback(&rig.w, kind, &step["body"]);
                    assert_eq!(deliver(&mut rig, req).await, Some(200), "{label}");
                }
                "join_post_ok_with_snapshot" => {
                    let mut answer = svc.joined_answer(true);
                    answer["roster"] = step["snapshot"].clone();
                    svc.answer("/controller", 200, &answer);
                    svc.release("/controller");
                    collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
                }
                "tick" => rig.w.collect_meeting(),
                other => panic!("{label}: {other} is not played"),
            }
            let want = &step["expect"];
            if let Some(view) = want.get("session_view") {
                assert_eq!(&call_report(&rig.w)["meeting"], view, "{label}: the view of the ended session");
            }
            if let Some(event) = want.get("phone_event") {
                assert_eq!(call_report(&rig.w)["meeting"]["end"], event["end"], "{label}: the end word of the phone event");
            }
            let session = &meeting_of(&rig.w).session;
            for (key, value) in want["session"].as_object().into_iter().flatten() {
                match key.as_str() {
                    "phase" => assert_eq!(Some(session.phase().word()), value.as_str(), "{label} phase"),
                    "end" => assert_eq!(session.end().map(End::word), value.as_str(), "{label} end"),
                    "answered" => assert_eq!(Some(session.answered()), value.as_bool(), "{label} answered"),
                    "ended" => assert_eq!(Some(session.phase() == Phase::Ended), value.as_bool(), "{label} ended"),
                    _ => {}
                }
            }
        }
        (rig, svc)
    }

    #[tokio::test]
    async fn a_denial_a_removal_and_a_meeting_end_end_the_call_with_their_words_and_leave_nothing_of_the_joined_conversation() {
        in_local(async {
            for (id, word) in [("S4", "removed"), ("S5", "denied")] {
                let (mut rig, svc) = replay(id).await;
                ticked_out(&mut rig.w).await;
                assert_eq!(leaves_of(&svc), (0, 0, 0), "{id}: nothing of the joined conversation is left");
                assert_eq!(written(&rig.dir)[0]["end"], format!("meeting {word}"), "{id}");
            }
            // a conversationEnd with no integer code reads as ended
            let (mut rig, svc, _env) = joined(TestEnv::on, false).await;
            let end = callback(&rig.w, "conversation/conversationEnd", &json!({ "conversationEnd": { "reason": "closed" } }));
            assert_eq!(deliver(&mut rig, end).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "ended");
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 0));
        })
        .await;
    }

    #[tokio::test]
    async fn callbacks_are_accepted_only_on_links_issued_to_this_call_by_kind() {
        in_local(async {
            let lsvc = LocalCallService::start().await;
            let (mut rig, svc, _env) = joined(reoffering, false).await;
            rig.w.join_limits = quick_limits(200, 300, 600);
            let scope = scope_of(&rig.w);
            // the links an acceptance hands back are issued to the call: a re-offer on one of them is processed
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic answer", false, None));
            let id = acceptance.id;
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            let granted = trouter_body(&rig, id).await.expect("the answer to an acceptance carries links");
            let renegotiation = granted["callAcceptanceAcknowledgement"]["links"]["mediaRenegotiation"].as_str().expect("a link").to_string();
            assert!(rig.w.e.accepts(scope, &renegotiation), "the acknowledgement links are recorded in the scope of the call");
            collected(&mut rig.w, "the answer was applied", |c| c.state == State::Connected).await;
            let offer = json!({ "mediaRenegotiation": {
                "mediaContent": { "blob": offer_ngc("inactive", false), "newOffer": false, "isTwoPartyToMultiPartyEscalation": false },
                "links": { "mediaAnswer": lsvc.link("mediaAnswer"), "rejection": lsvc.link("rejection") },
            }});
            let req = Request::arriving(next_id(), 1, &renegotiation, &offer.to_string());
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            posted(&lsvc, "mediaAnswer", 1).await;
            outcome(&mut rig.w).await;
            // the acknowledgement link of that attempt is issued to the call
            let ack = lsvc.posts("mediaAnswer")[0]["mediaAnswer"]["links"]["mediaAcknowledgement"].as_str().expect("an acknowledgement link").to_string();
            assert!(rig.w.e.accepts(scope, &ack));
            let req = Request::arriving(next_id(), 1, &ack, "{}");
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            // a keepalive roster link: the keepalive is due after 35 minutes
            rig.clock.advance(Duration::from_secs(36 * 60));
            rig.w.tick().await;
            settled("a keepalive was sent", || svc.seen("/subscription/notify").len() == 1).await;
            let sent: Value = serde_json::from_str(&svc.seen("/subscription/notify")[0].body).expect("json");
            let roster_link = sent["roster"]["rosterUpdate"].as_str().expect("a roster link").to_string();
            let before = steps_named(&rig.w, "roster");
            let req = Request::arriving(next_id(), 1, &roster_link, &delta(5, &[("8:orgid:synthetic-zed", member("Zed", 5))]).to_string());
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            assert_eq!(steps_named(&rig.w, "roster"), before + 1, "the roster update on the keepalive link was processed");
            // the links rebuilt at a reconnect
            rig.w.on_link(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true });
            settled("the reconnect keepalive was sent", || svc.seen("/subscription/notify").len() == 2).await;
            let sent: Value = serde_json::from_str(&svc.seen("/subscription/notify")[1].body).expect("json");
            let rebuilt = sent["links"]["conversationUpdate"].as_str().expect("a rebuilt link").to_string();
            assert!(rig.w.e.accepts(scope, &rebuilt), "the relink mints in the scope of the call");
            let req = Request::arriving(next_id(), 1, &rebuilt, "{}");
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            assert_eq!(steps_named(&rig.w, "stale callback"), 0, "everything above was issued to this call");
            // a tag of an earlier call, an unknown tag and a recorded tag of the wrong kind
            let earlier = rig.w.e.new_scope();
            let foreign = rig.w.e.link_in(earlier, "conversation/rosterUpdate");
            let known = rig.w.e.link_in(scope, "conversation/rosterUpdate");
            let wrong_kind = known.replace("conversation/rosterUpdate/", "call/end/");
            let unknown = "https://s/v4/f/1/callAgent/agent/deadbeef/conversation/rosterUpdate/".to_string();
            for (n, url) in [foreign, unknown, wrong_kind].into_iter().enumerate() {
                let req = Request::arriving(next_id(), 1, &url, &json!({ "callEnd": { "code": 0, "subCode": 5000 } }).to_string());
                assert_eq!(deliver(&mut rig, req).await, Some(200));
                assert_eq!(steps_named(&rig.w, "stale callback"), n + 1, "answered 200, ignored and counted");
            }
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "in", "none of them ended the call");
            // while the teardown runs a known tag is answered 200 and the ended session does not change
            svc.hold("/joined/leave");
            rig.w.run(&op_of(9, "hangup", json!({}))).await;
            assert_eq!(sent_to(&mut rig, 9).await.expect("the answer")["ok"], true);
            rig.w.tick().await;
            assert!(rig.w.call.is_none() && rig.w.teardown.is_some());
            let req = Request::arriving(next_id(), 1, &known, &delta(7, &[("8:orgid:synthetic-ivan", member("Ivan", 7))]).to_string());
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            let record = rig.w.teardown.as_ref().expect("the record");
            let meeting = record.call.meeting.as_ref().expect("a meeting");
            assert_eq!((meeting.session.phase(), meeting.session.end()), (Phase::Ended, Some(End::Left)));
            assert_eq!(meeting.session.view()["people"], json!([]), "the ended session did not change");
            svc.release("/joined/leave");
            ticked_out(&mut rig.w).await;
            // after the finalization the scope is retired: answered 200, not applied, and the report is as it was
            let finished = written(&rig.dir);
            assert_eq!(finished.len(), 1);
            let req = Request::arriving(next_id(), 1, &known, &delta(8, &[("8:orgid:synthetic-ivan", member("Ivan", 8))]).to_string());
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            assert!(rig.w.call.is_none() && !rig.w.e.accepts(scope, &known));
            assert_eq!(written(&rig.dir), finished, "the finalized report did not change");

            // an ordinary call has no scope and no filter
            let (mut ordinary, _lsvc) = rig_with_fake_call(Script::new()).await;
            feed(&mut ordinary.w, Request::arriving(next_id(), 1, "https://s/callAgent/c/zzzz0000/call/end/", "{}")).await;
            assert_eq!(ordinary.w.call.as_ref().expect("call").ended.as_deref(), Some("remote end"));
        })
        .await;
    }

    #[tokio::test]
    async fn no_acceptance_a_forgotten_lobby_and_a_failed_answer_end_with_their_words() {
        in_local(async {
            // the roster admitted the client and no usable acceptance came in 45 s
            let (mut rig, svc, _env) = joined(TestEnv::on, false).await;
            rig.clock.advance(Duration::from_secs(45));
            rig.w.collect_meeting();
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "timeout");
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 1), "timeout without an acceptance: one leave");
            assert_eq!(written(&rig.dir)[0]["end"], "meeting timeout");
            // a lobby older than 30 minutes
            let (mut rig, svc, _env) = joined(TestEnv::on, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            rig.clock.advance(Duration::from_secs(30 * 60));
            rig.w.collect_meeting();
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "timeout");
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 1), "a forgotten lobby: one leave");
            assert_eq!(written(&rig.dir)[0]["end"], "meeting timeout");
            // an answer that cannot be applied
            let (mut rig, svc, _env) = joined(|svc| TestEnv { answer_fails: true, ..TestEnv::on(svc) }, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the answer failed", |c| c.state == State::Ended).await;
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "media");
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 1), "a failed answer: one leave");
            assert_eq!(written(&rig.dir)[0]["end"], "meeting media");
        })
        .await;
    }

    #[tokio::test]
    async fn stop_during_a_join_ends_inside_the_shortened_budget() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            svc.hold("/subscription/leave");
            let mut rig = meeting_rig().await;
            let limits = quick_limits(80, 80, 200);
            rig.w.join_limits = limits;
            let env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            let begun = Instant::now();
            rig.w.stop().await;
            let took = begun.elapsed();
            // the default limits would hold stop for 11 s (the held POST and leave): any bound below that tells the shortened ones
            assert!(took < limits.stop_budget() + Duration::from_secs(3), "stop took {took:?}");
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1, "the report was written once");
            assert_eq!(left_of(&reports[0]), "0 left, 0 failed, 2 abandoned", "the POST and the leave that did not come back");
            assert_eq!(reports[0]["end"], "meeting cancelled");
            assert_eq!(rig.clock.now(), rig.clock.base, "no tick and no worker clock were involved");
            assert!(rig.w.call.is_none() && rig.w.teardown.is_none());
            settled("no task holds the environment any more", || Arc::strong_count(&env) == 2).await;
            assert!(rig.w.registering.is_none() && rig.w.asking.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn the_teardown_outlives_the_call_row_and_refuses_overlapping_starts() {
        in_local(async {
            for phase in ["joining", "resolving", "lobby", "in"] {
                let svc = MeetingService::start().await;
                answers(&svc);
                svc.answer("/controller", 200, &svc.joined_answer(phase == "lobby"));
                let (open, gate) = watch::channel(false);
                let mut rig = meeting_rig().await;
                let env = with_env(&mut rig, TestEnv { gate: (phase == "joining").then_some(gate), ..TestEnv::on(&svc) });
                let op = if phase == "resolving" {
                    svc.hold("/conversations");
                    join_op(1, "link", code_json(), None, None)
                } else {
                    join_op(1, "chat", ids_json(), Some(THREAD), None)
                };
                rig.w.run(&op).await;
                assert_eq!(reply(&mut rig).await["ok"], true, "{phase}");
                // the join task keeps the limits it started with; the drain of the record gets the short ones
                rig.w.join_limits = quick_limits(400, 200, 600);
                match phase {
                    "joining" => settled("the acquisition is parked", || env.entered.load(Ordering::SeqCst) == 1).await,
                    "resolving" => settled("the resolve POST is parked", || svc.seen("/conversations").len() == 1).await,
                    _ => collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await,
                }
                let known = callback(&rig.w, "conversation/rosterUpdate", &delta(9, &[("8:orgid:synthetic-ivan", member("Ivan", 9))]));
                rig.w.run(&op_of(2, "hangup", json!({}))).await;
                assert_eq!(reply(&mut rig).await["ok"], true, "{phase}");
                rig.w.tick().await;
                assert!(rig.w.call.is_none() && rig.w.teardown.is_some(), "{phase}: the row is gone and the record holds the call");
                let mut ended = false;
                let inbox = &mut rig.from_worker;
                within(3, "the app saw the call end", || {
                    while let Ok(m) = inbox.try_recv() {
                        ended |= m["call"]["ended"] == true;
                    }
                    ended
                })
                .await;
                // overlapping starts are refused as busy
                let busy = |id: u64| json!({ "command": id, "ok": false, "error": "call already active" });
                rig.w.run(&join_op(3, "chat", ids_json(), Some(THREAD), None)).await;
                assert_eq!(sent_to(&mut rig, 3).await, Some(busy(3)), "{phase}: a second join");
                rig.w.run(&op_of(4, "call", json!({ "peer": "8:orgid:00000000-0000-4000-8000-000000000001" }))).await;
                assert_eq!(sent_to(&mut rig, 4).await, Some(busy(4)), "{phase}: an ordinary call");
                rig.w.run(&op_of(5, "answer", json!({ "since": 7 }))).await;
                assert_eq!(sent_to(&mut rig, 5).await, Some(busy(5)), "{phase}: an answer");
                assert!(matches!(rig.w.judge(&push(107, "call-9", "https://x/attach"), Instant::now()), Push::Skipped(line) if line.ends_with("busy")), "{phase}: a push");
                // the recycle decision waits for the record and the idle time starts again when it is dropped
                rig.w.idle_since = Instant::now().checked_sub(RECYCLE + Duration::from_secs(1)).expect("uptime");
                let idle = rig.w.idle_since.elapsed();
                assert!(!join::recycle_due(rig.w.call.is_none(), rig.w.teardown.is_none(), idle, RECYCLE), "{phase}: not recycled while the record exists");
                if phase == "resolving" {
                    svc.release("/conversations");
                    settled("the resolver was left after the tick", || svc.seen("/resolver/leave").len() == 1).await;
                }
                ticked_out(&mut rig.w).await;
                assert!(join::recycle_due(rig.w.call.is_none(), rig.w.teardown.is_none(), idle, RECYCLE), "{phase}: recycled once the record is dropped");
                assert!(rig.w.idle_since.elapsed() < Duration::from_secs(30), "{phase}: idle_since was reassigned at the drop");
                let expected = match phase {
                    "resolving" => (1, 0, 0),
                    "lobby" | "in" => (0, 0, 1),
                    _ => (0, 0, 0),
                };
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(leaves_of(&svc), expected, "{phase}");
                let reports = written(&rig.dir);
                assert_eq!(reports.len(), 1, "{phase}: one report");
                let names = step_names(&reports[0]);
                assert!(names.contains(&"left".to_string()) && names.last().map(String::as_str) == Some("end"), "{phase}: {names:?}");
                // the report is final: a callback on a known tag changes nothing
                assert_eq!(deliver(&mut rig, known).await, Some(200));
                assert_eq!(written(&rig.dir), reports, "{phase}");
                drop(open);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_meeting_call_is_reported_once_with_its_steps_and_without_secrets() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.answer("/controller", 200, &svc.joined_answer(true));
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            let usable = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, usable).await, Some(200));
            let empty = callback(&rig.w, "call/acceptance", &acceptance_of("", false, None));
            assert_eq!(deliver(&mut rig, empty).await, Some(200));
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3)), ("8:orgid:synthetic-zed", member("Zed", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            let end = callback(&rig.w, "call/end", &json!({ "callEnd": { "code": 0, "subCode": 5000 } }));
            assert_eq!(deliver(&mut rig, end).await, Some(200));
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            let order = ["join", "acquired", "resolved", "subscribed", "joined", "acceptance", "acceptance ignored", "admitted", "roster", "meeting-end", "left", "end"];
            assert_eq!(step_names(&reports[0]), order);
            let detail = |name: &str| reports[0]["steps"].as_array().expect("steps").iter().find(|s| s[1] == name).expect("a step")[2].clone();
            assert_eq!(detail("acceptance ignored"), "no usable answer");
            assert_eq!(detail("left"), "1 left, 0 failed, 0 abandoned", "the resolver, and nothing of the joined conversation after a removal");
            assert_eq!(detail("end"), "meeting removed");
            let text = serde_json::to_string(&reports[0]).expect("text");
            for secret in ["127.0.0.1", "http", "123456789012", "abc123", THREAD, TENANT, ORGANIZER, "Sam", "Zed", "Organizer", "synthetic"] {
                assert!(!text.contains(secret), "the report holds {secret}");
            }
            assert_eq!(reports[0]["peer"], "unknown");
            let mut keys: Vec<&String> = reports[0].as_object().expect("object").keys().collect();
            keys.sort();
            assert_eq!(keys, ["answered", "direction", "end", "group", "media", "peer", "since", "steps", "trouterLost", "video"], "the keys of a report are unchanged");

            // the end step reads `meeting <word>` for each of the eleven words, and is written once
            let words = [End::Left, End::Cancelled, End::Ended, End::Removed, End::Denied, End::NotFound, End::Mismatch, End::Refused, End::Media, End::Timeout, End::Error];
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.answer("/controller", 200, &svc.joined_answer(true));
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            for (n, end) in words.into_iter().enumerate() {
                let id = 20 + n as u64;
                rig.w.run(&join_op(id, "chat", ids_json(), Some(THREAD), None)).await;
                assert_eq!(sent_to(&mut rig, id).await.expect("the answer")["ok"], true, "{}", end.word());
                collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
                let call = rig.w.call.as_mut().expect("call");
                assert!(call.meeting.as_mut().expect("a meeting").session.fail(end).is_some());
                call.sync_meeting();
                ticked_out(&mut rig.w).await;
                let report = written(&rig.dir).pop().expect("a report");
                let ends: Vec<&Value> = report["steps"].as_array().expect("steps").iter().filter(|s| s[1] == "end").collect();
                assert_eq!(ends.len(), 1, "{}: the end step is written once", end.word());
                assert_eq!(ends[0][2], format!("meeting {}", end.word()));
                assert_eq!(report["end"], format!("meeting {}", end.word()));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_ordinary_call_is_unchanged() {
        in_local(async {
            let mut rig = new_rig().await;
            rig.w.call = Some(call_of(State::Connecting));
            rig.w.run(&op_of(1, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await, json!({ "command": 1, "ok": false, "error": "call not connected" }));
            let call = rig.w.call.as_ref().expect("call");
            assert!(call.report()["call"].get("meeting").is_none(), "no meeting key");
            assert!(call.meeting.is_none(), "no scope and no session");
            // a callback on any link is processed: only a meeting call filters
            rig.w.call = Some(call_of(State::Connected));
            feed(&mut rig.w, Request::arriving(next_id(), 1, "https://s/callAgent/c/zzzz0000/call/end/", "{}")).await;
            assert_eq!(rig.w.call.as_ref().expect("call").ended.as_deref(), Some("remote end"));
            rig.w.tick().await;
            assert!(rig.w.call.is_none() && rig.w.teardown.is_none(), "no teardown record");
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(step_names(&reports[0]), ["end"]);
        })
        .await;
    }

    #[tokio::test]
    async fn both_entries_run_the_worker_loop_over_ipc() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            let mut rig = meeting_rig().await;
            rig.w.join_limits = quick_limits(60, 60, 150);
            let (open, gate) = watch::channel(false);
            let _env = with_env(&mut rig, TestEnv { gate: Some(gate), ..TestEnv::on(&svc) });
            let (ended, w) = play(rig, |mut h| async move {
                for (n, (via, target, expect)) in [("chat", ids_json(), Some(THREAD)), ("link", code_json(), None)].into_iter().enumerate() {
                    h.log.clear();
                    let begun = Instant::now();
                    let mut id = 100;
                    loop {
                        id += 1;
                        h.send(Value::Object(join_op(id, via, target.clone(), expect, None)));
                        let answered = h.message("the answer to a join", |m| m.get("command") == Some(&json!(id))).await;
                        if answered["ok"] == true {
                            break;
                        }
                        assert!(n > 0, "the first join answers ok on its first try");
                        assert_eq!(answered["error"], "call already active", "a join is refused only while the record of the last one runs");
                        if begun.elapsed() > Duration::from_secs(3) {
                            panic!("the record of the first join was never collected by the loop");
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    h.message("the call message in joining", |m| m["call"]["meeting"]["phase"] == "joining").await;
                    let hangup = id + 500;
                    h.send(Value::Object(op_of(hangup, "hangup", json!({}))));
                    h.message("the hang-up answered", |m| m.get("command") == Some(&json!(hangup)) && m["ok"] == true).await;
                    h.message("the end word", |m| m["call"]["meeting"]["end"] == "cancelled").await;
                }
            })
            .await;
            assert!(!ended);
            assert!(w.call.is_none());
            drop(open);
        })
        .await;
    }

    /// How many sends of the keepalive reached the conversation of the meeting: `n` of them, and no more after a short wait.
    async fn sent(svc: &MeetingService, n: usize) {
        settled(&format!("{n} keepalive(s) sent"), || svc.seen("/subscription/notify").len() >= n).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(svc.seen("/subscription/notify").len(), n, "no keepalive beyond the {n} expected");
    }

    #[tokio::test]
    async fn the_meeting_keepalive_resets_on_send_and_relink_and_ordinary_calls_keep_their_clock() {
        in_local(async {
            let secs = Duration::from_secs;
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.answer("/controller", 200, &svc.joined_answer(true));
            let mut rig = meeting_rig().await;
            rig.clock.advance(secs(1000));
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            // an interval of 100 s: the period is 0.9 x 100 = 90 s, above the floor of 30 s that the period never goes under
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, Some(100)));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            rig.clock.advance(secs(89));
            rig.w.tick().await;
            sent(&svc, 0).await;
            rig.clock.advance(secs(1));
            rig.w.tick().await;
            sent(&svc, 1).await;
            rig.w.tick().await;
            sent(&svc, 1).await;
            rig.clock.advance(secs(89));
            rig.w.tick().await;
            sent(&svc, 1).await;
            rig.clock.advance(secs(1));
            rig.w.tick().await;
            sent(&svc, 2).await;
            // a reconnect partway through the next period: one immediate keepalive, then a full period from the relink
            rig.clock.advance(secs(40));
            rig.w.on_link(Link::Up { surl: "https://s/v4/f/9/".into(), reconnected: true });
            sent(&svc, 3).await;
            rig.w.tick().await;
            sent(&svc, 3).await;
            rig.clock.advance(secs(50));
            rig.w.tick().await;
            sent(&svc, 3).await;
            rig.clock.advance(secs(40));
            rig.w.tick().await;
            sent(&svc, 4).await;
            // the same check in the meeting
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "in");
            rig.clock.advance(secs(89));
            rig.w.tick().await;
            sent(&svc, 4).await;
            rig.clock.advance(secs(1));
            rig.w.tick().await;
            sent(&svc, 5).await;
            assert!(rig.w.call.as_ref().expect("call").report.has_step("keepalive", "timer"));
            // the ordinary keepalive is not for a meeting call: its clock is 36 minutes old, the meeting one is not due
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connected));
            rig.w.call.as_mut().expect("call").kept = Instant::now().checked_sub(secs(36 * 60)).expect("uptime");
            rig.w.tick().await;
            sent(&svc, 5).await;
            // an ordinary call keeps its own clock: the worker clock moving 36 minutes sends nothing
            let (mut ordinary, _lsvc) = rig_with_fake_call(Script::new()).await;
            ordinary.clock.advance(secs(36 * 60));
            ordinary.w.tick().await;
            assert!(ordinary.w.call.as_ref().expect("call").report.steps().iter().all(|s| s.1 != "keepalive"));
        })
        .await;
    }

    #[tokio::test]
    async fn the_media_answer_runs_in_a_task_while_hang_up_and_mute_answer() {
        in_local(async {
            let (open, gate) = watch::channel(false);
            let (mut rig, _svc, env) = joined(|svc| TestEnv { answer_gate: Some(gate), ..TestEnv::on(svc) }, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            settled("apply_answer is held", || env.applied.load(Ordering::SeqCst) == 1).await;
            // the answer is held for good: a command that waited for it would never answer, the bound only guards against that hang
            let hang = Duration::from_secs(5);
            tokio::time::timeout(hang, rig.w.run(&op_of(2, "mute", json!({ "on": false })))).await.expect("mute answers while the answer is held");
            assert_eq!(reply(&mut rig).await, json!({ "command": 2, "ok": true }));
            tokio::time::timeout(hang, rig.w.run(&op_of(3, "hangup", json!({})))).await.expect("hang-up answers while the answer is held");
            assert_eq!(reply(&mut rig).await, json!({ "command": 3, "ok": true }));
            assert!(!env.answer_dropped.load(Ordering::SeqCst), "the held answer is still held");
            ticked_out(&mut rig.w).await;
            settled("the held answer was dropped with the teardown", || env.answer_dropped.load(Ordering::SeqCst)).await;
            drop(open);
            // an answer that fails ends the call with media
            let (mut rig, _svc, _env) = joined(|svc| TestEnv { answer_fails: true, ..TestEnv::on(svc) }, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the answer failed", |c| c.state == State::Ended).await;
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "media");
        })
        .await;
    }

    #[tokio::test]
    async fn stop_after_the_tick_path_began_the_teardown_spends_the_remaining_budget_and_finalizes_once() {
        in_local(async {
            let ms = Duration::from_millis;
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            svc.hold("/subscription/leave");
            let mut rig = meeting_rig().await;
            // the leave bound is longer than what is left of the teardown, so the deadline of the record is what ends the drain
            let limits = JoinLimits { cancel_wait: ms(900), leave: ms(4500), media_close: ms(300), teardown: ms(1800), endpoint_stop: ms(20), ..JoinLimits::default() };
            rig.w.join_limits = limits;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            let begun = Instant::now();
            rig.w.tick().await;
            assert!(rig.w.call.is_none() && rig.w.teardown.is_some());
            let before = ms(1000);
            tokio::time::sleep(before).await;
            rig.w.stop().await;
            let took = begun.elapsed();
            // only the deadline of the record ends the drain, so stop returns at it; a second full budget would end `before` + the
            // teardown after the tick: the bound is the middle between the two
            assert!(took >= limits.teardown * 9 / 10, "stop waited for the rest of the budget, not less: {took:?}");
            assert!(took < limits.teardown + limits.endpoint_stop + before / 2, "stop did not grant a second full budget: {took:?}");
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1, "the report was written once");
            assert_eq!(step_names(&reports[0]).iter().rev().take(2).rev().collect::<Vec<_>>(), ["left", "end"]);
            assert_eq!(left_of(&reports[0]), "0 left, 0 failed, 2 abandoned");
            rig.w.tick().await;
            assert_eq!(written(&rig.dir), reports, "a tick after stop writes nothing more");
            assert!(rig.w.teardown.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_reoffer_before_the_first_answer_is_applied_is_not_answered_and_after_it_is() {
        in_local(async {
            // the roster admits first (S6): the answer is held by apply_answer
            let lsvc = LocalCallService::start().await;
            let case = roster_case("S6");
            let steps = case["steps"].as_array().expect("steps");
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let (open, gate) = watch::channel(false);
            let mut rig = meeting_rig().await;
            let env = with_env(&mut rig, TestEnv { answer_gate: Some(gate), ..reoffering(&svc) });
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            collected(&mut rig.w, "the media reached the call", |c| c.media.is_some()).await;
            let roster = callback(&rig.w, "conversation/rosterUpdate", &steps[1]["body"]);
            assert_eq!(deliver(&mut rig, roster).await, Some(200));
            let acceptance = callback(&rig.w, "call/acceptance", &steps[2]["body"]);
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            svc.answer("/controller", 200, &svc.joined_answer(false));
            svc.release("/controller");
            collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
            settled("apply_answer is held", || env.applied.load(Ordering::SeqCst) == 1).await;
            let call = call_report(&rig.w);
            assert_eq!((&call["meeting"]["phase"], &call["answered"], &call["active"]), (&json!("in"), &json!(true), &json!(true)));
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting), "the answer is not applied");
            let req = reoffer_on(&rig.w, &lsvc);
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(lsvc.posts("mediaAnswer").is_empty() && lsvc.posts("rejection").is_empty(), "neither an answer nor a rejection");
            assert!(rig.w.call.as_ref().expect("call").report.has_step("renegotiation", "held: not connected"));
            rig.w.run(&op_of(2, "mute", json!({ "on": false }))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            within(3, "the unmute is posted at once", || {
                rig.w.collect_meeting();
                state_posts(&svc).contains(&false)
            })
            .await;
            rig.clock.advance(Duration::from_secs(36 * 60));
            rig.w.tick().await;
            settled("the meeting keepalive ran", || svc.seen("/subscription/notify").len() == 1).await;
            assert_eq!(steps_named(&rig.w, "keepalive"), 1, "one keepalive, the meeting one");
            open.send_replace(true);
            collected(&mut rig.w, "the answer was applied", |c| c.state == State::Connected).await;
            posted(&lsvc, "mediaAnswer", 1).await;
            assert_eq!(leg_of(&lsvc.posts("mediaAnswer")[0]), Some("LEGJOIN1"), "answered on the media leg of the join body");

            // the acceptance first (S1): the lobby acceptance applies, the state waits for the admission
            let lsvc = LocalCallService::start().await;
            let (mut rig, _svc, _env) = joined(reoffering, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the answer was applied", |c| c.meeting.as_ref().is_some_and(|m| m.session.applied())).await;
            assert_eq!(call_report(&rig.w)["meeting"]["phase"], "lobby");
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting), "applied, but still in the lobby");
            // Teams admits with an offer, answered in the lobby: the roster names the admission after it
            let req = reoffer_on(&rig.w, &lsvc);
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            posted(&lsvc, "mediaAnswer", 1).await;
            outcome(&mut rig.w).await;
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connected), "connected at the admission");

            // a call that the roster admitted and that never gets a usable acceptance ends 45 s after the join response
            let (mut rig, _svc, _env) = joined(TestEnv::on, false).await;
            rig.clock.advance(Duration::from_secs(44));
            rig.w.collect_meeting();
            assert_eq!(rig.w.call.as_ref().map(|c| c.state), Some(State::Connecting));
            rig.clock.advance(Duration::from_secs(1));
            rig.w.collect_meeting();
            assert_eq!(call_report(&rig.w)["meeting"]["end"], "timeout");
            assert_eq!(call_report(&rig.w)["answered"], true, "the account was in the meeting for that time");
        })
        .await;
    }

    #[tokio::test]
    async fn the_admission_moves_the_call_to_the_next_peer_on_the_acknowledgement_alone() {
        in_local(async {
            let lsvc = LocalCallService::start().await;
            let script = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connecting);
            let media = script.clone();
            let (mut rig, _svc, _env) = joined(move |svc| TestEnv { script: media, ..TestEnv::on(svc) }, true).await;
            let acceptance = callback(&rig.w, "call/acceptance", &acceptance_of("v=0 synthetic lobby answer", true, None));
            assert_eq!(deliver(&mut rig, acceptance).await, Some(200));
            collected(&mut rig.w, "the answer was applied", |c| c.meeting.as_ref().is_some_and(|m| m.session.applied())).await;
            // the offer of the mixer, answered on a peer of its own while the client is still in the lobby
            let body = json!({ "mediaRenegotiation": {
                "mediaContent": { "blob": offer_ngc("sendrecv", true), "newOffer": true, "escalationOccurring": true },
                "links": { "mediaAnswer": lsvc.link("mediaAnswer"), "rejection": lsvc.link("rejection") },
            }});
            let req = callback(&rig.w, "call/mediaRenegotiation", &body);
            assert_eq!(deliver(&mut rig, req).await, Some(200));
            posted(&lsvc, "mediaAnswer", 1).await;
            outcome(&mut rig.w).await;
            let admit = callback(&rig.w, "conversation/rosterUpdate", &delta(3, &[(OWN, muted("Sam", 3))]));
            assert_eq!(deliver(&mut rig, admit).await, Some(200));
            let link = lsvc.posts("mediaAnswer")[0]["mediaAnswer"]["links"]["mediaAcknowledgement"].as_str().expect("link").to_string();
            let ack = json!({ "links": { "callLeg": "https://leg/mixer" } });
            assert_eq!(deliver(&mut rig, Request::arriving(next_id(), 1, &link, &ack.to_string())).await, Some(200));
            // the peer of the lobby ends before the next one is up: the call waits for it
            script.set_state(LinkState::Failed);
            rig.w.tick().await;
            assert_eq!((script.count("promote"), rig.w.call.as_ref().map(|c| c.state)), (0, Some(State::Connected)));
            script.set_next_link(LinkState::Connected);
            rig.w.tick().await;
            assert_eq!((script.count("promote"), rig.w.call.as_ref().map(|c| c.state)), (1, Some(State::Connected)));
            assert_eq!(rig.w.call.as_ref().and_then(|c| c.call_leg.as_deref()), Some("https://leg/mixer"), "the keepalive goes to the leg of the mixer");
        })
        .await;
    }

    /// Ticks the worker every 5 ms for `d`, as the loop does.
    async fn ticking(w: &mut Worker, d: Duration) {
        let until = Instant::now() + d;
        while Instant::now() < until {
            w.tick().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn left_of(report: &Value) -> Value {
        report["steps"].as_array().expect("steps").iter().find(|s| s[1] == "left").expect("a left step")[2].clone()
    }

    #[tokio::test]
    async fn the_record_waits_for_a_resolver_leave_that_is_still_running_when_its_cancel_wait_ends() {
        in_local(async {
            let ms = Duration::from_millis;
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            svc.hold("/resolver/leave");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the resolve POST is parked", || svc.seen("/conversations").len() == 1).await;
            // the join task keeps the limits it started with (cancel wait 6 s); the drain of the record gets a short cancel wait and
            // a long leave bound, so that nothing below depends on how fast the host runs
            rig.w.join_limits = JoinLimits { cancel_wait: ms(300), leave: ms(5000), media_close: ms(200), teardown: ms(10_000), ..JoinLimits::default() };
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            // the POST returns and the join task starts the resolver leave, which is parked: the leave is owed before the record begins
            svc.release("/conversations");
            settled("the resolver leave is parked", || svc.seen("/resolver/leave").len() == 1).await;
            rig.w.tick().await;
            assert!(rig.w.teardown.is_some(), "the tick moved the call into the record");
            // the cancel wait of the drain (300 ms) is over, the leave is not: the record and the join task stay
            ticking(&mut rig.w, ms(600)).await;
            assert!(rig.w.teardown.as_ref().is_some_and(|t| t.call.meeting.as_ref().is_some_and(|m| m._task.running())), "the join task still owes its leave and is not dropped");
            svc.release("/resolver/leave");
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(left_of(&reports[0]), "1 left, 0 failed, 0 abandoned");
        })
        .await;
    }

    #[tokio::test]
    async fn the_hub_and_the_media_of_the_call_close_while_the_record_waits_for_a_parked_leave() {
        in_local(async {
            let ms = Duration::from_millis;
            let peer = LocalHub::start().await;
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/conversations");
            svc.hold("/resolver/leave");
            let hub = Arc::new(Hub::connect(&peer.url, None).await.expect("a loopback hub"));
            settled("the hub opened", || peer.words() == ["open", "channels", "demand 1"]).await;
            let mut rig = meeting_rig().await;
            let env = with_env(&mut rig, TestEnv { hub: Some(hub), ..TestEnv::on(&svc) });
            rig.w.run(&join_op(1, "link", code_json(), None, None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the resolve POST is parked", || svc.seen("/conversations").len() == 1).await;
            collected(&mut rig.w, "the media and the hub reached the call", |c| c.media.is_some() && c.hub.is_some()).await;
            // the extra wait for the leave takes the rest of the deadline (200 + 4500 ms): the media and the hub must not wait for it
            rig.w.join_limits = JoinLimits { cancel_wait: ms(200), leave: ms(4500), media_close: ms(300), teardown: ms(5000), ..JoinLimits::default() };
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            svc.release("/conversations");
            settled("the resolver leave is parked", || svc.seen("/resolver/leave").len() == 1).await;
            rig.w.tick().await;
            assert!(rig.w.teardown.is_some(), "the tick moved the call into the record");
            settled("the hub was released and closed", || peer.words().ends_with(&["demand 0", "close"])).await;
            settled("the media was closed", || env.script.count("close") == 1).await;
            assert!(rig.w.teardown.as_ref().is_some_and(|t| !t.done()), "the record still waits for the leave");
            svc.release("/resolver/leave");
            ticked_out(&mut rig.w).await;
            assert_eq!(left_of(&written(&rig.dir)[0]), "1 left, 0 failed, 0 abandoned");
            assert_eq!(peer.words(), ["open", "channels", "demand 1", "demand 0", "close"], "the hub was closed once");
        })
        .await;
    }

    #[tokio::test]
    async fn a_post_in_flight_when_the_drain_ends_is_counted_abandoned() {
        in_local(async {
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.hold("/controller");
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join POST is parked", || svc.seen("/controller").len() == 1).await;
            // the join task took the default cancel wait when it started; the drain gives up after 50 ms, with the POST still out
            rig.w.join_limits = JoinLimits { cancel_wait: Duration::from_millis(50), leave: Duration::from_secs(5), media_close: Duration::from_millis(200), teardown: Duration::from_secs(10), ..JoinLimits::default() };
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            assert_eq!(reports.len(), 1);
            assert_eq!(left_of(&reports[0]), "1 left, 0 failed, 1 abandoned", "the subscription was left and the POST was still out");
        })
        .await;
    }

    #[tokio::test]
    async fn a_long_meeting_writes_a_bounded_number_of_steps_with_a_final_count() {
        in_local(async {
            let (mut rig, _svc, _env) = joined(TestEnv::on, true).await;
            for i in 0..25_i64 {
                let who = format!("8:orgid:synthetic-p{i}");
                let roster = callback(&rig.w, "conversation/rosterUpdate", &delta(10 + i, &[(who.as_str(), member("P", 10 + i))]));
                feed(&mut rig.w, roster).await;
                let offer = json!({ "mediaRenegotiation": { "mediaContent": { "blob": offer_ngc("inactive", false) }, "links": {} } });
                let reoffer = callback(&rig.w, "call/mediaRenegotiation", &offer);
                feed(&mut rig.w, reoffer).await;
            }
            assert_eq!(steps_named(&rig.w, "roster"), 20, "the roster steps stop at the cap");
            assert_eq!(steps_named(&rig.w, "renegotiation"), 20, "so do the ignored re-offers");
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(sent_to(&mut rig, 2).await.expect("the answer")["ok"], true);
            ticked_out(&mut rig.w).await;
            let reports = written(&rig.dir);
            let detail = |name: &str| reports[0]["steps"].as_array().expect("steps").iter().find(|s| s[1] == name).map(|s| s[2].clone());
            assert_eq!(detail("roster omitted"), Some(json!("5")), "the final count of the roster steps not written");
            assert_eq!(detail("renegotiation omitted"), Some(json!("5")));
            assert_eq!(detail("stale callback omitted"), None, "nothing else was capped");
        })
        .await;
    }

    #[tokio::test]
    async fn stop_with_the_registrar_held_returns_although_the_registrar_does_not_answer_and_closes_trouter() {
        in_local(async {
            let ms = Duration::from_millis;
            let (mut rig, _svc, _env) = joined(TestEnv::on, true).await;
            let limits = JoinLimits { cancel_wait: ms(100), leave: ms(100), media_close: ms(100), teardown: ms(200), endpoint_stop: ms(100), ..JoinLimits::default() };
            rig.w.join_limits = limits;
            rig.registrar.hold();
            assert!(rig.w.e.trouter.alive());
            // unbounded, stop would wait for the registrar, whose client gives up after 30 s: the bound only guards against that hang
            tokio::time::timeout(Duration::from_secs(10), rig.w.stop()).await.expect("stop returns although the registrar does not answer");
            assert!(!rig.w.e.trouter.alive(), "Trouter was closed by stop itself");
            rig.registrar.release();
        })
        .await;
    }

    #[tokio::test]
    async fn one_leave_goes_to_the_link_the_call_holds_when_it_ends() {
        in_local(async {
            // the join answered and nothing looked at it: stop takes what was staged before it ends the call
            let svc = MeetingService::start().await;
            answers(&svc);
            svc.answer("/controller", 200, &svc.joined_answer(true));
            let mut rig = meeting_rig().await;
            let _env = with_env(&mut rig, TestEnv::on(&svc));
            rig.w.run(&join_op(1, "chat", ids_json(), Some(THREAD), None)).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            settled("the join task returned", || !meeting_of(&rig.w)._task.running()).await;
            assert!(!meeting_of(&rig.w).joined, "the call has not taken the join answer");
            rig.w.stop().await;
            assert_eq!(leaves_of(&svc), (0, 0, 1), "one leave, on the link of the joined conversation");
            let body: Value = serde_json::from_str(&svc.seen("/joined/leave")[0].body).expect("json");
            assert_eq!(body["callTransactionEnd"]["code"], 487, "the lobby leave carries the cancel body");

            // the call took the answer, then the hang-up: the same link, once
            let (mut rig, svc, _env) = joined(TestEnv::on, false).await;
            rig.w.run(&op_of(2, "hangup", json!({}))).await;
            assert_eq!(reply(&mut rig).await["ok"], true);
            ticked_out(&mut rig.w).await;
            assert_eq!(leaves_of(&svc), (0, 0, 1));
            let body: Value = serde_json::from_str(&svc.seen("/joined/leave")[0].body).expect("json");
            assert_eq!(body["callTransactionEnd"]["code"], 0, "the ordinary body in the meeting");
        })
        .await;
    }
}
