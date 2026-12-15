//! The calling worker of one light account (mode serve of calling-live-host.mjs), on the IPC channel the light host
//! forks it with (agent/calls.rs): registered for its calls, it reports the call of the moment every 500 ms
//! ({call: {caller, since, seen, ringing, active, ended, answered, muted}}), runs the commands of the app ({id, op:
//! call | answer | hangup | mute}, answered {command: id, ok, error}), asks for a fresh Skype token ({refreshToken})
//! when a call outlives it, and recycles itself after 45 idle minutes. The audio goes to the web app's audio hub.

use super::bridge::Hub;
use super::codec::FRAME_20;
use super::media::{Media, relay_servers};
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
    /// the relay of an incoming call, fetched while it rings
    prefetch: Option<Prefetch>,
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

    /// The keepalives of the call, sent from a task of their own; one still on its way is replaced.
    fn keep_alive(&mut self, e: &Arc<Endpoint>) {
        let (e, conversation, leg, links) = (e.clone(), self.conversation().clone(), self.call_leg.clone(), self.links.clone());
        self.keepalive = Some(Task::spawn(async move { conversation.keep_alive(&e, leg.as_deref(), &links).await }));
        self.kept = Instant::now();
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
                Err(err) => eprintln!("calling: registration failed ({})", crate::agent::text_of(&err)),
            }
        }));
    }

    /// A state change of the Trouter connection. A new socket needs the registration again and a call in progress its links
    /// on that socket, and neither waits for the other or for the loop; no change of the connection ends the call or the
    /// worker.
    fn on_link(&mut self, link: Link) {
        match link {
            Link::Up { reconnected, .. } => {
                self.refusal.clear();
                if !reconnected {
                    return;
                }
                self.register_in_background("reconnect", true);
                let Some(call) = self.call.as_mut().filter(|c| c.state != State::Ended) else { return };
                call.relink(CallLinks::new(&self.e));
                call.keep_alive(&self.e);
            }
            Link::Lost { reason, retry_in } => {
                eprintln!("calling: trouter lost ({reason}), next try in {} s", retry_in.as_secs());
                if reason == "unauthorized" {
                    self.refusal.refused(self.e.token());
                }
            }
        }
    }

    /// A media session through the relay of the tenant, `cached` when given, else fetched now; the speaker goes to the
    /// hub of the call.
    async fn media(&self, hub: Option<Arc<Hub>>, cached: Option<Relay>) -> R<(Arc<Media>, RelaySource)> {
        let (r, source) = relay_or(cached, relay(&self.e.http, &self.account_now())).await?;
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
        Ok((media, source))
    }

    async fn hub() -> Option<Arc<Hub>> {
        let url = std::env::var("CALL_AUDIO_URL").ok().filter(|u| !u.is_empty())?;
        let token = std::env::var("CALL_AUDIO_TOKEN_FILE").ok().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| t.trim().to_string());
        match Hub::connect(&url, token.as_deref()).await {
            Ok(h) => Some(Arc::new(h)),
            Err(e) => {
                eprintln!("calling: audio hub: {e}");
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

    /// A request of the service on Trouter: answered at once, then acted on.
    async fn on_request(&mut self, req: Request) {
        let body = req.json();
        if std::env::var("CALLING_DEBUG").is_ok() {
            eprintln!("{}", json!({ "callback": req.name(), "body": body }));
        }
        if let Some(inc) = Incoming::of(&body) {
            self.e.trouter.answer(&req, 200, "");
            if self.call.is_none() && first_time(&mut self.seen, &inc, Instant::now()) {
                self.ring(inc).await;
            }
            return;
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
                        Err(e) => eprintln!("calling: media answer acknowledgement: {e}"),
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
                        }
                        Err(e) => {
                            eprintln!("calling: answer of the far end: {e}");
                            call.state = State::Ended;
                        }
                    }
                }
            }
            Event::Ended(_) => call.state = State::Ended,
            _ => {}
        }
    }

    /// An incoming call: attached, ringing, reported until answered, declined, or gone.
    async fn ring(&mut self, inc: Incoming) {
        let links = CallLinks::new(&self.e);
        let attached = match attach(&self.e, &inc, &links).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("calling: attach: {e}");
                return;
            }
        };
        let rang = attached.ringing(&self.e).await;
        if let Err(e) = &rang {
            eprintln!("calling: ringing: {e}");
        }
        let prefetch = rang.is_ok().then(|| {
            let (http, account) = (self.e.http.clone(), self.account_now());
            Prefetch::start(async move { relay(&http, &account).await })
        });
        let caller = if inc.caller.is_empty() { "Incoming call".to_string() } else { inc.caller.clone() };
        self.call = Some(Call {
            caller,
            since: crate::agent::now_ms(),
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
            prefetch,
        });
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
        if end && let Some(call) = self.call.as_mut() {
            call.state = State::Ended;
        }
        other(reason)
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
                let hub = Self::hub().await;
                let (media, _) = self.media(hub.clone(), None).await?;
                let offer = media.offer().await?;
                let links = CallLinks::new(&self.e);
                let conv = Conversation::create(&self.e, &links, &[json!({ "id": peer, "participantId": uuid() })], &offer).await?;
                Self::start_audio(&media, hub.clone());
                let name = m.get("name").and_then(Value::as_str).unwrap_or(peer).to_string();
                self.call = Some(Call {
                    caller: name,
                    since: crate::agent::now_ms(),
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
                    prefetch: None,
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
                let hub = Self::hub().await;
                let cached = self.call.as_ref().and_then(|c| c.prefetch.as_ref()).and_then(|p| p.fresh(Instant::now()));
                let media = match self.media(hub.clone(), cached).await {
                    Ok((m, _)) => m,
                    Err(err) => return Err(self.answer_failed(hub, None, "media", &err, false).await),
                };
                let answer = match media.accept_offer(&offer).await {
                    Ok(a) => a,
                    Err(err) => return Err(self.answer_failed(hub, Some(media), "offer", &err, true).await),
                };
                if std::env::var("CALLING_DEBUG").is_ok() {
                    eprintln!("{}", json!({ "offer": offer, "answer": answer }));
                }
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
                call.state = State::Ended;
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
        if call.state == State::Ringing && call.started.elapsed() > RING_FOR {
            call.state = State::Ended;
        }
        if let Some(media) = &call.media {
            use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState as S;
            if matches!(media.state(), S::Failed | S::Closed) && call.state != State::Ringing {
                call.state = State::Ended;
            }
        }
        if call.state == State::Connected && call.kept.elapsed() > KEEP_ALIVE {
            call.keep_alive(&self.e);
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
        if let Some(call) = self.call.take() {
            if call.state != State::Ended {
                let _ = match (&call.side, call.state) {
                    (Side::Incoming { attached, .. }, State::Ringing) => attached.decline(&self.e).await,
                    _ => call.conversation().leave(&self.e).await,
                };
            }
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
            prefetch: None,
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
        let (trouter, registrar, controller) = (local_trouter().await, local_registrar(200).await, local_registrar(200).await);
        let (e, requests, _links) = started(&trouter, &registrar).await.expect("started");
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
}
