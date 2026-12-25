//! The phases of a meeting join as a pure session: what the roster, the acceptance, the ends and the clocks make of the
//! join, and what the mute is once admission, the confirmed server state and the applied answer hold. No IO, no clock
//! read (the caller passes the time), no panic.

use super::bridge::Hub;
use super::media::{IceServer, Media};
use super::meeting::{End, KEEPALIVE_DEFAULT_S, Roster, Target, end_of};
use super::signaling::{Account, CallLinks, Conversation, Endpoint, Joined, Leave, Scope, join_meeting, resolve_meeting, subscribe_meeting};
use super::{Fail, R};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

/// The meeting keepalive never waits longer than this, whatever interval the acceptance names.
const KEEPALIVE_MAX: Duration = Duration::from_secs(35 * 60);
/// The shortest period, so that an interval of 0 or a few seconds does not send a keepalive on every tick.
const KEEPALIVE_MIN: Duration = Duration::from_secs(30);
/// Retries of a failed server mute post before the media is left muted (the first post is not one); the wait between two is
/// `JoinLimits::mute_retry`.
const MUTE_RETRIES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Joining,
    Lobby,
    In,
    Ended,
}

impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Phase::Joining => "joining",
            Phase::Lobby => "lobby",
            Phase::In => "in",
            Phase::Ended => "ended",
        }
    }
}

/// Every bound of a join. The teardown deadline is `cancel_wait` plus the longer of `leave` and `media_close`.
#[derive(Clone, Copy, Debug)]
pub struct JoinLimits {
    pub start: Duration,
    pub accept: Duration,
    pub lobby: Duration,
    pub post: Duration,
    pub cancel_wait: Duration,
    pub leave: Duration,
    pub media_close: Duration,
    pub teardown: Duration,
    pub acquire: Duration,
    pub endpoint_stop: Duration,
    pub mute_retry: Duration,
}

impl Default for JoinLimits {
    fn default() -> JoinLimits {
        JoinLimits {
            start: Duration::from_secs(60),
            accept: Duration::from_secs(45),
            lobby: Duration::from_secs(30 * 60),
            post: Duration::from_secs(10),
            cancel_wait: Duration::from_secs(6),
            leave: Duration::from_secs(5),
            media_close: Duration::from_secs(4),
            teardown: Duration::from_secs(11),
            acquire: Duration::from_secs(20),
            endpoint_stop: Duration::from_secs(5),
            mute_retry: Duration::from_secs(2),
        }
    }
}

impl JoinLimits {
    /// What `stop()` awaits at most: the teardown and the stop of the endpoint.
    pub fn stop_budget(&self) -> Duration {
        self.teardown.saturating_add(self.endpoint_stop)
    }
}

/// Whether a keepalive sent at `kept_at` is due at `now`.
pub fn keepalive_due(kept_at: Instant, now: Instant, period: Duration) -> bool {
    now.checked_duration_since(kept_at).is_some_and(|since| since >= period)
}

/// The idle test of a worker with no call, kept from firing while a teardown record exists.
pub fn recycle_due(call_none: bool, teardown_none: bool, idle: Duration, limit: Duration) -> bool {
    call_none && teardown_none && idle > limit
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Accept {
    Apply,
    Ignore,
}

/// What a roster update did: whether the people changed, and whether it admitted this client.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Update {
    pub changed: bool,
    pub admitted: bool,
}

/// What to do after a server mute post: wait `after` and post again, or nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Retry {
    pub after: Option<Duration>,
}

pub struct Session {
    own: String,
    limits: JoinLimits,
    phase: Phase,
    end: Option<End>,
    roster: Roster,
    created: Instant,
    joined_at: Option<Instant>,
    accepted: bool,
    lobby_since: Option<Instant>,
    keepalive_s: u64,
    held: Option<String>,
    applied: bool,
    answered: bool,
    wanted: bool,
    posted: Option<bool>,
    in_flight: Option<bool>,
    failures: u8,
    gave_up: bool,
    /// the last roster said the meeting muted this client
    server_muted: bool,
}

