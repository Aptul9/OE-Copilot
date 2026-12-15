//! The calling worker of one light account (mode serve of calling-live-host.mjs), on the IPC channel the light host
//! forks it with (agent/calls.rs): registered for its calls, it reports the call of the moment every 500 ms
//! ({call: {caller, since, seen, ringing, active, ended, answered, muted}}), runs the commands of the app ({id, op:
//! call | answer | hangup | mute}, answered {command: id, ok, error}), asks for a fresh Skype token ({refreshToken})
//! when a call outlives it, and recycles itself after 45 idle minutes. The audio goes to the web app's audio hub.

use super::bridge::Hub;
use super::codec::FRAME_20;
use super::media::{Media, relay_servers};
use super::signaling::{Account, Attached, CallLinks, Conversation, EarlyAnswers, Endpoint, Event, Incoming, REGISTER_RETRY, attach, event_of, relay, uuid};
use super::trouter::{Link, Request};
use super::{Fail, R};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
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
    e: Endpoint,
    out: Out,
    state_dir: PathBuf,
    call: Option<Call>,
    idle_since: Instant,
    token_expiry: Instant,
    /// commands that came while a fresh token was awaited: run right after
    pending: Vec<Map<String, Value>>,
    /// the pushes rung for in the last two minutes
    seen: HashMap<(String, String), Instant>,
    /// the token Trouter refused, until another one is current
    refusal: Refusal,
    /// set on SIGTERM
    stop: watch::Receiver<bool>,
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

    fn due(&self, now: Instant) -> bool {
        self.refused.is_some() && self.tried.is_none_or(|t| now.saturating_duration_since(t) >= REGISTER_RETRY)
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

/// What a try to replace the refused token came to.
#[derive(Debug, PartialEq)]
enum Retry {
    NotDue,
    Replaced,
    Same,
}

/// Asks for a fresh token when one is due, with the answer of `ask` (the token the host gave, None when it gave none).
async fn retry_refusal(refusal: &mut Refusal, now: Instant, current: &mut String, ask: impl Future<Output = Option<String>>) -> Retry {
    if !refusal.due(now) {
        return Retry::NotDue;
    }
    refusal.tried(now);
    if let Some(token) = ask.await {
        *current = token;
    }
    if refusal.settled(current) { Retry::Replaced } else { Retry::Same }
}

async fn terminated(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Asks the light host for a fresh token (`send` of {refreshToken}) and waits `wait` for its {tokenUpdated}: the token of
/// the discovery then, None when the host stays silent, the channel ends, `stop` is set or the discovery has none.
/// Commands that arrive meanwhile go to `pending`.
async fn ask_host(
    send: impl Fn(Value),
    inbox: &mut mpsc::UnboundedReceiver<Value>,
    stop: &mut watch::Receiver<bool>,
    state_dir: &Path,
    wait: Duration,
    pending: &mut Vec<Map<String, Value>>,
) -> Option<(String, Instant)> {
    send(json!({ "refreshToken": true }));
    let end = tokio::time::Instant::now() + wait;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end) => return None,
            _ = terminated(stop) => return None,
            msg = inbox.recv() => match msg {
                Some(m) if m.get("tokenUpdated").is_some() => return granted(state_dir),
                Some(Value::Object(m)) if m.contains_key("op") => pending.push(m),
                Some(_) => {}
                None => return None,
            },
        }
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

    /// The Skype token, renewed through the light host once it ends within 5 minutes, or at once when `force`; the token
    /// the host gave, None when it gave none.
    async fn fresh_token(&mut self, inbox: &mut mpsc::UnboundedReceiver<Value>, force: bool) -> Option<String> {
        if !force && Instant::now() + Duration::from_secs(300) < self.token_expiry {
            return None;
        }
        let out = &self.out;
        let send = |v: Value| {
            out.send(&v);
        };
        let (token, expiry) = ask_host(send, inbox, &mut self.stop, &self.state_dir, REFRESH_WAIT, &mut self.pending).await?;
        self.e.set_token(&token);
        self.token_expiry = expiry;
        Some(token)
    }

    /// The refused token asked for again when it is due: the answer of the host comes through the inbox like any other.
    async fn retry_refused(&mut self, inbox: &mut mpsc::UnboundedReceiver<Value>) {
        let mut refusal = std::mem::take(&mut self.refusal);
        let mut current = self.e.token();
        let outcome = retry_refusal(&mut refusal, Instant::now(), &mut current, self.fresh_token(inbox, true)).await;
        self.refusal = refusal;
        match outcome {
            Retry::NotDue => {}
            Retry::Replaced => eprintln!("calling: Skype token replaced"),
            Retry::Same => eprintln!("calling: no new Skype token, next try in {} s", REGISTER_RETRY.as_secs()),
        }
    }

    /// A token the host sent after its wait was over.
    fn late_token(&mut self) {
        if let Some((token, expiry)) = granted(&self.state_dir) {
            self.e.set_token(&token);
            self.token_expiry = expiry;
            self.refusal.settled(&token);
        }
    }

    /// Registers the current callback; a failure is logged, the endpoint tries again a minute later.
    async fn register_now(&self, kind: &str) {
        match self.e.register().await {
            Ok(()) => eprintln!("calling: registered ({kind})"),
            Err(err) => eprintln!("calling: registration failed ({})", crate::agent::text_of(&err)),
        }
    }

    /// A state change of the Trouter connection. A new socket needs the registration again and a call in progress its links
    /// on that socket; neither depends on the other, and no change of the connection ends the call or the worker.
    async fn on_link(&mut self, link: Link, inbox: &mut mpsc::UnboundedReceiver<Value>) {
        match link {
            Link::Up { reconnected, .. } => {
                self.refusal.clear();
                if !reconnected {
                    return;
                }
                self.register_now("reconnect").await;
                let Some(call) = self.call.as_mut().filter(|c| c.state != State::Ended) else { return };
                call.relink(CallLinks::new(&self.e));
                call.conversation().keep_alive(&self.e, call.call_leg.as_deref(), &call.links).await;
            }
            Link::Lost { reason, retry_in } => {
                eprintln!("calling: trouter lost ({reason}), next try in {} s", retry_in.as_secs());
                if reason == "unauthorized" {
                    self.refusal.refused(self.e.token());
                    self.retry_refused(inbox).await;
                }
            }
        }
    }

    /// A media session through the relay of the tenant; the speaker goes to the hub of the call.
    async fn media(&self, hub: Option<Arc<Hub>>) -> R<Arc<Media>> {
        let r = relay(&self.e.http, &self.account_now()).await?;
        let (speaker, mut heard) = mpsc::unbounded_channel::<Vec<i16>>();
        let media = Arc::new(Media::new(relay_servers(&r), speaker).await?);
        tokio::spawn(async move {
            while let Some(pcm) = heard.recv().await {
                if let Some(h) = &hub {
                    h.speaker(&pcm);
                }
            }
        });
        Ok(media)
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
        if let Err(e) = attached.ringing(&self.e).await {
            eprintln!("calling: ringing: {e}");
        }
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
                let media = self.media(hub.clone()).await?;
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
                let media = match self.media(hub.clone()).await {
                    Ok(m) => m,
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
            self.register_now("renewal").await;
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
            call.kept = Instant::now();
            call.conversation().keep_alive(&self.e, call.call_leg.as_deref(), &call.links).await;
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
    let mut w = Worker {
        e,
        out,
        state_dir,
        call: None,
        idle_since: Instant::now(),
        token_expiry,
        pending: vec![],
        seen: HashMap::new(),
        refusal: Refusal::default(),
        stop: stop.clone(),
    };
    w.send(json!({ "stage": "worker-ready" }));
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        // the token renewed ahead of its end, idle or in a call: a call that rings needs it at once (attach, progress,
        // accept), and the lifetime of a Skype token follows the access token it came from (1260 s seen, 2026-11-15)
        if Instant::now() + Duration::from_secs(300) >= w.token_expiry {
            w.fresh_token(&mut inbox, false).await;
            if Instant::now() >= w.token_expiry {
                eprintln!("calling: no fresh Skype token, worker ended");
                break;
            }
        }
        w.retry_refused(&mut inbox).await;
        for m in std::mem::take(&mut w.pending) {
            w.run(&m).await;
        }
        tokio::select! {
            req = requests.recv() => match req {
                Some(r) => w.on_request(r).await,
                None => {
                    eprintln!("calling: Trouter connection lost");
                    break;
                }
            },
            link = next_link(&mut links) => w.on_link(link, &mut inbox).await,
            msg = inbox.recv() => match msg {
                Some(Value::Object(m)) if m.contains_key("op") => w.run(&m).await,
                Some(m) if m.get("tokenUpdated").is_some() => w.late_token(),
                Some(_) => {}
                None => break,
            },
            _ = tick.tick() => {
                w.tick().await;
                if w.call.is_none() && w.idle_since.elapsed() > RECYCLE {
                    break;
                }
            }
            _ = terminated(&mut stop) => break,
        }
    }
    w.stop().await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::AtomicU32;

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
        let mut r = Refusal::default();
        let t0 = Instant::now();
        assert!(!r.due(t0));
        r.refused("old".into());
        assert!(r.due(t0));
        r.tried(t0);
        assert!(!r.due(t0 + Duration::from_secs(59)));
        assert!(r.due(t0 + Duration::from_secs(60)));
        r.tried(t0 + Duration::from_secs(60));
        assert!(!r.settled("old"));
        assert!(!r.due(t0 + Duration::from_secs(61)));
        assert!(r.settled("new"));
        assert!(!r.due(t0 + Duration::from_secs(600)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_host_is_asked_once_and_the_commands_that_come_meanwhile_are_kept() {
        let dir = state_with("t-2");
        let (tx, mut inbox) = mpsc::unbounded_channel();
        let (_stop_tx, mut stop) = watch::channel(false);
        let sent = Cell::new(0);
        let send = |v: Value| {
            assert_eq!(v, json!({ "refreshToken": true }));
            sent.set(sent.get() + 1);
        };
        for m in [json!({ "id": 1, "op": "hangup" }), json!({ "noise": true }), json!("text"), json!({ "tokenUpdated": true })] {
            tx.send(m).expect("open");
        }
        let mut pending = vec![];
        let got = ask_host(send, &mut inbox, &mut stop, &dir, Duration::from_secs(20), &mut pending).await;
        assert_eq!(got.map(|g| g.0), Some("t-2".to_string()));
        assert_eq!(sent.get(), 1);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["op"], "hangup");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_host_a_closed_inbox_a_bad_discovery_and_a_stop_give_no_token() {
        let dir = state_with("t-2");
        let (tx, mut inbox) = mpsc::unbounded_channel::<Value>();
        let (stop_tx, mut stop) = watch::channel(false);
        let mut pending = vec![];
        let started = tokio::time::Instant::now();
        assert!(ask_host(|_| {}, &mut inbox, &mut stop, &dir, Duration::from_secs(20), &mut pending).await.is_none());
        assert!(started.elapsed() >= Duration::from_secs(20));

        std::fs::write(dir.join("discovery.json"), "{}").expect("write");
        tx.send(json!({ "tokenUpdated": true })).expect("open");
        assert!(ask_host(|_| {}, &mut inbox, &mut stop, &dir, Duration::from_secs(20), &mut pending).await.is_none());

        stop_tx.send_replace(true);
        let started = tokio::time::Instant::now();
        assert!(ask_host(|_| {}, &mut inbox, &mut stop, &dir, Duration::from_secs(20), &mut pending).await.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));

        drop(tx);
        let (_keep, mut stop) = watch::channel(false);
        assert!(ask_host(|_| {}, &mut inbox, &mut stop, &dir, Duration::from_secs(20), &mut pending).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_or_unchanged_refresh_is_asked_again_a_minute_later_and_a_new_token_ends_it() {
        let dir = state_with("old");
        let (tx, mut inbox) = mpsc::unbounded_channel::<Value>();
        let (_stop_tx, mut stop) = watch::channel(false);
        let sent = Cell::new(0);
        let send = |_: Value| sent.set(sent.get() + 1);
        let mut pending = vec![];
        let wait = Duration::from_secs(20);
        let mut refusal = Refusal::default();
        refusal.refused("old".into());
        let mut current = "old".to_string();
        let t0 = Instant::now();

        // the host never answers
        let ask = async { ask_host(&send, &mut inbox, &mut stop, &dir, wait, &mut pending).await.map(|g| g.0) };
        assert_eq!(retry_refusal(&mut refusal, t0, &mut current, ask).await, Retry::Same);
        assert_eq!((sent.get(), current.as_str()), (1, "old"));

        // not due within the minute: the host is not asked
        let ask = async { ask_host(&send, &mut inbox, &mut stop, &dir, wait, &mut pending).await.map(|g| g.0) };
        assert_eq!(retry_refusal(&mut refusal, t0 + Duration::from_secs(59), &mut current, ask).await, Retry::NotDue);
        assert_eq!(sent.get(), 1);

        // the host answers with the token it already had
        tx.send(json!({ "tokenUpdated": true })).expect("open");
        let ask = async { ask_host(&send, &mut inbox, &mut stop, &dir, wait, &mut pending).await.map(|g| g.0) };
        assert_eq!(retry_refusal(&mut refusal, t0 + Duration::from_secs(60), &mut current, ask).await, Retry::Same);
        assert_eq!((sent.get(), current.as_str()), (2, "old"));
        assert!(refusal.due(t0 + Duration::from_secs(120)));

        // the host answers with another token
        grant(&dir, "new");
        tx.send(json!({ "tokenUpdated": true })).expect("open");
        let ask = async { ask_host(&send, &mut inbox, &mut stop, &dir, wait, &mut pending).await.map(|g| g.0) };
        assert_eq!(retry_refusal(&mut refusal, t0 + Duration::from_secs(120), &mut current, ask).await, Retry::Replaced);
        assert_eq!((sent.get(), current.as_str()), (3, "new"));
        assert!(!refusal.due(t0 + Duration::from_secs(600)));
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
}
