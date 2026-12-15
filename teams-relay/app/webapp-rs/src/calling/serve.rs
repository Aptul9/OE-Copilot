//! The calling worker of one light account (mode serve of calling-live-host.mjs), on the IPC channel the light host
//! forks it with (agent/calls.rs): registered for its calls, it reports the call of the moment every 500 ms
//! ({call: {caller, since, seen, ringing, active, ended, answered, muted}}), runs the commands of the app ({id, op:
//! call | answer | hangup | mute}, answered {command: id, ok, error}), asks for a fresh Skype token ({refreshToken})
//! when a call outlives it, and recycles itself after 45 idle minutes. The audio goes to the web app's audio hub.

use super::bridge::Hub;
use super::codec::FRAME_20;
use super::media::{Media, relay_servers};
use super::report::Report;
use super::signaling::{
    Account, Attached, CallLinks, Conversation, EarlyAnswers, Endpoint, Event, Incoming, REGISTER_RETRY, Relay, attach, event_of, relay, uuid,
};
use super::trouter::{Link, Request};
use super::{Fail, R};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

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
}

impl Call {
    fn conversation(&self) -> &Conversation {
        match &self.side {
            Side::Incoming { attached, .. } => &attached.conversation,
            Side::Outgoing { conv } => conv,
        }
    }

    fn report(&self) -> Value {
        json!({ "call": {
            "caller": self.caller,
            "since": self.since,
            "seen": crate::agent::now_ms(),
            "ringing": self.state == State::Ringing,
            "active": matches!(self.state, State::Connecting | State::Connected),
            "ended": self.state == State::Ended,
            "answered": self.answered,
            "muted": self.muted,
        }})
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
        self.report.step("end", reason);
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
        let s = self.hub.as_ref()?.stats();
        let hub = self.hub.as_ref()?;
        let target = hub.bridge.lock().map(|b| b.target).unwrap_or(0);
        let rtp = |f: fn(&super::media::Counters) -> u64| self.media.as_ref().map(|m| f(&m.counters)).unwrap_or(0);
        Some(json!({ "callAudio": {
            "upPackets": s.up, "downPackets": s.down, "underruns": s.underruns, "targetMs": target / 48, "maxTargetMs": s.max_target / 48,
            "quietDroppedMs": s.quiet_samples / 48, "droppedMs": s.dropped_samples / 48, "micSkippedMs": 0, "loopP99Ms": 0, "loopMaxMs": 0,
            "rtpSent": rtp(|c| c.sent.load(Ordering::Relaxed)), "rtpReceived": rtp(|c| c.received.load(Ordering::Relaxed)),
            "rtpUndecoded": rtp(|c| c.undecoded.load(Ordering::Relaxed)),
        }}))
    }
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
    clock: Box<dyn Fn() -> Instant + Send>,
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
                let Some(call) = self.call.as_mut().filter(|c| c.state != State::Ended) else { return };
                let moved = call.surl != surl;
                call.surl = surl;
                call.report.step("trouter-up", if moved { "surl changed" } else { "same surl" });
                call.relink(CallLinks::new(&self.e));
                call.keep_alive(&self.e, "reconnect");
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
    async fn media(&self, hub: Option<Arc<Hub>>, cached: Option<Relay>, chosen: &mut Option<RelaySource>) -> R<Arc<Media>> {
        let (r, source) = relay_or(cached, relay(&self.e.http, &self.account_now())).await?;
        *chosen = Some(source);
        let (speaker, mut heard) = mpsc::unbounded_channel::<Vec<i16>>();
        let media = Arc::new(Media::new(relay_servers(&r), speaker).await?);
        tokio::spawn(async move {
            while let Some(pcm) = heard.recv().await {
                if let Some(h) = &hub {
                    h.speaker(&pcm);
                }
            }
        });
        eprintln!("calling: relay {source:?}");
        Ok(media)
    }