impl Session {
    pub fn new(own_mri: &str, now: Instant, limits: JoinLimits) -> Session {
        Session {
            own: own_mri.to_string(),
            limits,
            phase: Phase::Joining,
            end: None,
            roster: Roster::default(),
            created: now,
            joined_at: None,
            accepted: false,
            lobby_since: None,
            keepalive_s: KEEPALIVE_DEFAULT_S,
            held: None,
            applied: false,
            answered: false,
            wanted: true,
            posted: None,
            in_flight: None,
            failures: 0,
            gave_up: false,
            server_muted: false,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn end(&self) -> Option<End> {
        self.end
    }

    /// True once the client was in the meeting, whatever came after.
    pub fn answered(&self) -> bool {
        self.answered
    }

    pub fn wanted_muted(&self) -> bool {
        self.wanted
    }

    /// The mute of the media: it holds until the client is in, the server state is the wanted one and the answer is applied.
    pub fn effective_muted(&self) -> bool {
        self.wanted || self.phase != Phase::In || self.posted != Some(self.wanted) || !self.applied
    }

    /// Records the wish. Some(value) when it can be posted now: the client is in, the answer is applied and no post is out.
    /// Otherwise it is posted from `take_server_mute`.
    pub fn set_muted(&mut self, on: bool) -> Option<bool> {
        if self.phase == Phase::Ended {
            return None;
        }
        self.wanted = on;
        self.failures = 0;
        self.gave_up = false;
        if self.phase == Phase::In && self.applied && self.in_flight.is_none() && self.posted != Some(on) {
            self.in_flight = Some(on);
            return Some(on);
        }
        None
    }

    /// The result of a post of `take_server_mute` or `set_muted`; call `take_server_mute` again after it. A failed unmute
    /// is retried 3 times `limits.mute_retry` (2 s) apart, four posts in all, and the failure of the last leaves the media muted and the wish muted.
    pub fn server_mute_posted(&mut self, value: bool, ok: bool, _now: Instant) -> Retry {
        let none = Retry { after: None };
        if self.phase == Phase::Ended {
            return none;
        }
        self.in_flight = None;
        if ok {
            self.posted = Some(value);
            self.failures = 0;
            return none;
        }
        if value != self.wanted {
            return none;
        }
        if self.gave_up {
            return none;
        }
        self.failures += 1;
        if self.failures <= MUTE_RETRIES {
            return Retry { after: Some(self.limits.mute_retry) };
        }
        self.gave_up = true;
        self.wanted = true;
        none
    }

    fn mute_due(&self) -> bool {
        self.phase == Phase::In && self.in_flight.is_none() && !self.gave_up && self.posted != Some(self.wanted)
    }

    /// The wanted value, to post to the server: at admission, and again after a failed post.
    pub fn take_server_mute(&mut self) -> Option<bool> {
        if !self.mute_due() {
            return None;
        }
        self.in_flight = Some(self.wanted);
        Some(self.wanted)
    }

    pub fn answer_applied(&mut self) {
        if self.phase != Phase::Ended {
            self.applied = true;
        }
    }

    /// Whether the first usable answer is applied to the media.
    pub fn applied(&self) -> bool {
        self.applied
    }

    /// The join POST returned 2xx: the acceptance clock starts.
    pub fn joined(&mut self, now: Instant) {
        if self.phase != Phase::Ended {
            self.joined_at = Some(now);
        }
    }

    fn finish(&mut self, end: End) -> Option<End> {
        if self.phase == Phase::Ended {
            return None;
        }
        self.phase = Phase::Ended;
        self.end = Some(end);
        self.held = None;
        self.in_flight = None;
        Some(end)
    }

    fn admit(&mut self) -> bool {
        if matches!(self.phase, Phase::In | Phase::Ended) {
            return false;
        }
        self.phase = Phase::In;
        self.answered = true;
        true
    }

    /// Moves the phase by what the roster says of this client; true when it admitted it.
    fn follow_roster(&mut self) -> bool {
        match self.roster.own_lobby(&self.own) {
            Some(false) => self.admit(),
            Some(true) => {
                if self.phase == Phase::Joining {
                    self.phase = Phase::Lobby;
                }
                false
            }
            None => false,
        }
    }

    /// A mute by the organizer mutes this client too, once each time: the wish is muted until the user unmutes.
    fn follow_server_mute(&mut self) {
        let on = self.roster.own_server_muted(&self.own);
        if on && !self.server_muted && !self.wanted {
            self.wanted = true;
            self.posted = Some(true);
        }
        self.server_muted = on;
    }

    /// An acceptance with its answer. Only the first one with an answer counts: it decides the phase from `Joining`, starts
    /// the lobby clock when it leaves the client in the lobby and holds its answer for `take_answer`.
    pub fn accepted(&mut self, lobby: bool, answer: &str, keepalive: Option<u64>, now: Instant) -> Accept {
        if self.phase == Phase::Ended || self.accepted || answer.is_empty() {
            return Accept::Ignore;
        }
        self.accepted = true;
        self.keepalive_s = keepalive.unwrap_or(KEEPALIVE_DEFAULT_S);
        self.held = Some(answer.to_string());
        match self.phase {
            Phase::Joining if lobby => self.phase = Phase::Lobby,
            Phase::Joining | Phase::Lobby if !lobby => {
                self.admit();
            }
            _ => {}
        }
        if self.phase == Phase::Lobby {
            self.lobby_since = Some(now);
        }
        Accept::Apply
    }

    /// The held answer, once, when the media is ready for it.
    pub fn take_answer(&mut self, media_ready: bool) -> Option<String> {
        if self.phase == Phase::Ended || !media_ready {
            return None;
        }
        self.held.take()
    }

    /// The shorter of 35 minutes and 0.9 of the interval of the acceptance, and never below 30 s.
    pub fn keepalive_period(&self) -> Duration {
        Duration::from_millis(self.keepalive_s.saturating_mul(900)).clamp(KEEPALIVE_MIN, KEEPALIVE_MAX)
    }

    /// The roster of the join answer.
    pub fn roster_snapshot(&mut self, body: &Value) {
        if self.phase == Phase::Ended {
            return;
        }
        self.roster.apply_snapshot(body);
        self.follow_roster();
    }

    pub fn roster_update(&mut self, body: &Value, _now: Instant) -> Update {
        if self.phase == Phase::Ended {
            return Update { changed: false, admitted: false };
        }
        let changed = self.roster.apply(body);
        self.follow_server_mute();
        Update { changed, admitted: self.follow_roster() }
    }

    /// An end the service sent, worded by the phase the client was in.
    pub fn remote_end(&mut self, code: i64, sub_code: i64) -> Option<End> {
        let end = end_of(code, sub_code, self.phase == Phase::Lobby);
        self.finish(end)
    }

    pub fn local_leave(&mut self) -> Option<End> {
        let end = if self.phase == Phase::In { End::Left } else { End::Cancelled };
        self.finish(end)
    }

    pub fn fail(&mut self, end: End) -> Option<End> {
        self.finish(end)
    }

    /// The clocks: the start ceiling until the join POST returned, then the acceptance clock until a usable acceptance, and
    /// the lobby clock from the acceptance that left the client in the lobby.
    pub fn tick(&mut self, now: Instant) -> Option<End> {
        if self.phase == Phase::Ended {
            return None;
        }
        let since = |at: Instant| now.saturating_duration_since(at);
        let due = match self.joined_at {
            None => since(self.created) >= self.limits.start,
            Some(at) => !self.accepted && since(at) >= self.limits.accept,
        };
        let stale_lobby = self.phase == Phase::Lobby && self.lobby_since.is_some_and(|at| since(at) >= self.limits.lobby);
        if due || stale_lobby { self.finish(End::Timeout) } else { None }
    }

    /// The `meeting` object: the phase, the people and the counts; an ended session shows no people and zero counts.
    pub fn view(&self) -> Value {
        if let Some(end) = self.end {
            return json!({ "count": 0, "people": [], "phase": Phase::Ended.word(), "waiting": 0, "end": end.word() });
        }
        let people = self.roster.view(&self.own);
        let list: Vec<Value> = people.list.iter().map(|p| json!({ "name": p.name, "muted": p.muted, "lobby": p.lobby })).collect();
        json!({ "count": people.count, "people": list, "phase": self.phase.word(), "waiting": people.waiting })
    }
}

/// What the join task needs of the world around it: the media, the conversation service and the answer to a call.
#[async_trait]
pub trait JoinEnv: Send + Sync {
    /// The relay, the media, the hub and the offer; bound 20 s by the task. The hub decision is the environment's.
    async fn acquire(&self) -> R<Acquired>;
    /// The first usable answer of the far end on `media`.
    async fn apply_answer(&self, media: Arc<Media>, ngc: String) -> R<()>;
    /// The conversation service the resolve and the subscribe are posted to.
    fn service_url(&self) -> R<String>;
}

/// A media session ready for the join, muted: `new` is the only constructor, so no environment hands over one that is not.
pub struct Acquired {
    media: Arc<Media>,
    hub: Option<Arc<Hub>>,
    ice: Vec<IceServer>,
    offer: String,
    media_leg: String,
}

impl Acquired {
    pub fn new(media: Arc<Media>, hub: Option<Arc<Hub>>, ice: Vec<IceServer>, offer: String, media_leg: String) -> Acquired {
        media.muted.store(true, Ordering::SeqCst);
        Acquired { media, hub, ice, offer, media_leg }
    }

    pub fn media(&self) -> &Arc<Media> {
        &self.media
    }

    pub fn hub(&self) -> Option<&Arc<Hub>> {
        self.hub.as_ref()
    }

    pub fn ice(&self) -> &[IceServer] {
        &self.ice
    }

    pub fn offer(&self) -> &str {
        &self.offer
    }

    pub fn media_leg(&self) -> &str {
        &self.media_leg
    }
}

/// The ids of a join chosen by the command: the conversation of the join and the media leg its first conversation carries.
pub struct JoinIds {
    pub chain: String,
    pub participant: String,
    pub media_leg: String,
}

/// The account of an endpoint with its token as it is now.
pub fn account_now(e: &Endpoint) -> Account {
    let mut a = e.account.clone();
    a.token = e.token();
    a
}

/// The target of a `join` command: a meeting code (`code`, `passcode`) or the ids of a meeting (`thread`, `tenant`,
/// `organizer`, `data`). Whether it is valid is `Target::validate`.
pub fn target_of(v: &Value) -> Option<Target> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    if let Some(code) = text("code") {
        let passcode = match v.get("passcode") {
            None | Some(Value::Null) => None,
            Some(p) => Some(p.as_str()?.to_string()),
        };
        return Some(Target::Code { code, passcode });
    }
    Some(Target::Ids { thread: text("thread")?, tenant: text("tenant")?, organizer: text("organizer")?, data: v.get("data").filter(|d| d.is_object()).cloned() })
}

/// How the leave of one conversation came out: `Left` when the service answered 2xx, `Failed` for a status or a transport
/// error, `Abandoned` when its bound or the deadline of the teardown passed first. A leave is never counted as done because
/// its timeout expired.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LeaveOutcome {
    Left,
    Failed,
    Abandoned,
}

/// What the leaves and the posts of a teardown came to: `owed` is every leave that was due and every POST that outlived the
/// cancel wait, and the three others are how they ended.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    pub owed: u32,
    pub left: u32,
    pub failed: u32,
    pub abandoned: u32,
}

impl Tally {
    /// The detail of the report step `left`.
    pub fn words(&self) -> String {
        format!("{} left, {} failed, {} abandoned", self.left, self.failed, self.abandoned)
    }
}

#[derive(Default)]
struct Held {
    closed: bool,
    acquired: Option<Acquired>,
    subscribed: Option<Conversation>,
    joined: Option<Joined>,
    end: Option<End>,
    steps: Vec<&'static str>,
    tally: Tally,
    posting: bool,
    /// `close_leaving` handed the drain the conversation to leave, which a join answer that comes later belongs to as well
    drain_leaves: bool,
}

/// How the call ended, for the teardown: `remote` the service ended it, `joined` the call took the join answer before it ended,
/// `late` a join answer reached the staging area only after the end (stale: closed unused, it changes no leave target).
#[derive(Clone, Copy, Debug, Default)]
pub struct Ending {
    pub remote: bool,
    pub joined: bool,
    pub late: bool,
}

/// What `Staged` hands to the loop.
#[derive(Default)]
pub struct Taken {
    pub acquired: Option<Acquired>,
    pub subscribed: Option<Conversation>,
    pub joined: Option<Joined>,
    pub end: Option<End>,
    /// the steps the task passed (`resolved`, `subscribed`), in order
    pub steps: Vec<&'static str>,
}

/// What the join task has made, put there the moment it exists and shared with the loop, which takes it. After `close` a
/// put returns the item to the task, which then closes it itself. It also keeps the tally of the leaves the task owes and
/// has made, so that the report counts them whoever made them.
#[derive(Default)]
pub struct Staged(Mutex<Held>);

impl Staged {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn put_acquired(&self, a: Acquired) -> Option<Acquired> {
        let mut h = self.held();
        if h.closed {
            return Some(a);
        }
        h.acquired = Some(a);
        None
    }

    /// The subscription, kept until the task takes it back (`take_subscribed`) or `close` hands it over: the loop's
    /// `take_all` leaves it, because somebody owes its leave.
    pub fn put_subscribed(&self, c: Conversation) -> Option<Conversation> {
        let mut h = self.held();
        if h.closed {
            return Some(c);
        }
        h.subscribed = Some(c);
        None
    }

