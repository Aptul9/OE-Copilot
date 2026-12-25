//! The libwebrtc backend, behind the cargo feature of that name: one peer connection on a factory of its own, a feeder
//! thread that pushes the microphone to the native source every 10 ms, a sink task per received track and a poller of
//! the statistics once a second. Libwebrtc sees an audio-only session with mid 0; the dialect layer restores the shape of
//! the Teams offer. Everything that reaches libwebrtc is checked first (`input`), closures given to it catch panics and
//! reach the runtime through the handle captured in `Media::new`.

mod input;
#[cfg(test)]
mod edges;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod threads;

use super::{Counters, IceServer, LinkState, Microphone, NextAnswer, Reanswer};
use crate::calling::codec::{FRAME_10, FRAME_20, RATE};
use crate::calling::sdp::{self, OfferExtras};
use crate::calling::{Fail, R};
use futures_util::{FutureExt, StreamExt};
use libwebrtc::MediaType;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::{AudioSourceOptions, native::NativeAudioSource};
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::audio_track::RtcAudioTrack;
use libwebrtc::media_stream_track::MediaStreamTrack;
use libwebrtc::ice_candidate::IceCandidate;
use libwebrtc::peer_connection::{AnswerOptions, IceGatheringState, OfferOptions, PeerConnection, PeerConnectionState, TrackEvent};
use libwebrtc::peer_connection_factory::{
    ContinualGatheringPolicy, IceServer as NativeIceServer, IceTransportsType, PeerConnectionFactory, RtcConfiguration, native::PeerConnectionFactoryExt,
};
use libwebrtc::rtp_parameters::RtpCodecCapability;
use libwebrtc::session_description::{SdpType, SessionDescription};
use libwebrtc::stats::RtcStats;
use libwebrtc::{RtcError, RtcErrorType};
use std::borrow::Cow;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// A negotiation step of the peer: the longest it runs, and the longest a relay or reflexive candidate is waited for.
const STEP_LIMIT: Duration = Duration::from_secs(8);
const CANDIDATE_LIMIT: Duration = Duration::from_secs(5);
/// How long after a reflexive candidate a relay one is still waited for.
const RELAY_GRACE: Duration = Duration::from_millis(300);
const TICK: Duration = Duration::from_millis(10);
const POLL: Duration = Duration::from_secs(1);
/// The longest a statistics read, a rollback or the end of a sink task is waited for.
const QUICK: Duration = Duration::from_secs(2);
/// The audio codecs offered, in the order of the legacy backend.
const OFFERED: [&str; 4] = ["opus", "G722", "PCMU", "PCMA"];

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` and drops a panic: nothing may unwind into libwebrtc.
fn guard(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(f));
}

fn fail(label: impl std::fmt::Display) -> Fail {
    Fail::Other(format!("libwebrtc: {label}"))
}

/// A native error as its stage and kind only: the message can repeat what the peer was given.
fn native(stage: &str, e: RtcError) -> String {
    let kind = match e.error_type {
        RtcErrorType::Internal => "internal",
        RtcErrorType::InvalidSdp => "invalid sdp",
        RtcErrorType::InvalidState => "invalid state",
    };
    format!("{stage} {kind}")
}

/// `SessionDescription::parse` can panic on some inputs: the label of the failure only.
fn parse(sdp: &str, kind: SdpType, stage: &str) -> Result<SessionDescription, String> {
    match std::panic::catch_unwind(|| SessionDescription::parse(sdp, kind)) {
        Ok(Ok(desc)) => Ok(desc),
        Ok(Err(_)) => Err(format!("{stage} parse")),
        Err(_) => Err(format!("{stage} parse panicked")),
    }
}

fn link_state(state: PeerConnectionState) -> LinkState {
    match state {
        PeerConnectionState::New => LinkState::New,
        PeerConnectionState::Connecting => LinkState::Connecting,
        PeerConnectionState::Connected => LinkState::Connected,
        PeerConnectionState::Disconnected => LinkState::Disconnected,
        PeerConnectionState::Failed => LinkState::Failed,
        PeerConnectionState::Closed => LinkState::Closed,
    }
}

/// The track a peer reads and the task that reads it; the generation tells which one is current.
struct Sink {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

/// What the callbacks of libwebrtc and the tasks of one peer share. It never holds the peer connection, so the callbacks
/// the connection owns do not own the connection. The mute, the counters, the speaker and the route are those of the
/// call and are shared by every peer of it; the rest belongs to the peer. Only the peer `route` names forwards audio and
/// adds its statistics to the counters.
struct Shared {
    id: u64,
    route: Arc<AtomicU64>,
    handle: Handle,
    muted: Arc<AtomicBool>,
    counters: Arc<Counters>,
    speaker: mpsc::UnboundedSender<Vec<i16>>,
    state: Mutex<LinkState>,
    candidates: Mutex<Vec<String>>,
    gathered: AtomicBool,
    sink: Mutex<Option<Sink>>,
    sink_generation: AtomicU64,
    codec: Mutex<Option<String>>,
    discarded: AtomicBool,
    closed: AtomicBool,
    /// The link was connected at least once: a later `Disconnected` is a pause of a peer that exists, not a startup.
    settled: AtomicBool,
    /// The peer was given up (promoted away from, or dropped): its sink and poller end and no negotiation starts on it.
    retired: AtomicBool,
    /// What the last read of the statistics of this peer saw, kept across reads so that none is counted twice.
    seen: Mutex<Totals>,
}

impl Shared {
    fn new(id: u64, route: Arc<AtomicU64>, muted: Arc<AtomicBool>, counters: Arc<Counters>, speaker: mpsc::UnboundedSender<Vec<i16>>) -> Arc<Shared> {
        Arc::new(Shared {
            id,
            route,
            handle: Handle::current(),
            muted,
            counters,
            speaker,
            state: Mutex::new(LinkState::New),
            candidates: Mutex::default(),
            gathered: AtomicBool::new(false),
            sink: Mutex::new(None),
            sink_generation: AtomicU64::new(0),
            codec: Mutex::new(None),
            discarded: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            settled: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            seen: Mutex::default(),
        })
    }

    /// The shared state of another peer of the same call.
    fn sibling(&self, id: u64) -> Arc<Shared> {
        Shared::new(id, self.route.clone(), self.muted.clone(), self.counters.clone(), self.speaker.clone())
    }
}

/// The track a peer announces: one sink reads it, a second announcement replaces the first.
fn on_track(shared: &Arc<Shared>, event: TrackEvent) {
    if let MediaStreamTrack::Audio(track) = event.track {
        start_sink(shared, track);
    }
}

fn start_sink(shared: &Arc<Shared>, track: RtcAudioTrack) {
    let mut slot = locked(&shared.sink);
    if shared.closed.load(Ordering::SeqCst) || shared.retired.load(Ordering::SeqCst) {
        return;
    }
    let generation = shared.sink_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let (stop, stopped) = oneshot::channel();
    let task = shared.handle.spawn(sink_task(shared.clone(), track, generation, stopped));
    if let Some(earlier) = slot.replace(Sink { stop, task }) {
        let _ = earlier.stop.send(());
    }
}

/// Reads the track until it ends, a newer sink replaces this one or the speaker is gone; it closes its own stream.
async fn sink_task(shared: Arc<Shared>, track: RtcAudioTrack, generation: u64, mut stopped: oneshot::Receiver<()>) {
    let mut stream = NativeAudioStream::new(track, RATE as i32, 1);
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            frame = stream.next() => {
                let Some(frame) = frame else { break };
                if shared.sink_generation.load(Ordering::SeqCst) != generation {
                    break;
                }
                if shared.route.load(Ordering::SeqCst) != shared.id {
                    continue;
                }
                shared.counters.decoded_samples.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
                if shared.speaker.send(frame.data.into_owned()).is_err() {
                    break;
                }
            }
        }
    }
    stream.close();
}

/// Whether a peer connection factory is created and dropped without a panic, as `--check` asks.
pub fn factory_ok() -> bool {
    std::panic::catch_unwind(|| drop(PeerConnectionFactory::default())).is_ok()
}

/// Panics on purpose and catches it, with the panic message silenced: only a binary built to unwind comes back, a
/// binary that aborts dies here. Run by `--check --panic-probe` alone.
pub fn unwind_probe() -> &'static str {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let caught = std::panic::catch_unwind(|| {
        panic!("probe");
    });
    std::panic::set_hook(hook);
    if caught.is_err() { "unwind" } else { "no panic" }
}

/// The packets and the codec of the statistics of a peer.
#[derive(Default, PartialEq, Debug)]
struct Totals {
    sent: u64,
    received: u64,
    discarded: u64,
    codec: Option<String>,
}

fn totals(stats: &[RtcStats]) -> Totals {
    let codecs: HashMap<&str, &str> = stats.iter().filter_map(|s| if let RtcStats::Codec(c) = s { Some((c.rtc.id.as_str(), c.codec.mime_type.as_str())) } else { None }).collect();
    let mut t = Totals::default();
    for s in stats {
        match s {
            RtcStats::InboundRtp(i) => {
                t.received += i.received.packets_received;
                t.discarded += i.inbound.packets_discarded;
            }
            RtcStats::OutboundRtp(o) => {
                t.sent += o.sent.packets_sent;
                t.codec = codecs.get(o.stream.codec_id.as_str()).map(|m| m.trim_start_matches("audio/").to_owned()).or(t.codec.take());
            }
            _ => {}
        }
    }
    t
}

/// The nominated pair of the transport: protocol, type, address and port of both ends.
fn pair_of(stats: &[RtcStats]) -> Option<String> {
    let id = stats.iter().find_map(|s| match s {
        RtcStats::Transport(t) if !t.transport.selected_candidate_pair_id.is_empty() => Some(t.transport.selected_candidate_pair_id.as_str()),
        _ => None,
    })?;
    let pair = stats.iter().find_map(|s| match s {
        RtcStats::CandidatePair(p) if p.rtc.id == id => Some(&p.candidate_pair),
        _ => None,
    })?;
    let local = stats.iter().find_map(|s| match s {
        RtcStats::LocalCandidate(c) if c.rtc.id == pair.local_candidate_id => Some(&c.local_candidate),
        _ => None,
    })?;
    let remote = stats.iter().find_map(|s| match s {
        RtcStats::RemoteCandidate(c) if c.rtc.id == pair.remote_candidate_id => Some(&c.remote_candidate),
        _ => None,
    })?;
    let end = |c: &libwebrtc::stats::dictionaries::IceCandidateStats| {
        let kind = c.candidate_type.map(|t| format!("{t:?}").to_lowercase()).unwrap_or_default();
        format!("{} {kind} {}:{}", c.protocol, c.address, c.port)
    };
    Some(format!("{} <-> {}", end(local), end(remote)))
}

/// One read of the statistics of a peer: the packets it gained since the earlier read go to the counters when the peer
/// is the one the call runs on (they never decrease), whichever peer reads, and the codec is recorded. A peer that is not
/// the route only moves its baseline, so that what it carried before the swap is never counted.
async fn tally(shared: &Shared, pc: &PeerConnection) {
    let read = AssertUnwindSafe(tokio::time::timeout(QUICK, pc.get_stats())).catch_unwind().await;
    let Ok(Ok(Ok(stats))) = read else { return };
    let now = totals(&stats);
    let mut seen = locked(&shared.seen);
    if shared.route.load(Ordering::SeqCst) == shared.id {
        let c = &shared.counters;
        c.sent.fetch_add(now.sent.saturating_sub(seen.sent), Ordering::Relaxed);
        c.received.fetch_add(now.received.saturating_sub(seen.received), Ordering::Relaxed);
        c.undecoded.fetch_add(now.discarded.saturating_sub(seen.discarded), Ordering::Relaxed);
    }
    if now.codec.is_some() {
        *locked(&shared.codec) = now.codec.clone();
    }
    *seen = Totals { sent: seen.sent.max(now.sent), received: seen.received.max(now.received), discarded: seen.discarded.max(now.discarded), codec: now.codec };
}

/// Every second reads the statistics of the peer until it is retired.
fn poll(shared: Arc<Shared>, pc: PeerConnection) -> JoinHandle<()> {
    let handle = shared.handle.clone();
    handle.spawn(async move {
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if shared.retired.load(Ordering::SeqCst) {
                break;
            }
            tally(&shared, &pc).await;
        }
        drop(shared.handle.spawn_blocking(move || drop(pc)));
    })
}

/// The native objects of a peer, in the order they are dropped: the connection, the track, its source, the factory.
/// The track, its source and the factory are those of the call: a peer that joins it holds clones of them.
struct Native {
    pc: PeerConnection,
    track: RtcAudioTrack,
    source: NativeAudioSource,
    factory: PeerConnectionFactory,
}

impl Native {
    fn detach(&self) {
        self.pc.on_track(None);
        self.pc.on_ice_candidate(None);
        self.pc.on_ice_gathering_state_change(None);
        self.pc.on_connection_state_change(None);
    }
}

/// Detaches the callbacks, closes the connection and drops the native objects off the caller.
fn release(n: Native, handle: &Handle) -> JoinHandle<()> {
    n.detach();
    n.pc.close();
    handle.spawn_blocking(move || drop(n))
}

/// The codecs of `OFFERED` the factory knows, with the parameters it gave them.
fn preferences(factory: &PeerConnectionFactory) -> Vec<RtpCodecCapability> {
    let known = factory.get_rtp_receiver_capabilities(MediaType::Audio).codecs;
    let mut out = vec![];
    for name in OFFERED {
        let wanted = format!("audio/{name}");
        out.extend(known.iter().filter(|c| c.mime_type.eq_ignore_ascii_case(&wanted)).cloned());
    }
    out
}

/// The factory, the track and the connection of a peer, with the callbacks of `shared` set. Runs on a blocking thread.
fn build(ice: Vec<IceServer>, shared: &Arc<Shared>) -> Result<Native, String> {
    let factory = PeerConnectionFactory::default();
    let source = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 1, 0);
    let track = factory.create_audio_track("main-audio", source.clone());
    connect(ice, shared, factory, track, source)
}

/// A connection on the factory with the track and the source of the call, with the callbacks of `shared` set: the first
/// peer of a call and every peer that joins it go through here. Runs on a blocking thread.
fn connect(ice: Vec<IceServer>, shared: &Arc<Shared>, factory: PeerConnectionFactory, track: RtcAudioTrack, source: NativeAudioSource) -> Result<Native, String> {
    let mut config = RtcConfiguration::default();
    config.ice_servers = ice.into_iter().map(|s| NativeIceServer { urls: s.urls, username: s.username, password: s.credential }).collect();
    config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
    config.ice_transport_type = IceTransportsType::All;
    let pc = factory.create_peer_connection(config).map_err(|e| native("create connection", e))?;
    pc.add_track(MediaStreamTrack::Audio(track.clone()), &["main"]).map_err(|e| native("add track", e))?;
    let audio = pc.transceivers().into_iter().next().ok_or_else(|| "no audio transceiver".to_owned())?;
    audio.set_codec_preferences(preferences(&factory)).map_err(|e| native("codec preferences", e))?;
    let s = shared.clone();
    pc.on_track(Some(Box::new(move |event: TrackEvent| guard(|| on_track(&s, event)))));
    let s = shared.clone();
    pc.on_ice_candidate(Some(Box::new(move |c: IceCandidate| guard(|| locked(&s.candidates).push(c.candidate())))));
    let s = shared.clone();
    pc.on_ice_gathering_state_change(Some(Box::new(move |g: IceGatheringState| {
        guard(|| {
            if g == IceGatheringState::Complete {
                s.gathered.store(true, Ordering::SeqCst);
            }
        })
    })));
    let s = shared.clone();
    pc.on_connection_state_change(Some(Box::new(move |state: PeerConnectionState| {
        guard(|| {
            if state == PeerConnectionState::Connected {
                s.settled.store(true, Ordering::SeqCst);
            }
            let mut now = locked(&s.state);
            if *now != LinkState::Closed {
                *now = link_state(state);
            }
        })
    })));
    Ok(Native { pc, track, source, factory })
}

/// The part of a peer that survives its negotiations: how far it got, the version of the offers converted for it, the
/// candidates it gathered at the first negotiation, the SSRC and cname of its stream and whether its answers take the
/// DTLS server role.
#[derive(Default)]
struct Negotiation {
    stage: Stage,
    version: u64,
    candidates: Vec<String>,
    complete: bool,
    stream: Option<(u32, String)>,
    server: bool,
}

#[derive(Default, PartialEq, Clone, Copy, Debug)]
enum Stage {
    #[default]
    Fresh,
    Offered,
    Answered,
}

/// How far a step went into libwebrtc: nothing, started, remote description applied; a re-offer marks the call that
/// applies it, which is what a timeout leaves undecided.
const UNTOUCHED: u8 = 0;
const STARTED: u8 = 1;
const REMOTE_SET: u8 = 2;
const APPLYING: u8 = 3;

/// What a negotiation step uses, owned by the step so that it ends on its own when the caller stops waiting.
#[derive(Clone)]
struct Step {
    pc: PeerConnection,
    shared: Arc<Shared>,
    negotiation: Arc<tokio::sync::Mutex<Negotiation>>,
    reached: Arc<AtomicU8>,
}

impl Step {
    /// Waits for the address Teams announces: a UDP relay candidate, else a reflexive one and 300 ms more, else the end of
    /// the gathering; 5 s at most. The candidates and whether the gathering ended are kept for later negotiations.
    async fn gather(&self, n: &mut Negotiation) {
        if !n.candidates.is_empty() {
            return;
        }
        let end = Instant::now() + CANDIDATE_LIMIT;
        let mut grace: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let (relay, reflexive) = input::kinds(&input::gathered(&locked(&self.shared.candidates)));
            if self.shared.gathered.load(Ordering::SeqCst) || relay || now >= end {
                break;
            }
            if reflexive && now >= *grace.get_or_insert(now + RELAY_GRACE) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        n.candidates = input::gathered(&locked(&self.shared.candidates));
        n.complete = self.shared.gathered.load(Ordering::SeqCst);
    }

    fn spliced(&self, n: &Negotiation, local: &str) -> String {
        sdp::with_candidates(local, &n.candidates, n.complete)
    }

    async fn offer(self) -> Result<String, String> {
        let mut n = self.negotiation.lock().await;
        if n.stage != Stage::Fresh {
            return Err("offer on a negotiated peer".into());
        }
        self.reached.store(STARTED, Ordering::SeqCst);
        let offer = self.pc.create_offer(OfferOptions { offer_to_receive_audio: true, ..Default::default() }).await.map_err(|e| native("create offer", e))?;
        let text = offer.to_string();
        self.pc.set_local_description(offer).await.map_err(|e| native("set local", e))?;
        self.gather(&mut n).await;
        let local = self.spliced(&n, &text);
        let (ssrc, cname) = input::local_stream(&local)?;
        n.stream = Some((ssrc, cname.clone()));
        let ngc = sdp::to_ngc(&local, &OfferExtras { ssrc, cname }).ok_or("offer without audio or candidates")?;
        n.stage = Stage::Offered;
        Ok(ngc)
    }

    async fn answer(self, standard: String) -> Result<(), String> {
        let mut n = self.negotiation.lock().await;
        if n.stage != Stage::Offered {
            return Err("answer without an offer".into());
        }
        self.reached.store(STARTED, Ordering::SeqCst);
        let remote = parse(&standard, SdpType::Answer, "set remote")?;
        self.pc.set_remote_description(remote).await.map_err(|e| native("set remote", e))?;
        self.reached.store(REMOTE_SET, Ordering::SeqCst);
        n.stage = Stage::Answered;
        Ok(())
    }

    async fn accept(self, standard: String, ngc: String) -> Result<String, String> {
        let mut n = self.negotiation.lock().await;
        if n.stage != Stage::Fresh {
            return Err("offer on a negotiated peer".into());
        }
        self.reached.store(STARTED, Ordering::SeqCst);
        let remote = parse(&standard, SdpType::Offer, "set remote")?;
        self.pc.set_remote_description(remote).await.map_err(|e| native("set remote", e))?;
        self.reached.store(REMOTE_SET, Ordering::SeqCst);
        let answer = self.pc.create_answer(AnswerOptions::default()).await.map_err(|e| native("create answer", e))?;
        let text = sdp::answer_as_dtls_server(&answer.to_string());
        let local = parse(&text, SdpType::Answer, "set local")?;
        self.pc.set_local_description(local).await.map_err(|e| native("set local", e))?;
        self.gather(&mut n).await;
        let spliced = self.spliced(&n, &text);
        let (ssrc, cname) = input::local_stream(&spliced)?;
        n.stream = Some((ssrc, cname.clone()));
        let out = sdp::to_ngc_answer(&spliced, &OfferExtras { ssrc, cname }, &ngc).ok_or("answer without audio or candidates")?;
        if !sdp::declines_every_other_line(&ngc, &out) {
            return Err("answer differs in shape from the offer".into());
        }
        n.stage = Stage::Answered;
        n.server = true;
        Ok(out)
    }

    /// A re-offer of the far end on the settled peer: `standard` is the converted offer, `shape` the offer the dialect answer
    /// takes its sections from. The stream, the candidates and the DTLS role are those of the first negotiation. Where the
    /// step stops tells `recover` what the peer is left in: a refusal of the remote description leaves it as it was.
    async fn reanswer(self, standard: String, shape: String) -> Result<Reanswer, String> {
        let n = self.negotiation.lock().await;
        if n.stage != Stage::Answered {
            return Err("re-offer on a peer without an answer".into());
        }
        self.reached.store(STARTED, Ordering::SeqCst);
        let remote = parse(&standard, SdpType::Offer, "set remote")?;
        self.reached.store(APPLYING, Ordering::SeqCst);
        self.pc.set_remote_description(remote).await.map_err(|e| {
            self.reached.store(STARTED, Ordering::SeqCst);
            native("set remote", e)
        })?;
        self.reached.store(REMOTE_SET, Ordering::SeqCst);
        let answer = self.pc.create_answer(AnswerOptions::default()).await.map_err(|e| native("create answer", e))?;
        let raw = answer.to_string();
        let text = if n.server { sdp::answer_as_dtls_server(&raw) } else { raw };
        let local = parse(&text, SdpType::Answer, "set local")?;
        // the answer is converted and checked before it is applied, so that a failure here is still rolled back
        let spliced = self.spliced(&n, &text);
        let (ssrc, cname) = match n.stream.clone() {
            Some(stream) => stream,
            None => input::local_stream(&spliced)?,
        };
        let out = sdp::to_ngc_answer(&spliced, &OfferExtras { ssrc, cname }, &shape).ok_or("answer without audio or candidates")?;
        if !sdp::declines_every_other_line(&shape, &out) {
            return Err("answer differs in shape from the offer".into());
        }
        self.pc.set_local_description(local).await.map_err(|e| native("set local", e))?;
        self.reached.store(STARTED, Ordering::SeqCst);
        Ok(Reanswer { ngc: out, hold: sdp::hold_of(&shape), sending: sdp::local_can_send(&text) })
    }

    /// After a failed step: a connected peer whose remote description was applied, or may have been when the step timed out
    /// inside the call that applies it, is rolled back; a connected peer that refused the remote description is as it was;
    /// any other peer a step touched is discarded, because libwebrtc refuses even a whole offer on a peer that refused one
    /// before it connected. Connected means once: what the link reads at the moment of the refusal does not decide it, so a
    /// pause of the link never turns a peer that has been connected into a startup peer.
    async fn recover(&self, timed_out: bool) {
        let reached = self.reached.load(Ordering::SeqCst);
        if reached == UNTOUCHED {
            return;
        }
        let connected = self.shared.settled.load(Ordering::SeqCst);
        if connected && (reached == REMOTE_SET || (reached == APPLYING && timed_out)) {
            if let Ok(rollback) = parse("", SdpType::Rollback, "rollback") {
                let _ = tokio::time::timeout(QUICK, self.pc.set_remote_description(rollback)).await;
            }
        } else if !connected || reached != STARTED {
            self.shared.discarded.store(true, Ordering::SeqCst);
        }
    }
}

/// A step of a negotiation, boxed so that the steps share one signature.
type Work<T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send>>;

struct Feeder {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

/// The most ticks of a stall a wake makes up for: 400 ms, the maximum target of the bridge and the `CATCH_UP_FRAMES` of the
/// Node host.
const CATCH_UP: u64 = 40;

/// The ticks whose deadline has passed when the feeder wakes `late` after the deadline of the first one.
fn overdue(late: Duration) -> u64 {
    u64::try_from(late.as_nanos().checked_div(TICK.as_nanos()).unwrap_or(0)).unwrap_or(u64::MAX).saturating_add(1)
}

/// What a wake does with the overdue ticks, in order: `first` handled, `skip` skipped, `last` handled.
#[derive(Debug, PartialEq)]
struct Wake {
    first: u64,
    skip: u64,
    last: u64,
}

impl Wake {
    /// Up to `CATCH_UP` overdue ticks are all handled. Beyond it the oldest are skipped, in whole 20 ms pairs, so that 40 or
    /// 41 are handled. Where the next tick is the second half of a pair already pulled (`even` false) it is handled first
    /// and the pairs after it are skipped, so that every sample taken from the microphone is pushed.
    fn of(due: u64, even: bool) -> Wake {
        let skip = due.saturating_sub(CATCH_UP) & !1;
        let first = u64::from(skip > 0 && !even);
        Wake { first, skip, last: due.saturating_sub(skip + first) }
    }

    fn ticks(&self) -> u64 {
        self.first + self.skip + self.last
    }
}

/// The pulls of the microphone: 20 ms on an even tick, whose second half goes out on the odd tick after it.
struct Pairs {
    second: Vec<i16>,
    even: bool,
}

impl Pairs {
    fn new() -> Pairs {
        Pairs { second: vec![], even: true }
    }

    /// The frame of the next tick; muted, it is silence and the microphone is still pulled.
    fn tick(&mut self, mic: &mut Microphone, muted: &AtomicBool) -> Vec<i16> {
        let mut half = if self.even {
            let mut pcm = std::panic::catch_unwind(AssertUnwindSafe(&mut *mic)).unwrap_or_default();
            pcm.resize(FRAME_20, 0);
            self.second = pcm.split_off(FRAME_10);
            pcm
        } else {
            std::mem::take(&mut self.second)
        };
        self.even = !self.even;
        half.resize(FRAME_10, 0);
        if muted.load(Ordering::Relaxed) {
            half.fill(0);
        }
        half
    }
}

/// Handles `n` ticks back to back, `stop` checked before each; false when it was raised.
fn handle(n: u64, pairs: &mut Pairs, mic: &mut Microphone, muted: &AtomicBool, stop: &AtomicBool, push: &mut impl FnMut(Vec<i16>)) -> bool {
    for _ in 0..n {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        push(pairs.tick(mic, muted));
    }
    true
}

/// A wake over `due` overdue ticks: what it did, or `None` when `stop` was raised before its end.
fn make_up(due: u64, pairs: &mut Pairs, mic: &mut Microphone, muted: &AtomicBool, stop: &AtomicBool, push: &mut impl FnMut(Vec<i16>)) -> Option<Wake> {
    let wake = Wake::of(due, pairs.even);
    (handle(wake.first, pairs, mic, muted, stop, push) && handle(wake.last, pairs, mic, muted, stop, push)).then_some(wake)
}

/// Pushes 480 contiguous samples every 10 ms to `source`, on absolute deadlines: the microphone is asked on even ticks
/// for 20 ms, which go out as two frames; muted, the frames are silence. A wake that finds ticks overdue handles them back
/// to back, up to `CATCH_UP`, and skips the older ones in whole pairs (`Wake`); the skips and the lateness of each wake
/// go to the counters of the call.
fn feed(source: NativeAudioSource, mut mic: Microphone, muted: Arc<AtomicBool>, stop: Arc<AtomicBool>, counters: Arc<Counters>) {
    let mut next = Instant::now() + TICK;
    let mut pairs = Pairs::new();
    let mut push = |half: Vec<i16>| {
        let frame = AudioFrame { data: Cow::Owned(half), sample_rate: RATE, num_channels: 1, samples_per_channel: FRAME_10 as u32 };
        let _ = source.capture_frame(&frame).now_or_never();
    };
    while !stop.load(Ordering::Relaxed) {
        let mut now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
            now = Instant::now();
        }
        let late = now.saturating_duration_since(next);
        counters.loop_delay.record(late);
        let Some(wake) = make_up(overdue(late), &mut pairs, &mut mic, &muted, &stop, &mut push) else { break };
        counters.mic_skipped.fetch_add(wake.skip, Ordering::Relaxed);
        next += TICK.saturating_mul(u32::try_from(wake.ticks()).unwrap_or(u32::MAX));
    }
}

/// A peer of the call besides the first one: its own shared state, native connection and negotiation. The track, the
/// source and the factory under it are those of the call.
struct Peer {
    shared: Arc<Shared>,
    native: Mutex<Option<Native>>,
    negotiation: Arc<tokio::sync::Mutex<Negotiation>>,
}

impl Peer {
    fn pc(&self) -> Option<PeerConnection> {
        locked(&self.native).as_ref().map(|n| n.pc.clone())
    }
}

/// The next peer of the call: none, one being built for the attempt named, or one that answered and since when.
enum Next {
    Empty,
    Building(u64),
    Ready { peer: Arc<Peer>, since: tokio::time::Instant },
}

/// The claim of an attempt on the slot of the next peer. When the attempt ends before it installed its peer, whether it
/// failed or its caller stopped waiting, the claim is released and the construction that may still be queued is told to
/// build nothing.
struct Reservation<'a> {
    slot: &'a Mutex<Next>,
    id: u64,
    cancel: Arc<AtomicBool>,
    live: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if self.live {
            let mut slot = locked(self.slot);
            if matches!(&*slot, Next::Building(id) if *id == self.id) {
                *slot = Next::Empty;
            }
        }
    }
}

/// A peer that is built and that no slot owns yet. It is released when its attempt ends any way but its installation.
struct Held(Option<Arc<Peer>>);

impl Held {
    async fn release(mut self) {
        if let Some(peer) = &self.0 {
            retire(&peer.shared, &peer.native).await;
        }
        self.0 = None;
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(peer) = self.0.take() {
            abandon(&peer.shared, &peer.native);
        }
    }
}

/// Gives a peer up: no sink, poller or negotiation starts on it, its sink ends before its connection closes, and the
/// connection and the native objects are released off the runtime threads.
async fn retire(shared: &Shared, native: &Mutex<Option<Native>>) {
    shared.retired.store(true, Ordering::SeqCst);
    let sink = locked(&shared.sink).take();
    if let Some(s) = sink {
        let _ = s.stop.send(());
        let mut task = s.task;
        if tokio::time::timeout(QUICK, &mut task).await.is_err() {
            task.abort();
        }
    }
    let taken = locked(native).take();
    if let Some(n) = taken {
        let _ = release(n, &shared.handle).await;
    }
    *locked(&shared.state) = LinkState::Closed;
}

/// `retire` for a drop: nothing is awaited.
fn abandon(shared: &Shared, native: &Mutex<Option<Native>>) {
    shared.closed.store(true, Ordering::SeqCst);
    shared.retired.store(true, Ordering::SeqCst);
    let sink = locked(&shared.sink).take();
    if let Some(s) = sink {
        let _ = s.stop.send(());
    }
    let taken = locked(native).take();
    if let Some(n) = taken {
        drop(release(n, &shared.handle));
    }
    *locked(&shared.state) = LinkState::Closed;
}

/// What the tests read of the construction of a next peer on the blocking pool; nothing of it exists outside them.
#[cfg(test)]
#[derive(Default)]
struct Probe {
    submitted: AtomicU64,
    started: AtomicU64,
    finished: AtomicU64,
}

/// The peer a negotiation runs on, taken once when it starts so that the same peer is used through every await.
struct Target {
    pc: PeerConnection,
    shared: Arc<Shared>,
    negotiation: Arc<tokio::sync::Mutex<Negotiation>>,
}

pub struct Media {
    /// The first peer of the call: these three fields and `promoted` name the peer the call runs on, which is the first
    /// until the call moved to the next one.
    shared: Arc<Shared>,
    native: Mutex<Option<Native>>,
    negotiation: Arc<tokio::sync::Mutex<Negotiation>>,
    promoted: Mutex<Option<Arc<Peer>>>,
    next: Mutex<Next>,
    ids: AtomicU64,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    feeder: Mutex<Option<Feeder>>,
    closing: tokio::sync::Mutex<bool>,
    #[cfg(test)]
    probe: Arc<Probe>,
}

impl Media {
    /// A peer on a factory of its own through the relays of `ice`; what is decoded goes to `speaker`.
    pub async fn new(ice: Vec<IceServer>, speaker: mpsc::UnboundedSender<Vec<i16>>, muted: Arc<AtomicBool>, counters: Arc<Counters>) -> R<Media> {
        input::ice_servers(&ice).map_err(fail)?;
        let shared = Shared::new(0, Arc::new(AtomicU64::new(0)), muted, counters, speaker);
        let built = {
            let shared = shared.clone();
            tokio::task::spawn_blocking(move || std::panic::catch_unwind(AssertUnwindSafe(|| build(ice, &shared))).unwrap_or_else(|_| Err("native setup panicked".to_owned())))
                .await
                .map_err(|_| fail("native setup ended"))?
        };
        let native = built.map_err(fail)?;
        let poller = poll(shared.clone(), native.pc.clone());
        Ok(Media {
            shared,
            native: Mutex::new(Some(native)),
            negotiation: Arc::default(),
            promoted: Mutex::new(None),
            next: Mutex::new(Next::Empty),
            ids: AtomicU64::new(1),
            tasks: Mutex::new(vec![poller]),
            feeder: Mutex::new(None),
            closing: tokio::sync::Mutex::new(false),
            #[cfg(test)]
            probe: Arc::default(),
        })
    }

    /// The shared state of the peer the call runs on.
    fn live(&self) -> Arc<Shared> {
        let promoted = locked(&self.promoted).clone();
        promoted.map_or_else(|| self.shared.clone(), |p| p.shared.clone())
    }

    pub fn state(&self) -> LinkState {
        *locked(&self.live().state)
    }

    /// Both peers of a call take the operations of a renegotiation: a re-offer on the peer, a new peer for an escalation
    /// and the move to it.
    pub fn supports_renegotiation(&self) -> bool {
        true
    }

    /// The device module of the factory is never created: its reference count, `None` once the peer is closed.
    #[cfg(test)]
    pub fn platform_adm_refs(&self) -> Option<i32> {
        let refs = |n: &Native| n.factory.platform_adm_ref_count();
        let promoted = locked(&self.promoted).clone();
        match promoted {
            Some(p) => locked(&p.native).as_ref().map(refs),
            None => locked(&self.native).as_ref().map(refs),
        }
    }

    /// The peer the call runs on, with its connection; `None` once it is closed.
    fn target(&self) -> Option<Target> {
        let promoted = locked(&self.promoted).clone();
        match promoted {
            Some(p) => Some(Target { pc: p.pc()?, shared: p.shared.clone(), negotiation: p.negotiation.clone() }),
            None => Some(Target { pc: locked(&self.native).as_ref().map(|n| n.pc.clone())?, shared: self.shared.clone(), negotiation: self.negotiation.clone() }),
        }
    }

    fn pc(&self) -> Option<PeerConnection> {
        self.target().map(|t| t.pc)
    }

    /// The factory, the track and the source of the call, as the peer it runs on holds them.
    fn base(&self) -> Option<(PeerConnectionFactory, RtcAudioTrack, NativeAudioSource)> {
        let parts = |n: &Native| (n.factory.clone(), n.track.clone(), n.source.clone());
        let promoted = locked(&self.promoted).clone();
        match promoted {
            Some(p) => locked(&p.native).as_ref().map(parts),
            None => locked(&self.native).as_ref().map(parts),
        }
    }

    /// The peers besides the first that the call holds: the next one once it answered, and the one it moved to. Takes the
    /// next one out of its slot, so that whatever is being built for it finds the slot empty.
    fn others(&self) -> Vec<Arc<Peer>> {
        let mut out = vec![];
        let next = std::mem::replace(&mut *locked(&self.next), Next::Empty);
        if let Next::Ready { peer, .. } = next {
            out.push(peer);
        }
        let promoted = locked(&self.promoted).clone();
        out.extend(promoted);
        out
    }

    /// The candidate pair ICE carries the call on, once it has one.
    pub async fn selected_pair(&self) -> Option<String> {
        let pc = self.pc()?;
        let stats = tokio::time::timeout(QUICK, pc.get_stats()).await.ok()?.ok()?;
        pair_of(&stats)
    }

    /// The codec the stream sends with, as the last poll of the statistics saw it.
    pub fn sending(&self) -> Option<String> {
        locked(&self.live().codec).clone()
    }

    /// Runs `step` in a task of this call that ends on its own, within `STEP_LIMIT`, whether or not the caller still
    /// waits; a step that fails leaves the peer recovered or discarded. It runs on the peer the call runs on.
    async fn negotiate<T: Send + 'static>(&self, run: impl FnOnce(Step) -> Work<T>) -> R<T> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(fail("closed"));
        }
        let target = self.target().ok_or_else(|| fail("closed"))?;
        self.negotiate_on(target, run).await
    }

    /// `negotiate` on the peer `target` names, which stays the peer through every await whatever the call does meanwhile.
    async fn negotiate_on<T: Send + 'static>(&self, target: Target, run: impl FnOnce(Step) -> Work<T>) -> R<T> {
        if self.shared.closed.load(Ordering::SeqCst) || target.shared.closed.load(Ordering::SeqCst) || target.shared.retired.load(Ordering::SeqCst) {
            return Err(fail("closed"));
        }
        if target.shared.discarded.load(Ordering::SeqCst) {
            return Err(fail("peer discarded"));
        }
        let step = Step { pc: target.pc, shared: target.shared, negotiation: target.negotiation, reached: Arc::new(AtomicU8::new(UNTOUCHED)) };
        let (tx, rx) = oneshot::channel();
        let work = run(step.clone());
        {
            // `close` sets `closed` before it takes the set, so a task registered here is drained, and none is after it
            let mut tasks = locked(&self.tasks);
            if self.shared.closed.load(Ordering::SeqCst) {
                return Err(fail("closed"));
            }
            tasks.retain(|t| !t.is_finished());
            tasks.push(self.shared.handle.spawn(async move {
                let (out, timed_out) = match tokio::time::timeout(STEP_LIMIT, work).await {
                    Ok(out) => (out, false),
                    Err(_) => (Err("negotiation timed out".to_owned()), true),
                };
                if out.is_err() {
                    step.recover(timed_out).await;
                }
                let _ = tx.send(out);
            }));
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(label)) => Err(fail(label)),
            Err(_) => Err(fail("negotiation ended")),
        }
    }

    /// The offer in the dialect of Teams, once ICE has an address to announce.
    pub async fn offer(&self) -> R<String> {
        self.negotiate(|step| Box::pin(step.offer())).await
    }

    /// The answer of the far end, in the dialect of Teams.
    pub async fn answer(&self, ngc: &str) -> R<()> {
        input::text(ngc).map_err(fail)?;
        let answered = sdp::from_ngc(ngc).ok_or_else(|| fail("answer without audio"))?;
        input::description(&answered.sdp).map_err(fail)?;
        self.negotiate(|step| Box::pin(step.answer(answered.sdp))).await
    }

    /// The offer of an incoming call (dialect of Teams) answered: this client's answer in the dialect, once ICE has an
    /// address to announce. The converted offer is checked before libwebrtc sees it. Only the initial offer of the call,
    /// on its first peer: its session version comes from that peer's negotiation, and the offers after it go through
    /// `reoffer`, `reoffer_next` and `next_peer`.
    pub async fn accept_offer(&self, ngc: &str) -> R<String> {
        input::text(ngc).map_err(fail)?;
        let version = next_version(&self.negotiation).await;
        let offered = sdp::from_ngc_offer_at(ngc, version).ok_or_else(|| fail("offer without audio"))?;
        input::description(&offered.sdp).map_err(fail)?;
        let ngc = ngc.to_owned();
        self.negotiate(move |step| Box::pin(step.accept(offered.sdp, ngc))).await
    }

    /// The answer to a re-offer of the far end (dialect of Teams) on the peer the call runs on. The converted offer is
    /// checked before libwebrtc sees it; a hold, a receive-only offer and a resume are answered by the re-offer alone, the
    /// sender restarts by itself.
    pub async fn reoffer(&self, ngc: &str) -> R<Reanswer> {
        input::text(ngc).map_err(fail)?;
        let target = self.target();
        let negotiation = target.as_ref().map_or_else(|| self.negotiation.clone(), |t| t.negotiation.clone());
        let version = next_version(&negotiation).await;
        let offered = sdp::from_ngc_offer_at(ngc, version).ok_or_else(|| fail("offer without audio"))?;
        input::description(&offered.sdp).map_err(fail)?;
        let target = target.ok_or_else(|| fail("closed"))?;
        let ngc = ngc.to_owned();
        self.negotiate_on(target, move |step| Box::pin(step.reanswer(offered.sdp, ngc))).await
    }

    /// `reoffer` after the dialect conversion, on an offer written as standard SDP: what the native backend refuses of it
    /// is a refusal of the remote description.
    #[cfg(test)]
    pub async fn reoffer_standard(&self, standard_offer: &str) -> R<Reanswer> {
        input::text(standard_offer).map_err(fail)?;
        let standard = standard_offer.to_owned();
        self.negotiate(move |step| Box::pin(step.reanswer(standard.clone(), standard))).await
    }

    /// The answer to the offer of a new peer of the call (an escalation) on a second peer connection of the same factory,
    /// with the track and the source of the call, while the first peer keeps carrying it. One attempt at a time: an error,
    /// or an attempt while one is pending, leaves the first peer and the slot as they were. The peer is installed only when
    /// the attempt still owns the slot and the call is open; whatever is built and not installed is released.
    pub async fn next_peer(&self, ice: Vec<IceServer>, ngc: &str) -> R<NextAnswer> {
        input::ice_servers(&ice).map_err(fail)?;
        input::text(ngc).map_err(fail)?;
        let checked = sdp::from_ngc_offer_at(ngc, 1).ok_or_else(|| fail("offer without audio"))?;
        input::description(&checked.sdp).map_err(fail)?;
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(fail("closed"));
        }
        let (factory, track, source) = self.base().ok_or_else(|| fail("closed"))?;
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        let mut reservation = {
            let mut slot = locked(&self.next);
            if !matches!(&*slot, Next::Empty) {
                return Err(fail("next peer pending"));
            }
            *slot = Next::Building(id);
            Reservation { slot: &self.next, id, cancel: Arc::new(AtomicBool::new(false)), live: true }
        };
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(fail("closed"));
        }
        let shared = self.shared.sibling(id);
        let (tx, rx) = oneshot::channel();
        #[cfg(test)]
        let probe = self.probe.clone();
        {
            let (shared, cancel) = (shared.clone(), reservation.cancel.clone());
            let submitted = self.shared.handle.spawn_blocking(move || {
                #[cfg(test)]
                probe.started.fetch_add(1, Ordering::SeqCst);
                let built = if cancel.load(Ordering::SeqCst) {
                    Err("cancelled".to_owned())
                } else {
                    std::panic::catch_unwind(AssertUnwindSafe(|| connect(ice, &shared, factory, track, source))).unwrap_or_else(|_| Err("native setup panicked".to_owned()))
                };
                // nobody waits for it any more: it is released here, on the blocking thread
                if let Err(Ok(n)) = tx.send(built) {
                    n.detach();
                    n.pc.close();
                }
                #[cfg(test)]
                probe.finished.fetch_add(1, Ordering::SeqCst);
            });
            #[cfg(test)]
            self.probe.submitted.fetch_add(1, Ordering::SeqCst);
            drop(submitted);
        }
        let native = rx.await.map_err(|_| fail("native setup ended"))?.map_err(fail)?;
        let peer = Arc::new(Peer { shared, native: Mutex::new(Some(native)), negotiation: Arc::default() });
        let mut held = Held(Some(peer.clone()));
        let version = next_version(&peer.negotiation).await;
        let offered = sdp::from_ngc_offer_at(ngc, version).ok_or_else(|| fail("offer without audio"))?;
        let Some(pc) = peer.pc() else {
            held.release().await;
            return Err(fail("closed"));
        };
        let target = Target { pc, shared: peer.shared.clone(), negotiation: peer.negotiation.clone() };
        let offer = ngc.to_owned();
        let answer = match self.negotiate_on(target, move |step| Box::pin(step.accept(offered.sdp, offer))).await {
            Ok(answer) => answer,
            Err(e) => {
                held.release().await;
                return Err(e);
            }
        };
        // `close` sets `closed` before it takes the slot, so a peer installed here is released by it, and none is after it
        let verdict = {
            let mut tasks = locked(&self.tasks);
            let mut slot = locked(&self.next);
            if self.shared.closed.load(Ordering::SeqCst) {
                Some("closed")
            } else if !matches!(&*slot, Next::Building(b) if *b == id) {
                Some("next peer dropped")
            } else if let Some(pc) = peer.pc() {
                tasks.retain(|t| !t.is_finished());
                tasks.push(poll(peer.shared.clone(), pc));
                *slot = Next::Ready { peer: peer.clone(), since: tokio::time::Instant::now() };
                None
            } else {
                Some("closed")
            }
        };
        if let Some(why) = verdict {
            held.release().await;
            return Err(fail(why));
        }
        held.0 = None;
        reservation.live = false;
        Ok(NextAnswer { ngc: answer })
    }

    /// The answer to a re-offer for the peer the call is moving to: `reoffer`, on the next peer.
    pub async fn reoffer_next(&self, ngc: &str) -> R<Reanswer> {
        input::text(ngc).map_err(fail)?;
        let peer = match &*locked(&self.next) {
            Next::Ready { peer, .. } => peer.clone(),
            _ => return Err(fail("no next peer")),
        };
        let version = next_version(&peer.negotiation).await;
        let offered = sdp::from_ngc_offer_at(ngc, version).ok_or_else(|| fail("offer without audio"))?;
        input::description(&offered.sdp).map_err(fail)?;
        let pc = peer.pc().ok_or_else(|| fail("closed"))?;
        let target = Target { pc, shared: peer.shared.clone(), negotiation: peer.negotiation.clone() };
        let ngc = ngc.to_owned();
        self.negotiate_on(target, move |step| Box::pin(step.reanswer(offered.sdp, ngc))).await
    }

    /// The state of the link of the next peer, `None` while there is none that answered.
    pub fn next_state(&self) -> Option<LinkState> {
        let peer = match &*locked(&self.next) {
            Next::Ready { peer, .. } => peer.clone(),
            _ => return None,
        };
        let state = *locked(&peer.shared.state);
        Some(state)
    }

    /// How long the next peer has existed, counted from its answer on the clock of the runtime.
    pub fn next_age(&self) -> Option<Duration> {
        match &*locked(&self.next) {
            Next::Ready { since, .. } => Some(since.elapsed()),
            _ => None,
        }
    }

    /// Moves the call to the next peer: the last reading of the statistics of the old peer goes to the counters, and the
    /// next peer is read at the same time so that its baseline is current at the swap. Then one store makes the next peer
    /// the one whose audio reaches the speaker and whose statistics are counted, and the old peer is closed. Its sink ends
    /// before its connection closes.
    pub async fn promote(&self) -> R<()> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(fail("closed"));
        }
        let next = match &*locked(&self.next) {
            Next::Ready { peer, .. } => peer.clone(),
            _ => return Err(fail("no next peer")),
        };
        let next_pc = next.pc();
        tokio::join!(
            async {
                if let Some(old) = self.target() {
                    tally(&old.shared, &old.pc).await;
                }
            },
            async {
                if let Some(pc) = next_pc {
                    tally(&next.shared, &pc).await;
                }
            },
        );
        let moved = {
            let mut slot = locked(&self.next);
            let mut promoted = locked(&self.promoted);
            if self.shared.closed.load(Ordering::SeqCst) {
                Err("closed")
            } else if !matches!(&*slot, Next::Ready { peer, .. } if Arc::ptr_eq(peer, &next)) {
                Err("next peer changed")
            } else {
                *slot = Next::Empty;
                let old = promoted.replace(next.clone());
                self.shared.route.store(next.shared.id, Ordering::SeqCst);
                Ok(old)
            }
        };
        match moved.map_err(fail)? {
            Some(old) => retire(&old.shared, &old.native).await,
            None => retire(&self.shared, &self.native).await,
        }
        Ok(())
    }

    /// Closes the next peer and forgets it, or forgets the attempt that is building it; the first peer keeps the call.
    pub async fn drop_next(&self) {
        let gone = std::mem::replace(&mut *locked(&self.next), Next::Empty);
        if let Next::Ready { peer, .. } = gone {
            retire(&peer.shared, &peer.native).await;
        }
    }

    /// Sends the microphone every 10 ms until the peer closes: silence while muted. A second call is ignored.
    pub fn start_sending(&self, mic: Microphone) {
        let Some((_, _, source)) = self.base() else { return };
        let mut slot = locked(&self.feeder);
        if slot.is_some() || self.shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (muted, flag, counters) = (self.shared.muted.clone(), stop.clone(), self.shared.counters.clone());
        if let Ok(thread) = std::thread::Builder::new().name("lk-feeder".into()).spawn(move || feed(source, mic, muted, flag, counters)) {
            *slot = Some(Feeder { stop, thread });
        }
    }

    /// Stops the feeder, closes the sink streams, closes the connections and drops the track, its source and the factory,
    /// in that order and off the runtime threads. Idempotent: a second call waits for the first.
    pub async fn close(&self) {
        let mut closing = self.closing.lock().await;
        if std::mem::replace(&mut *closing, true) {
            return;
        }
        self.shared.closed.store(true, Ordering::SeqCst);
        let others = self.others();
        for peer in &others {
            peer.shared.closed.store(true, Ordering::SeqCst);
        }
        let feeder = locked(&self.feeder).take();
        if let Some(f) = feeder {
            f.stop.store(true, Ordering::Relaxed);
            let _ = tokio::task::spawn_blocking(move || f.thread.join()).await;
        }
        let mut sinks = vec![locked(&self.shared.sink).take()];
        sinks.extend(others.iter().map(|p| locked(&p.shared.sink).take()));
        for s in sinks.into_iter().flatten() {
            let _ = s.stop.send(());
            let mut task = s.task;
            if tokio::time::timeout(QUICK, &mut task).await.is_err() {
                task.abort();
            }
        }
        let tasks: Vec<JoinHandle<()>> = locked(&self.tasks).drain(..).collect();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        let mut natives = vec![locked(&self.native).take()];
        natives.extend(others.iter().map(|p| locked(&p.native).take()));
        for n in natives.into_iter().flatten() {
            let _ = release(n, &self.shared.handle).await;
        }
        *locked(&self.shared.state) = LinkState::Closed;
        for peer in &others {
            *locked(&peer.shared.state) = LinkState::Closed;
        }
    }
}

/// The version of the next offer converted for this peer.
async fn next_version(n: &tokio::sync::Mutex<Negotiation>) -> u64 {
    let mut n = n.lock().await;
    n.version += 1;
    n.version
}

impl Drop for Media {
    /// A peer dropped without `close` still stops its threads and tasks and releases libwebrtc off the caller.
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(f) = locked(&self.feeder).take() {
            f.stop.store(true, Ordering::Relaxed);
        }
        for task in locked(&self.tasks).drain(..) {
            task.abort();
        }
        for peer in self.others() {
            abandon(&peer.shared, &peer.native);
        }
        abandon(&self.shared, &self.native);
    }
}