    async fn hub() -> Option<Arc<Hub>> {
        let url = std::env::var("CALL_AUDIO_URL").ok().filter(|u| !u.is_empty())?;
        let token = std::env::var("CALL_AUDIO_TOKEN_FILE").ok().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| t.trim().to_string());
        match Hub::connect(&url, token.as_deref()).await {
            Ok(h) => Some(Arc::new(h)),
            Err(_) => {
                eprintln!("calling: audio hub unavailable");
                None
            }
        }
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
            Some(Ok(_)) if self.call.is_some() => Push::Skipped(not_rung(evt, "busy")),
            Some(Ok(inc)) if !first_time(&mut self.seen, &inc, now) => Push::Skipped(not_rung(evt, "repeat")),
            Some(Ok(inc)) => Push::Ring(Box::new(inc)),
        }
    }

    /// A request of the service on Trouter: answered at once, then acted on.
    async fn on_request(&mut self, req: Request) {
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
        let ack = if matches!(ev, Event::Accepted { .. }) { CallLinks::acknowledgement(&self.e).to_string() } else { String::new() };
        self.e.trouter.answer(&req, 200, &ack);
        let Some(call) = self.call.as_mut() else { return };
        match ev {
            Event::MediaAnswer { endpoint, answer, ack } => {
                if let Side::Outgoing { conv } = &call.side {
                    call.early.add(&endpoint, &answer);
                    match conv.acknowledge_media(&self.e, &ack).await {
                        Ok(s) if (200..300).contains(&s) => {}
                        Ok(s) => eprintln!("calling: media answer acknowledgement {s}"),
                        Err(e) => eprintln!("calling: media answer acknowledgement: {}", safe(&e)),
                    }
                }
            }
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
            Event::Ended(_) => call.end("remote end"),
            _ => {}
        }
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
    async fn dial(&self, peer: &str, report: &mut Report) -> R<(Arc<Media>, Option<Arc<Hub>>, Conversation, CallLinks)> {
        let hub = Self::hub().await;
        let mut chosen = None;
        let made = self.media(hub.clone(), None, &mut chosen).await;
        if let Some(source) = chosen {
            report.step("relay", source.name());
        }
        let media = made?;
        let offer = media.offer().await?;
        let links = CallLinks::new(&self.e);
        let conv = Conversation::create(&self.e, &links, &[json!({ "id": peer, "participantId": uuid() })], &offer).await?;
        Self::start_audio(&media, hub.clone());
        Ok((media, hub, conv, links))
    }

    async fn command(&mut self, m: &Map<String, Value>) -> R<()> {
        let op = m.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "call" => {
                if self.call.is_some() {
                    return Err(other("call already active"));
                }
                let peer = m.get("peer").and_then(Value::as_str).unwrap_or("");
                if !regex::Regex::new(r"(?i)^8:orgid:[a-f0-9-]{36}$").expect("fixed").is_match(peer) {
                    return Err(other("invalid peer"));
                }
                let since = crate::agent::now_ms();
                let mut report = Report::new(since, "out", peer, false, false);
                let (media, hub, conv, links) = match self.dial(peer, &mut report).await {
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
                });
                Ok(())
            }
            "answer" => {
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
                let media = match made {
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
                call.hub = hub;
                call.state = State::Connected;
                call.answered = true;
                Ok(())
            }
            "hangup" => {
                let Some(call) = self.call.as_mut() else { return Err(other("no current call")) };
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

    /// Every 500 ms: the call reported, ended when its media failed or it rang too long, kept alive, cleared once ended.
    async fn tick(&mut self) {
        if self.e.registration_due_now() {
            self.register_in_background("renewal", false);
        }
        let Some(call) = self.call.as_mut() else { return };
        call.collect();
        if call.state == State::Ringing && call.started.elapsed() > RING_FOR {
            call.end("ring expired");
        }
        if let Some(media) = &call.media {
            use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState as S;
            if matches!(media.state(), S::Failed | S::Closed) && call.state != State::Ringing {
                call.end("media failed");
            }
        }
        if call.state == State::Connected && call.kept.elapsed() > KEEP_ALIVE {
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
            call.collect();
            call.finish(&self.state_dir).await;
            if let Some(h) = &call.hub {
                h.close();
            }
            if let Some(m) = &call.media {
                m.close().await;
            }
            self.call = None;
            self.idle_since = Instant::now();
        }
    }

    /// The end of the worker: the call left, the registration removed with its marker.
    async fn stop(&mut self) {
        self.registering = None;
        self.asking = None;
        if let Some(mut call) = self.call.take() {
            if call.state != State::Ended {
                let _ = match (&call.side, call.state) {
                    (Side::Incoming { attached, .. }, State::Ringing) => attached.decline(&self.e).await,
                    _ => call.conversation().leave(&self.e).await,
                };
                call.end("worker stopped");
            }
            call.collect();
            call.finish(&self.state_dir).await;
            if let Some(m) = &call.media {
                m.close().await;
            }
        }
        self.e.stop().await;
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
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::spawn(async move {
            term.recv().await;
            term_tx.send_replace(true);
        });
    }
    let mut links = Some(links);
    let mut w = Worker::new(Arc::new(e), out, state_dir, token_expiry);
    w.send(json!({ "stage": "worker-ready" }));
    drive(&mut w, &mut requests, &mut links, &mut inbox, &mut stop, Duration::from_millis(500)).await;
    w.stop().await;
    0
}

impl Worker {
    fn new(e: Arc<Endpoint>, out: Out, state_dir: PathBuf, token_expiry: Instant) -> Worker {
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
            clock: Box::new(Instant::now),
        }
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
            msg = inbox.recv() => match msg {
                Some(Value::Object(m)) if m.contains_key("op") => w.run(&m).await,
                Some(m) if m.get("tokenUpdated").is_some() => w.token_arrived(),
                Some(_) => {}
                None => break,
            },
            _ = tick.tick() => {
                w.tick().await;
                if w.call.is_none() && w.idle_since.elapsed() > RECYCLE {
                    break;
                }
            }
            _ = async { match deadline { Some(d) => tokio::time::sleep_until(d).await, None => std::future::pending::<()>().await } } => w.refresh_timed_out(),
            _ = terminated(stop) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::signaling::tests::{LocalRegistrar, LocalTrouter, local_registrar, local_trouter, started};
    use super::*;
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
    async fn settled(what: &str, mut done: impl FnMut() -> bool) {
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
    struct Rig {
        w: Worker,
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
    async fn new_rig_with(http: Option<reqwest::Client>) -> Rig {
        let (trouter, registrar, controller) = (local_trouter().await, local_registrar(200).await, local_registrar(200).await);
        let (mut e, requests, _links) = started(&trouter, &registrar).await.expect("started");
        if let Some(http) = http {
            e.http = http;
        }
        let (worker_end, host_end) = UnixStream::pair().expect("pair");
        let (out, inbox) = crate::agent::ipc::open(worker_end);
        let (to_worker, from_worker) = crate::agent::ipc::open(host_end);
        let dir = state_with("tok-1");
        let endpoint = Arc::new(e);
        let clock = Clock { base: Instant::now(), ms: Arc::new(AtomicU64::new(0)) };
        let mut w = Worker::new(endpoint.clone(), out, dir.clone(), clock.base + Duration::from_secs(3600));
        w.wait = Duration::from_millis(50);
        w.clock = Box::new({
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
            let mut driving = std::pin::pin!(drive(&mut w, &mut requests, &mut links, &mut inbox, &mut stop, Duration::from_millis(10)));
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

    async fn in_local<F: Future>(f: F) -> F::Output {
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
    fn request(id: u64, body: &Value) -> Request {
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
}