    pub fn put_joined(&self, j: Joined) -> Option<Joined> {
        let mut h = self.held();
        if h.closed {
            return Some(j);
        }
        h.joined = Some(j);
        None
    }

    fn put_end(&self, end: End) {
        let mut h = self.held();
        if !h.closed && h.end.is_none() {
            h.end = Some(end);
        }
    }

    /// A step the task passed, for the report of the call.
    fn mark(&self, step: &'static str) {
        let mut h = self.held();
        if !h.closed && h.steps.len() < 4 {
            h.steps.push(step);
        }
    }

    /// Whether a POST of the task is in flight.
    fn posting(&self, on: bool) {
        self.held().posting = on;
    }

    /// The POST of the task is over. When it was dropped as abandoned, its leave is owed in the same step, so that `settle`
    /// never sees it neither in flight nor owed.
    fn posted(&self, abandoned: bool) {
        let mut h = self.held();
        h.posting = false;
        if abandoned {
            h.tally.owed += 1;
        }
    }

    /// A leave is due.
    fn owe(&self) {
        self.held().tally.owed += 1;
    }

    /// How a leave that was due ended.
    fn note(&self, outcome: LeaveOutcome) {
        let mut h = self.held();
        match outcome {
            LeaveOutcome::Left => h.tally.left += 1,
            LeaveOutcome::Failed => h.tally.failed += 1,
            LeaveOutcome::Abandoned => h.tally.abandoned += 1,
        }
    }

    /// The subscription back to the task that is to leave it; None when `close` took it.
    fn take_subscribed(&self) -> Option<Conversation> {
        self.held().subscribed.take()
    }

    /// What the loop applies: the media, the join answer, the steps and the end. The subscription stays.
    pub fn take_all(&self) -> Taken {
        let mut h = self.held();
        Taken { acquired: h.acquired.take(), subscribed: None, joined: h.joined.take(), end: h.end.take(), steps: std::mem::take(&mut h.steps) }
    }

    /// Whether a leave of the task is due and not ended.
    fn leave_open(&self) -> bool {
        let t = self.held().tally;
        t.owed > t.left + t.failed + t.abandoned
    }

    /// Everything, once, and no put succeeds after it. One server conversation gets one leave, on the link the call holds: the
    /// conversation of the call when it took the join answer (`joined_conv`), else the subscription. It comes back as its own
    /// value and is counted as owed in the same step, unless the service ended the meeting after the join, which leaves
    /// nothing to leave.
    fn close_leaving(&self, ending: Ending, joined_conv: Option<Conversation>) -> (Taken, Option<Conversation>) {
        let mut h = self.held();
        h.closed = true;
        let taken = Taken { acquired: h.acquired.take(), subscribed: None, joined: h.joined.take(), end: h.end.take(), steps: Vec::new() };
        let sub = h.subscribed.take();
        let skipped = ending.remote && (ending.joined || ending.late || taken.joined.is_some());
        let target = if ending.joined { joined_conv } else { sub };
        let target = target.filter(|_| !skipped);
        if target.is_some() {
            h.tally.owed += 1;
            h.drain_leaves = true;
        }
        (taken, target)
    }

    /// Whether the leave of a join answer that came after `close_leaving` is the task's: not when the drain leaves the one
    /// conversation already.
    fn late_join_leave_due(&self) -> bool {
        !self.held().drain_leaves
    }

    /// The tally as the report has it when the teardown is over: what is still open, a leave in flight, a leave not yet begun
    /// and a POST that the task did not come back from, is abandoned. The staged items are closed for good.
    fn settle(&self, ending: Ending) -> Tally {
        let mut h = self.held();
        let was_closed = h.closed;
        h.closed = true;
        let sub = h.subscribed.take();
        let skipped = ending.remote && (ending.joined || ending.late || h.joined.is_some());
        if !was_closed && (ending.joined || sub.is_some()) && !skipped {
            h.tally.owed += 1;
        }
        if h.posting {
            h.tally.owed += 1;
        }
        let t = &mut h.tally;
        t.abandoned += t.owed.saturating_sub(t.left + t.failed + t.abandoned);
        *t
    }
}

/// One attempt at the leave of `c`, within `limits.leave`.
async fn leave_once(e: &Endpoint, c: &Conversation, limits: &JoinLimits, how: Leave) -> LeaveOutcome {
    match tokio::time::timeout(limits.leave, c.leave_as(e, how)).await {
        Ok(Ok(())) => LeaveOutcome::Left,
        Ok(Err(_)) => LeaveOutcome::Failed,
        Err(_) => LeaveOutcome::Abandoned,
    }
}

/// A leave that is due, counted when it is owed and when it ends.
async fn owed_leave(staged: &Staged, e: &Endpoint, c: &Conversation, limits: &JoinLimits, how: Leave) {
    staged.owe();
    let outcome = leave_once(e, c, limits, how).await;
    staged.note(outcome);
}

/// Closes a media and its hub, the media within `limits.media_close`.
pub async fn release_acquired(a: Acquired, limits: &JoinLimits) {
    if let Some(h) = a.hub() {
        h.close();
    }
    let _ = tokio::time::timeout(limits.media_close, a.media().close()).await;
}

/// What the drain of a teardown works with: the join task's end, what the task staged, what the call holds, and how the call
/// ended, and the conversation of the call when it took the join answer.
pub struct Drain {
    pub finished: oneshot::Receiver<()>,
    pub staged: Arc<Staged>,
    pub endpoint: Arc<Endpoint>,
    pub limits: JoinLimits,
    pub how: Leave,
    pub ending: Ending,
    pub joined_conv: Option<Conversation>,
    pub media: Option<Arc<Media>>,
    pub hub: Option<Arc<Hub>>,
}

/// The teardown of an ended meeting call: the join task gets the cancel wait to come back by itself, and the leave it owes
/// once more, then the conversation of the call is left once and the media and the hub are closed, concurrently, each within
/// its bound.
async fn unwind(d: Drain) {
    let Drain { mut finished, staged, endpoint, limits, how, ending, joined_conv, media, hub } = d;
    let timed_out = tokio::time::timeout(limits.cancel_wait, &mut finished).await.is_err();
    // the media and the hub of the call close while the task still owes a leave, so that the extra wait does not eat their bound
    let closing_own = async {
        if let Some(h) = &hub {
            h.close();
        }
        if let Some(m) = &media {
            let _ = tokio::time::timeout(limits.media_close, async {
                m.drop_next().await;
                m.close().await;
            })
            .await;
        }
    };
    let leaving = async {
        if timed_out && staged.leave_open() {
            let _ = tokio::time::timeout(limits.leave, &mut finished).await;
        }
        let (taken, sub) = staged.close_leaving(ending, joined_conv);
        let leave = async {
            if let Some(c) = &sub {
                let outcome = leave_once(&endpoint, c, &limits, how).await;
                staged.note(outcome);
            }
        };
        let release = async {
            if let Some(a) = taken.acquired {
                release_acquired(a, &limits).await;
            }
        };
        tokio::join!(leave, release);
    };
    tokio::join!(leaving, closing_own);
}

/// The record of a teardown: the ended call `C` with its report, one task that runs the drain under a real timeout of
/// `limits.teardown`, a real instant of its creation for `stop()` and a flag that lets the report be written once. The scope
/// of the call is retired when the record is dropped, and the task is aborted with it.
pub struct Teardown<C> {
    pub call: C,
    /// the summary of the media taken before the drain closed it
    pub media: Value,
    scope: Scope,
    endpoint: Arc<Endpoint>,
    staged: Arc<Staged>,
    limits: JoinLimits,
    ending: Ending,
    began: Instant,
    task: tokio::task::JoinHandle<()>,
    finalized: bool,
}

impl<C> Teardown<C> {
    /// Starts the drain of `call`; the deadline is `drain.limits.teardown` from now, on the real clock.
    pub fn begin(call: C, media: Value, scope: Scope, drain: Drain) -> Teardown<C> {
        let (endpoint, staged, limits) = (drain.endpoint.clone(), drain.staged.clone(), drain.limits);
        let ending = drain.ending;
        let task = tokio::spawn(async move {
            let _ = tokio::time::timeout(limits.teardown, unwind(drain)).await;
        });
        Teardown { call, media, scope, endpoint, staged, limits, ending, began: Instant::now(), task, finalized: false }
    }

    /// Whether the drain ended, by itself or at its deadline.
    pub fn done(&self) -> bool {
        self.task.is_finished()
    }

    /// What is left of the deadline of the teardown, counted from the creation of the record on the real clock.
    pub fn remaining(&self) -> Duration {
        self.limits.teardown.saturating_sub(self.began.elapsed())
    }

    /// Waits for the drain at most `remaining`.
    pub async fn wait(&mut self, remaining: Duration) {
        if !self.done() {
            let _ = tokio::time::timeout(remaining, &mut self.task).await;
        }
    }

    /// The tally of the teardown, once: the first call settles what is open as abandoned and returns it, the next ones return
    /// None, so that the report is written once.
    pub fn finalize(&mut self) -> Option<Tally> {
        if self.finalized {
            return None;
        }
        self.finalized = true;
        Some(self.staged.settle(self.ending))
    }
}

impl<C> Drop for Teardown<C> {
    fn drop(&mut self) {
        self.task.abort();
        self.endpoint.retire(self.scope);
    }
}

/// The word a failure of a join step ends the call with: 404, a code Teams refuses or no target `not-found`, 401 and 403 `refused`, anything
/// else `error`.
fn end_of_failure(err: &Fail) -> End {
    let Fail::Other(text) = err else { return End::Error };
    // a wrong passcode, or none, is answered like a code no meeting has
    if text == "meeting not found" || text == "meeting resolve 400" {
        return End::NotFound;
    }
    match text.rsplit(' ').next().and_then(|s| s.parse::<u16>().ok()) {
        Some(404) => End::NotFound,
        Some(401 | 403) => End::Refused,
        _ => End::Error,
    }
}

/// Why the task stops: the word of an end, the cancel flag (the session was ended by the one who set it), or a POST that
/// outlived the cancel wait and was dropped, whose result if any is not read.
enum Stop {
    End(End),
    Cancelled,
    Abandoned,
}

fn cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

/// One POST of the join within `limits.post`; once the cancel flag is up it is awaited at most `limits.cancel_wait` more.
async fn post<T>(cancel: &mut watch::Receiver<bool>, limits: &JoinLimits, work: impl Future<Output = R<T>>) -> Result<T, Stop> {
    let late = async {
        let _ = cancel.wait_for(|c| *c).await.is_ok();
        tokio::time::sleep(limits.cancel_wait).await;
    };
    tokio::select! {
        done = tokio::time::timeout(limits.post, work) => match done {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(err)) => Err(Stop::End(end_of_failure(&err))),
            Err(_) => Err(Stop::End(End::Error)),
        },
        _ = late => Err(Stop::Abandoned),
    }
}

/// What a step of the join task works with.
struct Joining<'a> {
    env: &'a dyn JoinEnv,
    e: &'a Endpoint,
    links: &'a CallLinks,
    scope: Scope,
    roster_link: String,
    ids: &'a JoinIds,
    expect: Option<&'a str>,
    limits: &'a JoinLimits,
    staged: &'a Staged,
    clock: &'a (dyn Fn() -> Instant + Send + Sync),
}

impl Joining<'_> {
    /// `post`, with the staging area told while the POST is in flight.
    async fn post<T>(&self, cancel: &mut watch::Receiver<bool>, work: impl Future<Output = R<T>>) -> Result<T, Stop> {
        self.staged.posting(true);
        let done = post(cancel, self.limits, work).await;
        self.staged.posted(matches!(done, Err(Stop::Abandoned)));
        done
    }

    /// A leave of `c` that is due, counted.
    async fn leave(&self, c: &Conversation, how: Leave) {
        owed_leave(self.staged, self.e, c, self.limits, how).await;
    }

    /// The subscription, once, when the task still owns it.
    async fn leave_subscription(&self) {
        if let Some(c) = self.staged.take_subscribed() {
            self.leave(&c, Leave::Cancel).await;
        }
    }

    async fn go(&self, target: &Target, cancel: &mut watch::Receiver<bool>) -> Result<(), Stop> {
        let (e, limits, staged) = (self.e, self.limits, self.staged);
        let acquired = match tokio::time::timeout(limits.acquire, self.env.acquire()).await {
            Ok(Ok(a)) => a,
            _ => return Err(Stop::End(End::Media)),
        };
        let (offer, leg) = (acquired.offer().to_string(), acquired.media_leg().to_string());
        if let Some(late) = staged.put_acquired(acquired) {
            release_acquired(late, limits).await;
            return Err(Stop::Cancelled);
        }
        if cancelled(cancel) {
            return Err(Stop::Cancelled);
        }
        let url = self.env.service_url().map_err(|_| Stop::End(End::Error))?;
        let (chain, participant) = (&self.ids.chain, &self.ids.participant);
        // the resolve is a conversation of its own: its callbacks come on links the call's filter reads as the resolver's
        let (resolve_links, resolve_roster) = match target {
            Target::Code { .. } => (CallLinks::for_resolver(e, self.scope), e.link_for_resolver(self.scope, "conversation/rosterUpdate")),
            Target::Ids { .. } => (self.links.clone(), self.roster_link.clone()),
        };
        let resolution = self.post(cancel, resolve_meeting(e, &url, &resolve_links, &resolve_roster, chain, participant, target)).await?;
        let resolver = matches!(target, Target::Code { .. }).then_some(resolution.resolver);
        let resolved = resolution.target;
        if resolver.is_some() {
            staged.mark("resolved");
        }
        if cancelled(cancel) {
            if let Some(r) = &resolver {
                self.leave(r, Leave::Hangup).await;
            }
            return Err(Stop::Cancelled);
        }
        let ids = match &resolved.thread {
            Some(thread) => Target::Ids { thread: thread.clone(), tenant: resolved.tenant.clone(), organizer: resolved.organizer.clone(), data: None },
            None => target.clone(),
        };
        let leaving = async {
            if let Some(r) = &resolver {
                self.leave(r, Leave::Hangup).await;
            }
        };
        let subscribing = self.post(cancel, subscribe_meeting(e, &url, self.links, &self.roster_link, chain, participant, &ids));
        let ((), subscribed) = tokio::join!(leaving, subscribing);
        let sub = subscribed?;
        if let Some(c) = staged.put_subscribed(sub.conversation.clone()) {
            self.leave(&c, Leave::Cancel).await;
            return Err(Stop::Cancelled);
        }
        staged.mark("subscribed");
        // no thread is a meeting with a lobby in front, not another meeting
        if self.expect.is_some_and(|want| sub.thread.as_deref().is_some_and(|got| got != want)) {
            self.leave_subscription().await;
            return Err(Stop::End(End::Mismatch));
        }
        if cancelled(cancel) {
            self.leave_subscription().await;
            return Err(Stop::Cancelled);
        }
        let joined = match self.post(cancel, join_meeting(e, &sub, self.links, &self.roster_link, &resolved, &offer, &leg)).await {
            Ok(j) => j,
            Err(stop @ (Stop::Cancelled | Stop::Abandoned)) => return Err(stop),
            Err(stop) => {
                self.leave_subscription().await;
                return Err(stop);
            }
        };
        let at = (self.clock)();
        let roster = if joined.roster.is_object() { joined.roster } else { sub.roster };
        if let Some(late) = staged.put_joined(Joined { conversation: joined.conversation, roster, at: Some(at) }) {
            if staged.late_join_leave_due() {
                self.leave(&late.conversation, Leave::Cancel).await;
            }
            return Err(Stop::Cancelled);
        }
        Ok(())
    }
}

/// Everything the join task is given: the environment, the endpoint and the links of the call, the scope they were minted
/// in, the ids of the join, the target and the thread the subscription must name (`expect`), the limits, the clock of the
/// worker that stamps the join response, and `staged`, where what the task makes goes.
pub struct JoinWork {
    pub env: Arc<dyn JoinEnv>,
    pub endpoint: Arc<Endpoint>,
    pub links: CallLinks,
    pub scope: Scope,
    pub ids: JoinIds,
    pub target: Target,
    pub expect: Option<String>,
    pub limits: JoinLimits,
    pub clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub staged: Arc<Staged>,
}

/// The join task: acquire, resolve a code, subscribe, join. What it makes goes into `staged` at once; a failure is put there
/// as its end word. The cancel flag is observed between the steps, and a POST in flight is awaited at most
/// `limits.cancel_wait` after it, then dropped and counted as abandoned. The leave of the resolver and of what the task itself
/// made is the task's own, and is counted in `staged`.
pub async fn run(work: JoinWork, mut cancel: watch::Receiver<bool>) {
    let joining = Joining {
        env: &*work.env,
        e: &work.endpoint,
        links: &work.links,
        scope: work.scope,
        roster_link: work.endpoint.link_in(work.scope, "conversation/rosterUpdate"),
        ids: &work.ids,
        expect: work.expect.as_deref(),
        limits: &work.limits,
        staged: &work.staged,
        clock: &*work.clock,
    };
    match joining.go(&work.target, &mut cancel).await {
        Err(Stop::End(end)) => work.staged.put_end(end),
        Err(Stop::Abandoned) => work.staged.note(LeaveOutcome::Abandoned),
        Err(Stop::Cancelled) | Ok(()) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calling::meeting::testing::{OWN, delta, member, muted, waiting};
    use crate::calling::meeting::{END_WORDS, acceptance_keepalive, end_info, is_lobby_acceptance};
    use serde_json::json;
    use std::collections::BTreeSet;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn roster_file() -> Value {
        serde_json::from_str(include_str!("meeting/roster.json")).unwrap()
    }

    fn case(id: &str) -> Value {
        let file = roster_file();
        file["cases"].as_array().unwrap().iter().find(|c| c["id"].as_str().is_some_and(|i| i.starts_with(id))).unwrap().clone()
    }

    fn new_session(now: Instant) -> Session {
        Session::new(OWN, now, JoinLimits::default())
    }

    /// An acceptance body of the data: its answer, its keepalive interval and whether the lobby sent it.
    fn accept_body(s: &mut Session, body: &Value, now: Instant) -> Accept {
        let answer = body["callAcceptance"]["mediaContent"]["blob"].as_str().unwrap_or("");
        s.accepted(is_lobby_acceptance(body), answer, acceptance_keepalive(body), now)
    }

    fn admit_body() -> Value {
        delta(2, &[(OWN, muted("Sam Self", 2))])
    }

    fn lobby_body() -> Value {
        delta(1, &[(OWN, waiting("Sam Self", 1))])
    }

    #[derive(Default)]
    struct Out {
        accept: Option<Accept>,
        update: Option<Update>,
        tick: Option<Option<End>>,
        returned: Option<Option<End>>,
        value: Option<Option<bool>>,
    }

    fn people_of(v: &Value) -> BTreeSet<String> {
        v.as_array().unwrap().iter().map(|p| format!("{}|{}|{}", p["name"], p["muted"], p["lobby"])).collect()
    }

    /// `meeting` object against what a case expects of it.
    fn check_meeting(view: &Value, want: &Value, label: &str) {
        for (key, expected) in want.as_object().unwrap() {
            match key.as_str() {
                "people" => assert_eq!(people_of(&view["people"]), people_of(expected), "{label} people"),
                "phase" | "count" | "waiting" | "end" => assert_eq!(&view[key.as_str()], expected, "{label} {key}"),
                other => panic!("{label}: key {other} is not read"),
            }
        }
    }

    /// Plays a session case of the data against a session, step by step, and asserts the keys of the `layers` it expects:
    /// the session, the roster as the session shows it, the internal view of an ended one, the event of the phone and the
    /// `meeting` object of `ui`. The other layers are played and not read.
    fn play(id: &str, layers: &[&str]) -> (Session, Instant) {
        play_to(id, layers, None)
    }

    /// `play`, stopping after step `last`.
    fn play_to(id: &str, layers: &[&str], last: Option<u64>) -> (Session, Instant) {
        let c = case(id);
        let t0 = Instant::now();
        let mut s: Option<Session> = None;
        let mut first_blob: Option<String> = None;
        for step in c["steps"].as_array().unwrap() {
            let n = step["n"].as_u64().unwrap();
            if last.is_some_and(|l| n > l) {
                break;
            }
            let label = format!("{id} step {n}");
            let now = t0 + secs(step["t"].as_u64().unwrap());
            let mut out = Out::default();
            if step["op"] == "command_join" {
                s = Some(new_session(now));
            } else {
                let s = s.as_mut().unwrap();
                match step["op"].as_str().unwrap() {
                    "roster_update" => out.update = Some(s.roster_update(&step["body"], now)),
                    "join_post_ok" => s.joined(now),
                    "join_post_ok_with_snapshot" => {
                        s.roster_snapshot(&step["snapshot"]);
                        s.joined(now);
                    }
                    "acceptance" => {
                        let verdict = accept_body(s, &step["body"], now);
                        if verdict == Accept::Apply && first_blob.is_none() {
                            first_blob = step["body"]["callAcceptance"]["mediaContent"]["blob"].as_str().map(str::to_string);
                        }
                        out.accept = Some(verdict);
                    }
                    "tick" => out.tick = Some(s.tick(now)),
                    "remote_end" => {
                        let (code, sub) = end_info(&step["body"]);
                        out.returned = Some(s.remote_end(code, sub));
                    }
                    "take_server_mute" => out.value = Some(s.take_server_mute()),
                    other => panic!("{label}: op {other} is not played"),
                }
            }
            let s = s.as_mut().unwrap();
            let expect = &step["expect"];
            for (layer, want) in expect.as_object().unwrap() {
                if !layers.contains(&layer.as_str()) {
                    continue;
                }
                match layer.as_str() {
                    "session" => {
                        for (key, v) in want.as_object().unwrap() {
                            check_session(s, &out, key, v, first_blob.as_deref(), (id, n), &label);
                        }
                    }
                    "roster" => {
                        let view = s.view();
                        for (key, v) in want.as_object().unwrap() {
                            match key.as_str() {
                                "count" | "waiting" => assert_eq!(&view[key.as_str()], v, "{label} {key}"),
                                "people" => assert_eq!(people_of(&view["people"]), people_of(v), "{label} people"),
                                "own_lobby" => assert_eq!(s.roster.own_lobby(OWN), v.as_bool(), "{label} own_lobby"),
                                "changed" => assert_eq!(Some(v.as_bool().unwrap()), out.update.map(|u| u.changed), "{label} changed"),
                                other => panic!("{label}: roster key {other} is not read"),
                            }
                        }
                    }
                    "session_view" => {
                        let view = s.view();
                        for (key, v) in want.as_object().unwrap() {
                            match key.as_str() {
                                "phase" | "count" | "waiting" | "end" => assert_eq!(&view[key.as_str()], v, "{label} view {key}"),
                                "people" => assert_eq!(view["people"], *v, "{label} view people"),
                                other => panic!("{label}: session_view key {other} is not read"),
                            }
                        }
                    }
                    "phone_event" => {
                        assert_eq!(want["event"], "callend", "{label}");
                        assert_eq!(s.end().map(End::word), want["end"].as_str(), "{label} end word");
                    }
                    "ui" => check_meeting(&s.view(), &want["meeting"], &label),
                    other => panic!("{label}: layer {other} is not read"),
                }
            }
        }
        (s.unwrap(), t0)
    }

    /// `at` is the case and the step: a deadline is checked on a replay of the case up to that step.
    fn check_session(s: &mut Session, out: &Out, key: &str, v: &Value, first_blob: Option<&str>, at: (&str, u64), label: &str) {
        let here = format!("{label} {key}");
        match key {
            "phase" => assert_eq!(s.phase().word(), v.as_str().unwrap(), "{here}"),
            "answered" => assert_eq!(s.answered(), v.as_bool().unwrap(), "{here}"),
            "ended" => assert_eq!(s.phase() == Phase::Ended, v.as_bool().unwrap(), "{here}"),
            "end" => assert_eq!(s.end().map(End::word), v.as_str(), "{here}"),
            "admitted" => assert_eq!(out.update.map(|u| u.admitted), v.as_bool(), "{here}"),
            "update_changed" => assert_eq!(out.update.map(|u| u.changed), v.as_bool(), "{here}"),
            "wanted_muted" => assert_eq!(s.wanted_muted(), v.as_bool().unwrap(), "{here}"),
            "effective_muted" => assert_eq!(s.effective_muted(), v.as_bool().unwrap(), "{here}"),
            "server_mute_due" => assert_eq!(s.mute_due(), v.as_bool().unwrap(), "{here}"),
            "answer_held" => assert_eq!(s.held.is_some(), v.as_bool().unwrap(), "{here}"),
            "answer_replaced" => {
                assert!(!v.as_bool().unwrap(), "{here}");
                assert!(s.held.is_none() || s.held.as_deref() == first_blob, "{here}");
            }
            "accept" => assert_eq!(out.accept, Some(if v == "apply" { Accept::Apply } else { Accept::Ignore }), "{here}"),
            "keepalive_period_s" => assert_eq!(s.keepalive_period(), secs(v.as_u64().unwrap()), "{here}"),
            "acceptance_deadline_t" => {
                let (mut at_t, t0) = play_to(at.0, &[], Some(at.1));
                match v.as_u64() {
                    Some(t) => {
                        assert_eq!(at_t.tick(t0 + secs(t - 1)), None, "{here}");
                        assert_eq!(at_t.tick(t0 + secs(t)), Some(End::Timeout), "{here}");
                    }
                    None => assert_eq!(at_t.tick(t0 + secs(100_000)), None, "{here}"),
                }
            }
            "tick" => assert_eq!(out.tick, Some(None), "{here}"),
            "returned" => assert_eq!(out.returned, Some(None), "{here}"),
            "value" => assert_eq!(out.value, Some(v.as_bool()), "{here}"),
            other => panic!("{label}: session key {other} is not read"),
        }
    }

    #[test]
    fn a_session_starts_joining_muted_and_unanswered() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        assert_eq!(s.phase(), Phase::Joining);
        assert_eq!(s.end(), None);
        assert!(!s.answered());
        assert!(s.wanted_muted() && s.effective_muted());
        assert_eq!(s.take_answer(true), None);
        assert_eq!(s.take_server_mute(), None);
        assert_eq!(s.tick(t0), None);
        assert_eq!(s.keepalive_period(), secs(2100));
        let view = s.view();
        assert_eq!((view["phase"].as_str(), view["count"].as_u64(), view["waiting"].as_u64()), (Some("joining"), Some(0), Some(0)));
        assert_eq!(view["people"], json!([]));
        assert_eq!(["joining", "lobby", "in", "ended"], [Phase::Joining, Phase::Lobby, Phase::In, Phase::Ended].map(Phase::word));
    }

    #[test]
    fn a_lobby_acceptance_waits_and_the_roster_admits() {
        let (mut s, t0) = play("S1", &["session"]);
        assert_eq!(s.phase(), Phase::In);
        // the answer of the first acceptance is the one given, once
        assert_eq!(s.take_answer(true).as_deref(), Some("v=0 synthetic lobby answer"));
        assert_eq!(s.take_answer(true), None);
        // never back to the lobby
        let now = t0 + secs(80);
        let u = s.roster_update(&delta(10, &[(OWN, waiting("Sam Self", 10))]), now);
        assert!(!u.admitted);
        assert_eq!(s.phase(), Phase::In);
        assert_eq!(accept_body(&mut s, &case("S1")["steps"][3]["body"], now), Accept::Ignore);
        assert_eq!(s.phase(), Phase::In);
    }

    #[test]
    fn an_acceptance_outside_the_lobby_enters_at_once_and_only_the_first_is_applied() {
        let (mut s, t0) = play("S3", &["session", "ui"]);
        assert_eq!(s.phase(), Phase::In);
        assert!(s.wanted_muted() && s.effective_muted());
        assert_eq!(s.take_answer(true).as_deref(), Some("v=0 synthetic answer"));
        assert_eq!(accept_body(&mut s, &case("S6")["steps"][4]["body"], t0 + secs(60)), Accept::Ignore);
        assert_eq!(s.take_answer(true), None);
        // a roster that listed the client in the lobby first, then a first usable acceptance outside the lobby
        let t0 = Instant::now();
        let mut s = new_session(t0);
        s.roster_update(&lobby_body(), t0 + secs(1));
        assert_eq!(s.phase(), Phase::Lobby);
        s.joined(t0 + secs(2));
        let first = s.accepted(false, "A1", None, t0 + secs(3));
        assert_eq!(first, Accept::Apply);
        assert_eq!(s.phase(), Phase::In);
        assert!(s.answered());
        assert_eq!(s.accepted(false, "A2", None, t0 + secs(4)), Accept::Ignore);
        assert_eq!(s.take_answer(true).as_deref(), Some("A1"));
        assert_eq!(s.take_answer(true), None);
        let limits = JoinLimits::default();
        assert_eq!(s.tick(t0 + secs(3) + limits.lobby + secs(1)), None);
        assert_eq!(s.phase(), Phase::In);
    }

    #[test]
    fn the_roster_before_the_acceptance_can_admit_and_the_acceptance_is_still_applied() {
        let (s, _) = play("S2", &["roster", "session"]);
        assert_eq!(s.phase(), Phase::Lobby);
        let (mut s, t0) = play("S6", &["session"]);
        assert_eq!(s.phase(), Phase::In);
        assert!(s.answered());
        // the lobby acceptance that came after the admission is applied once, and the second is not
        assert_eq!(s.take_answer(true).as_deref(), Some("v=0 synthetic late lobby answer"));
        assert_eq!(s.take_answer(true), None);
        assert_eq!(s.tick(t0 + secs(5000)), None);
        // the join snapshot lists the client in the meeting: the roster admits from the snapshot too
        let t0 = Instant::now();
        let mut s = new_session(t0);
        s.roster_snapshot(&admit_body());
        assert_eq!(s.phase(), Phase::In);
        assert_eq!(accept_body(&mut s, &case("S6")["steps"][2]["body"], t0 + secs(2)), Accept::Apply);
        assert_eq!(s.phase(), Phase::In);
        assert_eq!(s.take_answer(true).as_deref(), Some("v=0 synthetic late lobby answer"));
        assert_eq!(accept_body(&mut s, &case("S6")["steps"][4]["body"], t0 + secs(4)), Accept::Ignore);
        assert_eq!(s.take_answer(true), None);
    }

    #[test]
    fn the_effective_mute_needs_admission_a_confirmed_post_and_an_applied_answer() {
        let t0 = Instant::now();
        // admission, then the confirmed post, then the applied answer
        let mut s = new_session(t0);
        assert_eq!(s.set_muted(false), None);
        assert!(!s.wanted_muted() && s.effective_muted());
        assert_eq!(s.take_server_mute(), None);
        s.accepted(false, "A", None, t0);
        assert_eq!(s.phase(), Phase::In);
        assert!(s.effective_muted());
        assert_eq!(s.take_server_mute(), Some(false));
        assert!(s.effective_muted());
        s.server_mute_posted(false, true, t0);
        assert!(s.effective_muted());
        s.answer_applied();
        assert!(!s.effective_muted());
        // the applied answer first, then the admission, then the confirmed post
        let mut s = new_session(t0);
        s.set_muted(false);
        s.answer_applied();
        assert!(s.effective_muted());
        s.roster_update(&admit_body(), t0);
        assert!(s.effective_muted());
        assert_eq!(s.take_server_mute(), Some(false));
        assert!(s.effective_muted());
        s.server_mute_posted(false, true, t0);
        assert!(!s.effective_muted());
        // muting again takes effect at once, before the post
        assert_eq!(s.set_muted(true), Some(true));
        assert!(s.effective_muted());
        s.server_mute_posted(true, true, t0);
        assert!(s.effective_muted());
        // a later unmute is posted now, and the media follows only once the post is confirmed
        assert_eq!(s.set_muted(false), Some(false));
        assert!(s.effective_muted());
        s.server_mute_posted(false, true, t0);
        assert!(!s.effective_muted());
        // wanted muted stays muted whatever else holds
        let mut s = new_session(t0);
        s.accepted(false, "A", None, t0);
        s.answer_applied();
        s.take_server_mute();
        s.server_mute_posted(true, true, t0);
        assert!(s.wanted_muted() && s.effective_muted());
    }

    #[test]
    fn a_failed_unmute_post_keeps_the_media_muted_retries_three_times_and_then_stays_muted() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        s.set_muted(false);
        s.accepted(false, "A", None, t0);
        s.answer_applied();
        assert_eq!(s.take_server_mute(), Some(false));
        assert_eq!(s.server_mute_posted(false, false, t0), Retry { after: Some(secs(2)) });
        assert!(s.effective_muted());
        assert_eq!(s.take_server_mute(), Some(false));
        assert_eq!(s.server_mute_posted(false, false, t0 + secs(2)), Retry { after: Some(secs(2)) });
        assert!(s.effective_muted());
        assert_eq!(s.take_server_mute(), Some(false));
        assert_eq!(s.server_mute_posted(false, false, t0 + secs(4)), Retry { after: Some(secs(2)) });
        assert!(s.effective_muted() && !s.wanted_muted());
        assert_eq!(s.take_server_mute(), Some(false));
        assert_eq!(s.server_mute_posted(false, false, t0 + secs(6)), Retry { after: None });
        // the third retry failed: the media stays muted and the button shows muted again
        assert!(s.effective_muted() && s.wanted_muted());
        assert_eq!(s.take_server_mute(), None);
        // reports of failed posts after the give-up change nothing and do not overflow the count
        for _ in 0..300 {
            assert_eq!(s.server_mute_posted(false, false, t0 + secs(7)), Retry { after: None });
            assert_eq!(s.server_mute_posted(true, false, t0 + secs(7)), Retry { after: None });
        }
        assert!(s.effective_muted() && s.wanted_muted());
        assert_eq!(s.take_server_mute(), None);
        // a new wish starts the count again
        assert_eq!(s.set_muted(false), Some(false));
        assert_eq!(s.server_mute_posted(false, true, t0 + secs(10)), Retry { after: None });
        assert!(!s.effective_muted());
    }

    #[test]
    fn the_server_mute_is_posted_once_at_admission_with_the_wanted_value() {
        let t0 = Instant::now();
        for wanted in [true, false] {
            let mut s = new_session(t0);
            s.set_muted(wanted);
            assert_eq!(s.take_server_mute(), None);
            s.roster_update(&lobby_body(), t0);
            assert_eq!(s.take_server_mute(), None);
            assert!(s.roster_update(&admit_body(), t0).admitted);
            assert_eq!(s.take_server_mute(), Some(wanted));
            assert_eq!(s.take_server_mute(), None);
            s.server_mute_posted(wanted, true, t0);
            assert_eq!(s.take_server_mute(), None);
            // a roster update after admission posts nothing
            s.roster_update(&delta(3, &[(OWN, muted("Sam Self", 3))]), t0);
            assert_eq!(s.take_server_mute(), None);
        }
        // the value wanted at the moment of the admission is the one given
        let mut s = new_session(t0);
        s.set_muted(false);
        s.set_muted(true);
        s.roster_update(&admit_body(), t0);
        assert_eq!(s.take_server_mute(), Some(true));
    }

    #[test]
    fn a_mute_by_the_organizer_shows_and_holds_until_the_user_unmutes() {
        let t0 = Instant::now();
        let own = |version: i64, server: bool| {
            json!({ "version": version, "state": "active", "endpoints": { "ep1": {
                "call": { "mediaStreams": [{ "type": "audio", "serverMuted": server }] },
                "endpointState": { "state": { "isMuted": false } } } } })
        };
        let mut s = new_session(t0);
        s.set_muted(false);
        s.accepted(false, "A", None, t0);
        s.answer_applied();
        s.take_server_mute();
        s.server_mute_posted(false, true, t0);
        assert!(!s.effective_muted());
        s.roster_update(&delta(3, &[(OWN, own(3, true))]), t0);
        assert!(s.wanted_muted() && s.effective_muted());
        assert_eq!(s.take_server_mute(), None);
        // the unmute is posted, and an update that still names the old mute does not undo it
        assert_eq!(s.set_muted(false), Some(false));
        s.server_mute_posted(false, true, t0);
        s.roster_update(&delta(4, &[(OWN, own(4, true))]), t0);
        assert!(!s.effective_muted());
        // the next mute counts again
        s.roster_update(&delta(5, &[(OWN, own(5, false))]), t0);
        s.roster_update(&delta(6, &[(OWN, own(6, true))]), t0);
        assert!(s.effective_muted());
    }

    #[test]
    fn a_name_stays_when_a_later_update_has_none() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        s.roster_update(&delta(1, &[("8:orgid:ann", member("Ann", 1))]), t0);
        let mut later = muted("", 2);
        later["details"] = json!({});
        s.roster_update(&delta(2, &[("8:orgid:ann", later)]), t0);
        assert_eq!(s.view()["people"], json!([{ "name": "Ann", "muted": true, "lobby": false }]));
    }

    #[test]
    fn the_clocks_start_ceiling_acceptance_after_the_join_response_and_lobby() {
        let t0 = Instant::now();
        let at = |n: u64| t0 + secs(n);
        // acceptance before the join response stops the clock
        let mut s = new_session(t0);
        s.accepted(false, "A", None, at(5));
        s.joined(at(10));
        assert_eq!(s.tick(at(10) + secs(46)), None);
        // no acceptance 45 s after the join response ends timeout
        let mut s = new_session(t0);
        s.joined(at(10));
        assert_eq!(s.tick(at(54)), None);
        assert_eq!(s.tick(at(55)), Some(End::Timeout));
        assert_eq!(s.phase(), Phase::Ended);
        // the ceiling ends a join whose POST never returned
        let mut s = new_session(t0);
        assert_eq!(s.tick(at(59)), None);
        assert_eq!(s.tick(at(60)), Some(End::Timeout));
        // the ceiling does not run once the POST returned
        let mut s = new_session(t0);
        s.joined(at(59));
        assert_eq!(s.tick(at(61)), None);
        // the lobby ends after 30 minutes from the acceptance
        let mut s = new_session(t0);
        s.joined(at(4));
        assert_eq!(s.accepted(true, "A", None, at(5)), Accept::Apply);
        assert_eq!(s.phase(), Phase::Lobby);
        assert_eq!(s.tick(at(5) + secs(1799)), None);
        assert_eq!(s.tick(at(5) + secs(1800)), Some(End::Timeout));
        // a meeting has no such clock
        let mut s = new_session(t0);
        s.joined(at(4));
        s.accepted(false, "A", None, at(5));
        assert_eq!(s.tick(at(5) + secs(36000)), None);
        assert_eq!(s.phase(), Phase::In);
        // a roster-admitted session with no acceptance ends timeout 45 s after the join response
        let mut s = new_session(t0);
        s.roster_update(&admit_body(), at(1));
        assert_eq!(s.phase(), Phase::In);
        assert_eq!(s.tick(at(59)), None);
        s.joined(at(3));
        assert_eq!(s.tick(at(47)), None);
        assert_eq!(s.tick(at(48)), Some(End::Timeout));
        // an end stops every clock
        assert_eq!(s.tick(at(10_000)), None);
        // the limits are the ones given
        let limits = JoinLimits { start: secs(5), ..JoinLimits::default() };
        let mut s = Session::new(OWN, t0, limits);
        assert_eq!(s.tick(at(5)), Some(End::Timeout));
    }

    #[test]
    fn an_end_from_outside_has_the_word_of_the_phase_it_found_the_client_in() {
        let (mut s, t0) = play("S4", &["session_view", "phone_event"]);
        assert_eq!((s.phase(), s.end()), (Phase::Ended, Some(End::Removed)));
        assert!(s.answered());
        let view = s.view();
        assert_eq!((view["count"].as_u64(), view["waiting"].as_u64(), view["people"].clone()), (Some(0), Some(0), json!([])));
        assert_eq!(s.remote_end(0, 0), None);
        assert_eq!(s.end(), Some(End::Removed));
        assert_eq!(s.tick(t0 + secs(10_000)), None);
        let (s, _) = play("S5", &["session_view", "phone_event"]);
        assert_eq!((s.phase(), s.end()), (Phase::Ended, Some(End::Denied)));
        assert!(!s.answered());
        let view = s.view();
        assert_eq!((view["count"].as_u64(), view["waiting"].as_u64(), view["people"].clone()), (Some(0), Some(0), json!([])));
        // a removal code before the lobby and in the joining phase reads as the table says
        let t0 = Instant::now();
        let mut s = new_session(t0);
        assert_eq!(s.remote_end(0, 5300), Some(End::Removed));
        let mut s = new_session(t0);
        s.roster_update(&lobby_body(), t0);
        assert_eq!(s.remote_end(603, 0), Some(End::Denied));
        let mut s = new_session(t0);
        assert_eq!(s.remote_end(410, 0), Some(End::Media));
    }

    #[test]
    fn a_local_leave_is_cancelled_before_the_meeting_and_left_in_it_and_a_failure_ends_once() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        assert_eq!(s.local_leave(), Some(End::Cancelled));
        assert_eq!(s.local_leave(), None);
        assert_eq!(s.end(), Some(End::Cancelled));
        let mut s = new_session(t0);
        s.roster_update(&lobby_body(), t0);
        assert_eq!(s.local_leave(), Some(End::Cancelled));
        let mut s = new_session(t0);
        s.roster_update(&admit_body(), t0);
        assert_eq!(s.local_leave(), Some(End::Left));
        assert_eq!(s.end().map(End::word), Some("left"));
        // a failure ends once, the first end wins
        let mut s = new_session(t0);
        assert_eq!(s.fail(End::Refused), Some(End::Refused));
        assert_eq!(s.fail(End::Error), None);
        assert_eq!(s.local_leave(), None);
        assert_eq!(s.remote_end(0, 0), None);
        assert_eq!(s.end(), Some(End::Refused));
        let mut s = new_session(t0);
        assert_eq!(s.remote_end(0, 0), Some(End::Ended));
        assert_eq!(s.fail(End::Media), None);
        assert_eq!(s.end(), Some(End::Ended));
        for word in END_WORDS {
            assert!(!word.is_empty());
        }
    }

    #[test]
    fn nothing_changes_after_the_end() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        s.roster_update(&delta(2, &[(OWN, muted("Sam Self", 2)), ("8:orgid:synthetic-hana", member("Hana", 2))]), t0);
        s.accepted(false, "A", Some(600), t0);
        s.set_muted(false);
        assert_eq!(s.fail(End::Media), Some(End::Media));
        let (period, wanted, answered) = (s.keepalive_period(), s.wanted_muted(), s.answered());
        assert_eq!(s.roster_update(&delta(3, &[("8:orgid:synthetic-ivan", member("Ivan", 3))]), t0), Update { changed: false, admitted: false });
        s.roster_snapshot(&delta(4, &[("8:orgid:synthetic-ivan", member("Ivan", 4))]));
        assert_eq!(s.accepted(false, "B", Some(60), t0), Accept::Ignore);
        assert_eq!(s.accepted(true, "C", None, t0), Accept::Ignore);
        assert_eq!(s.take_answer(true), None);
        assert_eq!(s.take_server_mute(), None);
        assert_eq!(s.set_muted(true), None);
        assert_eq!(s.set_muted(false), None);
        assert_eq!(s.server_mute_posted(false, false, t0), Retry { after: None });
        s.answer_applied();
        s.joined(t0);
        assert_eq!(s.tick(t0 + secs(100_000)), None);
        assert_eq!(s.local_leave(), None);
        assert_eq!(s.remote_end(0, 5000), None);
        assert_eq!(s.fail(End::Error), None);
        assert_eq!((s.phase(), s.end()), (Phase::Ended, Some(End::Media)));
        assert_eq!((s.keepalive_period(), s.wanted_muted(), s.answered()), (period, wanted, answered));
        assert!(s.effective_muted());
        let view = s.view();
        assert_eq!((view["count"].as_u64(), view["waiting"].as_u64(), view["people"].clone()), (Some(0), Some(0), json!([])));
    }

    #[test]
    fn the_view_has_the_keys_of_the_contract_and_an_ended_view_has_no_people() {
        let t0 = Instant::now();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        let mut s = new_session(t0);
        assert_eq!(keys(&s.view()), ["count", "people", "phase", "waiting"]);
        s.roster_update(
            &delta(3, &[("8:orgid:synthetic-hana", member("Hana", 3)), ("8:orgid:synthetic-cara", waiting("Cara", 3)), (OWN, muted("Sam Self", 3))]),
            t0,
        );
        let view = s.view();
        assert_eq!(keys(&view), ["count", "people", "phase", "waiting"]);
        assert!(["joining", "lobby", "in", "ended"].contains(&view["phase"].as_str().unwrap()));
        assert_eq!(view["phase"], "in");
        assert_eq!((view["count"].as_u64(), view["waiting"].as_u64()), (Some(2), Some(1)));
        assert_eq!(view["people"], json!([{ "name": "Hana", "muted": false, "lobby": false }, { "name": "Cara", "muted": false, "lobby": true }]));
        for p in view["people"].as_array().unwrap() {
            assert_eq!(keys(p), ["lobby", "muted", "name"]);
        }
        assert_eq!(s.local_leave(), Some(End::Left));
        let view = s.view();
        assert_eq!(keys(&view), ["count", "end", "people", "phase", "waiting"]);
        assert_eq!((view["phase"].as_str(), view["end"].as_str()), (Some("ended"), Some("left")));
        assert_eq!((view["count"].as_u64(), view["waiting"].as_u64(), view["people"].clone()), (Some(0), Some(0), json!([])));
    }

    #[test]
    fn an_acceptance_before_the_media_keeps_its_answer_and_gives_it_once() {
        let t0 = Instant::now();
        let mut s = new_session(t0);
        // an acceptance with no usable answer is ignored and does not satisfy the clock
        assert_eq!(s.accepted(false, "", None, t0), Accept::Ignore);
        assert_eq!(s.phase(), Phase::Joining);
        s.joined(t0);
        assert_eq!(s.accepted(true, "A", None, t0 + secs(1)), Accept::Apply);
        assert_eq!(s.take_answer(false), None);
        assert_eq!(s.take_answer(false), None);
        assert_eq!(s.accepted(true, "B", None, t0 + secs(2)), Accept::Ignore);
        assert_eq!(s.take_answer(true).as_deref(), Some("A"));
        assert_eq!(s.take_answer(true), None);
        assert_eq!(s.accepted(true, "C", None, t0 + secs(3)), Accept::Ignore);
        assert_eq!(s.take_answer(true), None);
        // the empty acceptance left the 45 s clock running
        let mut s = new_session(t0);
        s.joined(t0);
        assert_eq!(s.accepted(false, "", Some(60), t0 + secs(1)), Accept::Ignore);
        assert_eq!(s.tick(t0 + secs(45)), Some(End::Timeout));
    }

    #[test]
    fn the_keepalive_period_follows_the_acceptance_and_never_exceeds_thirty_five_minutes() {
        let t0 = Instant::now();
        let period = |interval: Option<u64>| {
            let mut s = new_session(t0);
            s.accepted(false, "A", interval, t0);
            s.keepalive_period()
        };
        assert_eq!(period(None), secs(2100));
        assert_eq!(period(Some(2700)), secs(2100));
        assert_eq!(period(Some(2000)), secs(1800));
        assert_eq!(period(Some(600)), secs(540));
        assert_eq!(period(Some(2333)), Duration::from_millis(2_099_700));
        assert_eq!(period(Some(2334)), secs(2100));
        assert_eq!(period(Some(u64::MAX)), secs(2100));
        // a floor of 30 s: the interval 0 and any whose 0.9 share is below it
        assert_eq!(period(Some(0)), secs(30));
        assert_eq!(period(Some(1)), secs(30));
        assert_eq!(period(Some(33)), secs(30));
        assert_eq!(period(Some(34)), Duration::from_millis(30_600));
        // only the first usable acceptance sets it
        let mut s = new_session(t0);
        s.accepted(false, "A", Some(600), t0);
        s.accepted(false, "B", Some(60), t0);
        assert_eq!(s.keepalive_period(), secs(540));
    }

    #[test]
    fn the_keepalive_and_recycle_decisions_are_pure_functions_of_a_given_now_and_the_stop_budget_fits_the_host() {
        let kept = Instant::now();
        let period = secs(2100);
        assert!(!keepalive_due(kept, kept, period));
        assert!(!keepalive_due(kept, kept + period - Duration::from_millis(1), period));
        assert!(keepalive_due(kept, kept + period, period));
        assert!(keepalive_due(kept, kept + period + secs(1), period));
        assert!(!keepalive_due(kept + secs(5), kept, period));
        // no call, no teardown record, idle above the limit
        let limit = secs(60);
        assert!(recycle_due(true, true, secs(61), limit));
        assert!(!recycle_due(true, true, secs(60), limit));
        assert!(!recycle_due(true, true, secs(10), limit));
        assert!(!recycle_due(false, true, secs(61), limit));
        assert!(!recycle_due(true, false, secs(61), limit));
        assert!(!recycle_due(false, false, secs(61), limit));
        // the limits
        let l = JoinLimits::default();
        assert_eq!((l.start, l.accept, l.lobby, l.post), (secs(60), secs(45), secs(1800), secs(10)));
        assert_eq!((l.cancel_wait, l.leave, l.media_close, l.teardown, l.acquire, l.endpoint_stop), (secs(6), secs(5), secs(4), secs(11), secs(20), secs(5)));
        assert_eq!(l.mute_retry, secs(2));
        assert_eq!(l.teardown, l.cancel_wait + l.leave.max(l.media_close));
        assert_eq!(l.stop_budget(), secs(16));
        assert!(l.stop_budget() < secs(25));
        let short = JoinLimits { teardown: Duration::from_millis(300), endpoint_stop: Duration::from_millis(120), ..JoinLimits::default() };
        assert_eq!(short.stop_budget(), Duration::from_millis(420));
        let huge = JoinLimits { teardown: Duration::MAX, ..JoinLimits::default() };
        assert_eq!(huge.stop_budget(), Duration::MAX);
    }

    fn conversation() -> Conversation {
        Conversation::joined("chain", "part", serde_json::Map::new())
    }

    fn joined_answer() -> Joined {
        Joined { conversation: conversation(), roster: Value::Null, at: None }
    }

    #[test]
    fn a_join_answer_after_the_drain_took_the_subscription_is_not_left_a_second_time() {
        let staged = Staged::default();
        assert!(staged.put_subscribed(conversation()).is_none());
        let (_, target) = staged.close_leaving(Ending::default(), None);
        assert!(target.is_some(), "the drain leaves the subscription");
        assert!(staged.put_joined(joined_answer()).is_some(), "a late join answer is handed back to the task");
        assert!(!staged.late_join_leave_due(), "and the task does not leave it: one conversation, one leave");
        assert_eq!(staged.settle(Ending::default()).owed, 1);
        // nothing for the drain to leave: the late answer is the task's to leave
        let staged = Staged::default();
        let (_, target) = staged.close_leaving(Ending::default(), None);
        assert!(target.is_none());
        assert!(staged.put_joined(joined_answer()).is_some());
        assert!(staged.late_join_leave_due());
    }

    #[test]
    fn a_post_dropped_as_abandoned_is_owed_in_the_step_that_ends_its_flight() {
        let staged = Staged::default();
        staged.posting(true);
        staged.posted(true);
        let tally = staged.settle(Ending::default());
        assert_eq!((tally.owed, tally.abandoned), (1, 1), "an abandoned POST is owed and counted whenever `settle` runs after it");
        let staged = Staged::default();
        staged.posting(true);
        staged.posted(false);
        let tally = staged.settle(Ending::default());
        assert_eq!((tally.owed, tally.abandoned), (0, 0), "a POST that came back owes nothing");
        let staged = Staged::default();
        staged.posting(true);
        let tally = staged.settle(Ending::default());
        assert_eq!((tally.owed, tally.abandoned), (1, 1), "a POST still in flight at the settle is abandoned");
    }
}
