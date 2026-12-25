//! Raw libwebrtc peers for the native tests: a peer that plays either side of a standard negotiation inside the test
//! process, the SDP shaping that makes its offers look like the ones of Teams, and the values the proof gate recorded.

use super::codec::{FRAME_10, FRAME_20, PEER_TONE, RATE, dominant_notes, melody_frame, melody_heard};
use super::media::{Backend, LinkState, Media, Microphone, NextAnswer};
use super::sdp::{self, OfferExtras};
use crate::agent::text_of;
use futures_util::StreamExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::{AudioSourceOptions, native::NativeAudioSource};
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::audio_track::RtcAudioTrack;
use libwebrtc::ice_candidate::IceCandidate;
use libwebrtc::media_stream_track::MediaStreamTrack;
use libwebrtc::peer_connection::{AnswerOptions, IceGatheringState, OfferOptions, PeerConnection, PeerConnectionState, TrackEvent};
use libwebrtc::peer_connection_factory::{
    ContinualGatheringPolicy, IceServer, IceTransportsType, PeerConnectionFactory, RtcConfiguration, native::PeerConnectionFactoryExt,
};
use libwebrtc::session_description::{SdpType, SessionDescription};
use libwebrtc::stats::RtcStats;
use libwebrtc::RtcError;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};

/// The names of the error vectors, in the order the gate applies them.
pub(super) const ERROR_VECTORS: [&str; 4] = ["fingerprint-changed", "only-unknown-payload", "mid-changed", "truncated"];
/// The vectors whose standard re-offer libwebrtc refused, as recorded by the gate.
pub(super) const NATIVE_ERRORS: &[&str] = &["only-unknown-payload", "mid-changed", "truncated"];
/// What a peer that never connected does with the cut fixture of Teams (3 of 32 fingerprint bytes), as recorded by the gate:
/// the stage and the kind of the native error, then the outcome of the rollback. The same peer then refuses a whole offer.
pub(super) const STARTUP_REFUSAL: &str = "set_local Internal, rollback Internal";
pub(super) const STARTUP_RECOVERY: &str = "set_remote Internal";
/// The rollback of a connected peer whose remote offer was applied and never answered, as recorded by the gate.
pub(super) const ESTABLISHED_ROLLBACK: &str = "ok";
/// How the sender is restarted after the local side could not send: `none`, the resume offer alone, as recorded by the gate.
pub(super) const RESTART_METHOD: &str = "none";

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A native error as its kind only: the message can repeat what the peer was given, so it is never kept.
fn native_error(e: RtcError) -> String {
    format!("{:?}", e.error_type)
}

fn parse_sdp(sdp: &str, kind: SdpType) -> Result<SessionDescription, String> {
    match std::panic::catch_unwind(|| SessionDescription::parse(sdp, kind)) {
        Ok(Ok(desc)) => Ok(desc),
        Ok(Err(_)) => Err("parse".to_owned()),
        Err(_) => Err("parse panicked".to_owned()),
    }
}

/// The value of the field `key` in the `Debug` text of a statistics dictionary, `None` when there is none.
fn dump_field(dump: &str, key: &str) -> Option<String> {
    let pat = format!(" {key}: ");
    let rest = &dump[dump.find(&pat)? + pat.len()..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim().to_owned())
}

/// One audio inbound RTP stream as a statistics read saw it: its identity, kept out of every message, and the packets it had received.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct InboundAudio {
    pub stream: (u32, String),
    pub packets: u64,
}

/// The one audio inbound RTP stream of a peer connection at one statistics read: its identity, the samples and the packets
/// the library had received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AudioCount {
    pub stream: (u32, String),
    pub samples: u64,
    pub packets: u64,
}

/// What the source of a peer is fed with. The tone keeps the cadence of the melody on `PEER_TONE`, so that two far ends of
/// one call can be told apart in the PCM that reaches the hub.
#[derive(Clone, Copy, PartialEq)]
enum Voice {
    Silence,
    Melody,
    Tone,
}

/// The cadence of `melody_frame` (200 ms sounding in every 250 ms), repeated here because `codec.rs` keeps it private.
const BEAT: u64 = 12_000;
const SOUNDING: u64 = 9_600;

/// One frame of the tone from sample `start` on (48 kHz mono).
pub(super) fn tone_frame(start: u64, out: &mut [i16]) {
    for (i, o) in out.iter_mut().enumerate() {
        let n = start + i as u64;
        *o = if n % BEAT < SOUNDING { (9000.0 * (2.0 * std::f64::consts::PI * PEER_TONE * n as f64 / f64::from(RATE)).sin()).round() as i16 } else { 0 };
    }
}

/// The state of the connection of a peer as the facade names it.
fn link_of(state: PeerConnectionState) -> LinkState {
    match state {
        PeerConnectionState::New => LinkState::New,
        PeerConnectionState::Connecting => LinkState::Connecting,
        PeerConnectionState::Connected => LinkState::Connected,
        PeerConnectionState::Disconnected => LinkState::Disconnected,
        PeerConnectionState::Failed => LinkState::Failed,
        PeerConnectionState::Closed => LinkState::Closed,
    }
}

/// A raw libwebrtc peer with one audio track: its source is fed every 10 ms with 480 contiguous samples of the melody,
/// the tone or silence, its sink collects the 48 kHz mono PCM of the track it receives.
pub(super) struct Peer {
    pc: PeerConnection,
    _track: RtcAudioTrack,
    heard: Arc<Mutex<Vec<i16>>>,
    candidates: Arc<Mutex<Vec<String>>>,
    gathered: Arc<AtomicBool>,
    first: AtomicBool,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    _factory: PeerConnectionFactory,
}

impl Peer {
    pub async fn new(factory: &PeerConnectionFactory, melody: bool) -> Peer {
        Peer::build(factory, if melody { Voice::Melody } else { Voice::Silence }, vec![])
    }

    /// A peer whose ICE servers are the given ones.
    pub async fn with_ice(factory: &PeerConnectionFactory, ice: Vec<IceServer>) -> Peer {
        Peer::build(factory, Voice::Silence, ice)
    }

    fn build(factory: &PeerConnectionFactory, voice: Voice, ice: Vec<IceServer>) -> Peer {
        let source = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 1, 0);
        let track = factory.create_audio_track("main-audio", source.clone());
        let mut config = RtcConfiguration::default();
        config.ice_servers = ice;
        config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
        config.ice_transport_type = IceTransportsType::All;
        let pc = factory.create_peer_connection(config).unwrap_or_else(|e| panic!("create_peer_connection: {}", native_error(e)));
        pc.add_track(MediaStreamTrack::Audio(track.clone()), &["main"]).unwrap_or_else(|e| panic!("add_track: {}", native_error(e)));
        let (heard, candidates, gathered) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])), Arc::new(AtomicBool::new(false)));
        let tasks: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(vec![]));
        let handle = tokio::runtime::Handle::current();
        {
            let (heard, tasks, handle) = (heard.clone(), tasks.clone(), handle.clone());
            // a track announced again after a hold replaces the stream of the earlier one: one sink feeds heard
            let sink: Mutex<Option<AbortHandle>> = Mutex::new(None);
            pc.on_track(Some(Box::new(move |event: TrackEvent| {
                if let MediaStreamTrack::Audio(audio) = event.track {
                    let heard = heard.clone();
                    let task = handle.spawn(async move {
                        let mut stream = NativeAudioStream::new(audio, RATE as i32, 1);
                        while let Some(frame) = stream.next().await {
                            locked(&heard).extend_from_slice(&frame.data);
                        }
                    });
                    if let Some(earlier) = locked(&sink).replace(task.abort_handle()) {
                        earlier.abort();
                    }
                    locked(&tasks).push(task);
                }
            })));
        }
        {
            let candidates = candidates.clone();
            pc.on_ice_candidate(Some(Box::new(move |candidate: IceCandidate| locked(&candidates).push(candidate.candidate()))));
        }
        {
            let gathered = gathered.clone();
            pc.on_ice_gathering_state_change(Some(Box::new(move |state: IceGatheringState| {
                if state == IceGatheringState::Complete {
                    gathered.store(true, Ordering::SeqCst);
                }
            })));
        }
        let feeder = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            let mut sample = 0u64;
            loop {
                tick.tick().await;
                let mut data = vec![0i16; FRAME_10];
                match voice {
                    Voice::Silence => {}
                    Voice::Melody => melody_frame(sample, &mut data),
                    Voice::Tone => tone_frame(sample, &mut data),
                }
                if voice != Voice::Silence {
                    sample += FRAME_10 as u64;
                }
                let frame = AudioFrame { data: data.into(), sample_rate: RATE, num_channels: 1, samples_per_channel: FRAME_10 as u32 };
                if source.capture_frame(&frame).await.is_err() {
                    break;
                }
            }
        });
        locked(&tasks).push(feeder);
        Peer { pc, _track: track, heard, candidates, gathered, first: AtomicBool::new(true), tasks, _factory: factory.clone() }
    }

    /// The SDP as the peer's first one carries it: the gathered candidates in the audio section.
    fn with_candidates(&self, sdp: &str) -> String {
        if !self.first.swap(false, Ordering::SeqCst) {
            return sdp.to_owned();
        }
        let mut out = sdp.trim_end_matches("\r\n").to_owned();
        out.push_str("\r\n");
        for candidate in locked(&self.candidates).iter() {
            let trimmed = candidate.trim().trim_start_matches("a=");
            if !trimmed.is_empty() {
                out.push_str(&format!("a={trimmed}\r\n"));
            }
        }
        out.push_str("a=end-of-candidates\r\n");
        out
    }

    async fn gathering_done(&self) {
        let done = wait_for(Duration::from_secs(5), || self.gathered.load(Ordering::SeqCst)).await;
        println!("GATHERING complete={done} candidates={}", locked(&self.candidates).len());
    }

    /// A standard offer once the candidates are gathered (5 s at most).
    pub async fn offer(&self) -> String {
        let offer = self
            .pc
            .create_offer(OfferOptions { offer_to_receive_audio: true, ..Default::default() })
            .await
            .unwrap_or_else(|e| panic!("create_offer: {}", native_error(e)));
        let sdp = offer.to_string();
        self.pc.set_local_description(offer).await.unwrap_or_else(|e| panic!("set_local_description: {}", native_error(e)));
        self.gathering_done().await;
        self.with_candidates(&sdp)
    }

    /// The answer to `offer` with the DTLS role rewritten to server; panics the test on an error.
    pub async fn accept_as_server(&self, offer: &str) -> String {
        self.try_accept_as_server(offer).await.unwrap_or_else(|e| panic!("accept_as_server: {e}"))
    }

    /// The answer to `offer`, or the stage that refused it and the kind of the native error; a refusal past the remote
    /// description carries the rollback outcome.
    pub async fn try_accept_as_server(&self, offer: &str) -> Result<String, String> {
        self.set_remote_only(offer).await?;
        match self.answer().await {
            Ok(answer) => Ok(answer),
            Err(e) => Err(format!("{e}, rollback {}", self.rollback().await)),
        }
    }

    /// The remote offer set and nothing else: the peer is left before its answer.
    pub async fn set_remote_only(&self, offer: &str) -> Result<(), String> {
        let remote = parse_sdp(offer, SdpType::Offer).map_err(|e| format!("set_remote {e}"))?;
        self.pc.set_remote_description(remote).await.map_err(|e| format!("set_remote {}", native_error(e)))
    }

    async fn answer(&self) -> Result<String, String> {
        let answer = self.pc.create_answer(AnswerOptions::default()).await.map_err(|e| format!("create_answer {}", native_error(e)))?;
        let sdp = answer.to_string().replace("a=setup:active", "a=setup:passive");
        let local = parse_sdp(&sdp, SdpType::Answer).map_err(|e| format!("set_local {e}"))?;
        self.pc.set_local_description(local).await.map_err(|e| format!("set_local {}", native_error(e)))?;
        if self.first.load(Ordering::SeqCst) {
            self.gathering_done().await;
        }
        Ok(self.with_candidates(&sdp))
    }

    /// `SdpType::Rollback` as the remote description: `ok`, or the kind of the native error.
    pub async fn rollback(&self) -> String {
        match parse_sdp("", SdpType::Rollback) {
            Ok(rollback) => self.pc.set_remote_description(rollback).await.map_or_else(native_error, |()| "ok".to_owned()),
            Err(e) => format!("not built {e}"),
        }
    }

    pub async fn apply(&self, answer: &str) {
        self.try_apply(answer).await.unwrap_or_else(|e| panic!("{e}"));
    }

    /// The stage and the kind of the native error of `set_remote_description`.
    pub async fn try_apply(&self, answer: &str) -> Result<(), String> {
        let remote = parse_sdp(answer, SdpType::Answer).map_err(|e| format!("apply {e}"))?;
        self.pc.set_remote_description(remote).await.map_err(|e| format!("apply {}", native_error(e)))
    }

    /// A new offer from the settled peer, set as its local description.
    pub async fn reoffer(&self) -> String {
        let offer = self
            .pc
            .create_offer(OfferOptions { offer_to_receive_audio: true, ..Default::default() })
            .await
            .unwrap_or_else(|e| panic!("create_offer: {}", native_error(e)));
        let sdp = offer.to_string();
        self.pc.set_local_description(offer).await.unwrap_or_else(|e| panic!("set_local_description: {}", native_error(e)));
        sdp
    }

    pub async fn connected(&self, secs: u64) -> bool {
        wait_for(Duration::from_secs(secs), || self.pc.connection_state() == PeerConnectionState::Connected).await
    }

    pub fn state(&self) -> LinkState {
        link_of(self.pc.connection_state())
    }

    pub fn heard(&self) -> Vec<i16> {
        locked(&self.heard).clone()
    }

    /// The packets of the inbound RTP statistics, read from `get_stats` at the call.
    pub async fn received_packets(&self) -> u64 {
        let stats = self.pc.get_stats().await.unwrap_or_else(|e| panic!("get_stats: {}", native_error(e)));
        stats.iter().map(|s| if let RtcStats::InboundRtp(i) = s { i.received.packets_received } else { 0 }).sum()
    }

    /// The packets of the outbound RTP statistics, read from `get_stats` at the call.
    pub async fn sent_packets(&self) -> u64 {
        let stats = self.pc.get_stats().await.unwrap_or_else(|e| panic!("get_stats: {}", native_error(e)));
        stats.iter().map(|s| if let RtcStats::OutboundRtp(o) = s { o.sent.packets_sent } else { 0 }).sum()
    }

    /// The samples and packets of the one audio inbound RTP stream of a plain `get_stats` read made now; a failed read, or a
    /// report with no such row or more than one, panics with the rows it had.
    pub async fn audio_count(&self) -> AudioCount {
        audio_count(&self.pc).await
    }

    /// The one audio inbound RTP stream of a statistics read made now: `None` when the read fails or takes over 250 ms, or when the report has no such stream, more than one, or one that has not started.
    pub async fn inbound_audio(&self) -> Option<InboundAudio> {
        let stats = tokio::time::timeout(Duration::from_millis(250), self.pc.get_stats()).await.ok()?.ok()?;
        let mut rows = stats.into_iter().filter_map(|s| match s {
            RtcStats::InboundRtp(i) if i.stream.kind == "audio" => Some(i),
            _ => None,
        });
        let row = rows.next()?;
        (rows.next().is_none() && row.stream.ssrc != 0 && !row.rtc.id.is_empty()).then_some(InboundAudio { stream: (row.stream.ssrc, row.rtc.id), packets: row.received.packets_received })
    }

    /// The `dtls_state` of the transport statistics and the packets of the inbound RTP statistics of one read made now (`None`
    /// when the report has no inbound row): `None` when the read fails or takes over 250 ms, or when the report has no
    /// transport with a `dtls_state`.
    pub async fn transport_read(&self) -> Option<(String, Option<u64>)> {
        let stats = tokio::time::timeout(Duration::from_millis(250), self.pc.get_stats()).await.ok()?.ok()?;
        let (mut dtls, mut packets) = (None, None::<u64>);
        for s in &stats {
            match s {
                RtcStats::Transport(t) => dtls = dump_field(&format!("{:?}", t.transport), "dtls_state"),
                RtcStats::InboundRtp(i) => packets = Some(packets.unwrap_or(0) + i.received.packets_received),
                _ => {}
            }
        }
        Some((dtls?, packets))
    }

    fn detach_tasks(&self) -> Vec<JoinHandle<()>> {
        self.pc.on_track(None);
        self.pc.on_ice_candidate(None);
        self.pc.on_ice_gathering_state_change(None);
        let tasks: Vec<JoinHandle<()>> = locked(&self.tasks).drain(..).collect();
        for task in &tasks {
            task.abort();
        }
        tasks
    }

    pub async fn close(&self) {
        for task in self.detach_tasks() {
            let _ = task.await;
        }
        self.pc.close();
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.detach_tasks();
        self.pc.close();
    }
}

/// The offer of `standard` as `from_ngc_offer` writes it: origin `o=- 1 <version> IN IP4 127.0.0.1` and, when given,
/// the audio direction line replaced.
pub(super) fn teamsify(standard: &str, version: u64, direction: Option<&str>) -> String {
    let mut replaced = false;
    let lines: Vec<String> = standard
        .split("\r\n")
        .map(|line| {
            if line.starts_with("o=") {
                format!("o=- 1 {version} IN IP4 127.0.0.1")
            } else if let Some(d) = direction
                && matches!(line, "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive")
            {
                replaced = true;
                format!("a={d}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    assert!(direction.is_none() || replaced, "the offer has a direction line to replace");
    lines.join("\r\n")
}

/// Whether the melody of `codec.rs` is heard in `pcm`.
pub(super) fn heard_melody(pcm: &[i16]) -> bool {
    let values: Vec<f64> = pcm.iter().map(|&v| f64::from(v)).collect();
    melody_heard(&dominant_notes(&values, f64::from(RATE)), 4)
}

/// The sleep of the host recorder.
const HOST_STEP: Duration = Duration::from_millis(5);
/// The overshoot of that sleep from which a pause is recorded.
const HOST_PAUSE: Duration = Duration::from_millis(20);
/// The interval of the throttling samples.
const HOST_SAMPLE: Duration = Duration::from_millis(250);
/// How long the record is kept.
const HOST_KEPT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct HostLog {
    pauses: Vec<(Instant, Duration)>,
    throttling: Vec<(Instant, Option<(u64, u64)>)>,
}

struct HostShared {
    stop: AtomicBool,
    log: Mutex<HostLog>,
    /// The origin of `woke`.
    base: Instant,
    /// When the recorder thread last woke, in nanoseconds after `base`. Stored under the lock of `log`, so that a report sees
    /// a pause either in the log or as the gap since this wake, never both.
    woke: AtomicU64,
}

/// `nr_throttled` and `throttled_usec` of the cgroup of the process, `None` when `cpu.stat` cannot be read or lacks them.
fn throttling() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/sys/fs/cgroup/cpu.stat").ok()?;
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.trim().parse::<u64>().ok());
    Some((field("nr_throttled")?, field("throttled_usec")?))
}

/// The loop of the recorder thread: a 5 ms sleep, the overshoot over 20 ms kept with the instant the sleep began, and the
/// throttling sampled every 250 ms. Only the last 60 s are kept.
fn watch_host(shared: &HostShared) {
    let mut sample_at = Instant::now();
    while !shared.stop.load(Ordering::SeqCst) {
        let began = Instant::now();
        std::thread::sleep(HOST_STEP);
        let over = began.elapsed().saturating_sub(HOST_STEP);
        let now = Instant::now();
        let sample = (now >= sample_at).then(|| {
            sample_at = now + HOST_SAMPLE;
            throttling()
        });
        let mut log = locked(&shared.log);
        if over > HOST_PAUSE {
            log.pauses.push((began, over));
        }
        if let Some(read) = sample {
            log.throttling.push((now, read));
        }
        shared.woke.store(u64::try_from(now.duration_since(shared.base).as_nanos()).unwrap_or(u64::MAX), Ordering::Relaxed);
        log.pauses.retain(|p| now.duration_since(p.0) <= HOST_KEPT);
        log.throttling.retain(|t| now.duration_since(t.0) <= HOST_KEPT);
    }
}

/// A recorder of the pauses of the host, for the failure messages of the timing checks: one OS thread that sleeps 5 ms in a
/// loop. A test starts it before its first window and keeps it to its end; dropping it stops and joins the thread. Never
/// started by a helper of the kit, so the tests that count threads never run one.
pub(super) struct HostWatch {
    shared: Arc<HostShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostWatch {
    pub fn start() -> HostWatch {
        let shared = Arc::new(HostShared { stop: AtomicBool::new(false), log: Mutex::new(HostLog::default()), base: Instant::now(), woke: AtomicU64::new(0) });
        let seen = shared.clone();
        let thread = std::thread::Builder::new().name("host-watch".into()).spawn(move || watch_host(&seen)).ok();
        HostWatch { shared, thread }
    }

    /// The report of `report_at` over a span that ends now.
    pub fn report(&self, window: u64) -> String {
        self.report_at(Instant::now(), window)
    }

    /// One line over the `window` + 1 s that end at `end`: the pauses over 20 ms and their total, the longest, what they cost the receive side
    /// (the sum of the pauses over 100 ms less 100 ms, the 10-frame bound of the stream) and the send side (the sum of the
    /// pauses over 400 ms less 400 ms, the catch-up bound of the feeder), and the throttling of the cgroup. A pause is logged when it ends: one
    /// still running when the line is built, a gap over 20 ms since the last wake of the recorder that began by `end`, is
    /// counted as a pause and named in the line.
    pub fn report_at(&self, end: Instant, window: u64) -> String {
        if self.thread.is_none() {
            return "host: no recorder runs".to_owned();
        }
        let span = Duration::from_secs(window + 1);
        let from = end.checked_sub(span).unwrap_or(end);
        let log = locked(&self.shared.log);
        let mut pauses: Vec<Duration> = log.pauses.iter().filter(|(at, len)| *at + *len >= from && *at <= end).map(|p| p.1).collect();
        let woke = self.shared.base + Duration::from_nanos(self.shared.woke.load(Ordering::Relaxed));
        let gap = Instant::now().saturating_duration_since(woke);
        let running = (gap > HOST_PAUSE && woke <= end).then_some(gap);
        pauses.extend(running);
        let longest = pauses.iter().max().copied().unwrap_or_default();
        let receive: Duration = pauses.iter().filter(|p| **p > Duration::from_millis(100)).map(|p| *p - Duration::from_millis(100)).sum();
        let send: Duration = pauses.iter().filter(|p| **p > Duration::from_millis(400)).map(|p| *p - Duration::from_millis(400)).sum();
        let total: Duration = pauses.iter().sum();
        let last = log.throttling.last().and_then(|t| t.1);
        let first = log.throttling.iter().rev().find(|t| t.0 <= from).or(log.throttling.first()).and_then(|t| t.1);
        let throttled = match (first, last) {
            (Some(a), Some(b)) => format!("throttled {} periods, {} ms", b.0.saturating_sub(a.0), b.1.saturating_sub(a.1) / 1000),
            _ => "throttling unavailable".to_owned(),
        };
        let in_progress = running.map_or_else(String::new, |gap| format!(", one pause in progress for {} ms", gap.as_millis()));
        format!(
            "host over {} s: {} pauses over 20 ms, {} ms in all, longest {} ms, receive-side loss {} ms, send-side loss {} ms, {throttled}{in_progress}",
            span.as_secs(),
            pauses.len(),
            total.as_millis(),
            longest.as_millis(),
            receive.as_millis(),
            send.as_millis()
        )
    }
}

impl Drop for HostWatch {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Polls every 50 ms until `done` holds or `limit` has passed.
pub(super) async fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `far` offers with the melody, `near` answers as the DTLS server, both are connected within 10 s; what `near` heard.
pub(super) async fn loopback(far: &PeerConnectionFactory, near: &PeerConnectionFactory, secs: u64) -> Vec<i16> {
    loopback_ended(far, near, secs).await.0
}

/// `loopback`, and the instant right after the read of what `near` heard: where the window of `secs` ended.
pub(super) async fn loopback_ended(far: &PeerConnectionFactory, near: &PeerConnectionFactory, secs: u64) -> (Vec<i16>, Instant) {
    let (a, b) = (Peer::new(far, true).await, Peer::new(near, false).await);
    let answer = b.accept_as_server(&a.offer().await).await;
    a.apply(&answer).await;
    assert!(a.connected(10).await && b.connected(10).await, "both peers are connected within 10 s");
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let pcm = b.heard();
    let ended = Instant::now();
    a.close().await;
    b.close().await;
    (pcm, ended)
}

/// The `std` instant of a `tokio` one, as the clock of the recorder counts.
pub(super) fn std_instant(at: tokio::time::Instant) -> Instant {
    Instant::now().checked_sub(at.elapsed()).unwrap_or_else(Instant::now)
}

/// `standard_offer` changed the way the vector `name` says.
pub(super) fn error_vector(name: &str, standard_offer: &str) -> String {
    let lines = standard_offer.split("\r\n");
    let out: Vec<String> = match name {
        "fingerprint-changed" => lines
            .map(|line| match line.strip_prefix("a=fingerprint:sha-256 ") {
                Some(pairs) => format!("a=fingerprint:sha-256 {}", pairs.split(':').map(|_| "AB").collect::<Vec<_>>().join(":")),
                None => line.to_owned(),
            })
            .collect(),
        "only-unknown-payload" => {
            let mut mapped = false;
            lines
                .filter_map(|line| {
                    if line.starts_with("m=audio ") {
                        let head: Vec<&str> = line.split(' ').take(3).collect();
                        Some(format!("{} 96", head.join(" ")))
                    } else if line.starts_with("a=rtpmap:") || line.starts_with("a=fmtp:") {
                        (!std::mem::replace(&mut mapped, true)).then(|| "a=rtpmap:96 notacodec/48000/2".to_owned())
                    } else {
                        Some(line.to_owned())
                    }
                })
                .collect()
        }
        "mid-changed" => lines
            .map(|line| match line {
                "a=mid:0" => "a=mid:7".to_owned(),
                "a=group:BUNDLE 0" => "a=group:BUNDLE 7".to_owned(),
                other => other.to_owned(),
            })
            .collect(),
        "truncated" => {
            let mut cut = false;
            let mut kept: Vec<String> = lines
                .take_while(|line| !std::mem::replace(&mut cut, line.starts_with("m=audio ")))
                .map(str::to_owned)
                .collect();
            kept.push(String::new());
            kept
        }
        other => panic!("unknown error vector {other}"),
    };
    out.join("\r\n")
}

/// The video line Teams desktop adds to the offer of a call: bundled with the audio, receive only.
const VIDEO_LINE: &str = "m=video 3480 RTP/SAVP 119 100\r\nc=IN IP4 52.114.239.83\r\na=x-ssrc-range:24589-24688\r\na=label:main-video\r\na=mid:video_1\r\na=recvonly\r\na=rtcp-mux\r\n";

/// A dialect offer as the offers of Teams desktop are shaped: the audio mid is audio_0, the video line (when asked for)
/// video_1, both bundled, and there is no a=setup.
fn teams_shape(ngc: &str, with_video: bool) -> String {
    let bundle = if with_video { "a=group:BUNDLE audio_0 video_1" } else { "a=group:BUNDLE audio_0" };
    let mut out: Vec<String> = ngc
        .split("\r\n")
        .filter(|line| !line.is_empty() && !line.starts_with("a=setup:"))
        .map(|line| match line {
            "a=mid:0" => "a=mid:audio_0".to_owned(),
            "a=group:BUNDLE 0" => bundle.to_owned(),
            other => other.to_owned(),
        })
        .collect();
    if with_video {
        out.push(VIDEO_LINE.trim_end_matches("\r\n").to_owned());
    }
    out.join("\r\n") + "\r\n"
}

/// The far end of a call, on the side of Teams: a raw libwebrtc peer that speaks the dialect.
pub(super) struct FarEnd {
    peer: Peer,
    version: u64,
    answered: String,
    offered: String,
}

impl FarEnd {
    pub async fn new(factory: &PeerConnectionFactory, melody: bool) -> FarEnd {
        FarEnd { peer: Peer::new(factory, melody).await, version: 1, answered: String::new(), offered: String::new() }
    }

    /// A far end whose source plays the tone instead of the melody, to be told apart from one that plays the melody.
    pub async fn with_tone(factory: &PeerConnectionFactory) -> FarEnd {
        FarEnd { peer: Peer::build(factory, Voice::Tone, vec![]), version: 1, answered: String::new(), offered: String::new() }
    }

    /// The dialect offer of this peer with the payload types of libwebrtc.
    pub async fn offer(&mut self, with_video: bool) -> String {
        let standard = self.peer.offer().await;
        let (ssrc, cname) = sdp::local_ssrc(&standard).expect("the offer names its stream");
        let ngc = sdp::to_ngc(&standard, &OfferExtras { ssrc, cname }).expect("the offer has audio and a candidate");
        self.offered = teams_shape(&ngc, with_video);
        self.offered.clone()
    }

    /// The dialect text of the latest offer this peer made; it is only compared, never printed.
    pub fn last_offer(&self) -> String {
        self.offered.clone()
    }

    /// A new dialect offer of the settled peer whose audio line says `direction`, with the video line when asked for.
    pub async fn reoffer(&mut self, direction: &str, with_video: bool) -> String {
        let standard = self.peer.reoffer().await;
        let standard = sdp::with_candidates(&standard, &locked(&self.peer.candidates), true);
        let (ssrc, cname) = sdp::local_ssrc(&standard).expect("the re-offer names its stream");
        let ngc = sdp::to_ngc(&standard, &OfferExtras { ssrc, cname }).expect("the re-offer has audio and a candidate");
        assert!(ngc.contains("a=sendrecv\r\n"), "the re-offer has a direction line to replace");
        self.offered = teams_shape(&ngc.replacen("a=sendrecv\r\n", &format!("a={direction}\r\n"), 1), with_video);
        self.offered.clone()
    }

    /// A new standard offer of the settled peer as `from_ngc_offer` writes them: the version of its own and `direction` on
    /// the audio line.
    pub async fn reoffer_standard(&mut self, direction: &str) -> String {
        self.version += 1;
        teamsify(&self.peer.reoffer().await, self.version, Some(direction))
    }

    /// The answer of this peer, as the far end of an outgoing call, to `ngc_offer`.
    pub async fn accept(&mut self, ngc_offer: &str) -> String {
        let offered = sdp::from_ngc_offer(ngc_offer).expect("a dialect offer with audio");
        let answer = self.peer.accept_as_server(&offered.sdp).await;
        let (ssrc, cname) = sdp::local_ssrc(&answer).expect("the answer names its stream");
        sdp::to_ngc_answer(&answer, &OfferExtras { ssrc, cname }, ngc_offer).expect("the answer has audio and a candidate")
    }

    /// The dialect answer of the peer on the other side to the offer of this one.
    pub async fn apply_answer(&mut self, ngc: &str) {
        let answered = sdp::from_ngc(ngc).expect("a dialect answer with audio");
        self.peer.apply(&answered.sdp).await;
        self.answered = ngc.to_owned();
    }

    /// The dialect answer applied last; it is only compared, never printed.
    pub fn answered(&self) -> &str {
        &self.answered
    }

    pub async fn connected(&self, secs: u64) -> bool {
        self.peer.connected(secs).await
    }

    /// Whether this far end has received at least one packet within `secs` s, by the counter `gone_by_five` judges: the
    /// inbound packets of a `transport_read`, retried every 50 ms while the read fails or has no inbound row.
    pub async fn receives(&self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if self.transport_read().await.and_then(|(_, packets)| packets).is_some_and(|packets| packets >= 1) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn state(&self) -> LinkState {
        self.peer.state()
    }

    pub fn heard(&self) -> Vec<i16> {
        self.peer.heard()
    }

    pub async fn received_packets(&self) -> u64 {
        self.peer.received_packets().await
    }

    pub async fn sent_packets(&self) -> u64 {
        self.peer.sent_packets().await
    }

    pub async fn inbound_audio(&self) -> Option<InboundAudio> {
        self.peer.inbound_audio().await
    }

    pub async fn audio_count(&self) -> AudioCount {
        self.peer.audio_count().await
    }

    /// Whether this far end has one started audio inbound row within `secs` s, see `started`.
    pub async fn started(&self, secs: u64) -> bool {
        started(&self.peer.pc, secs).await
    }

    pub async fn transport_read(&self) -> Option<(String, Option<u64>)> {
        self.peer.transport_read().await
    }

    pub async fn close(&self) {
        self.peer.close().await;
    }
}

/// 20 ms of the melody of `codec.rs` per call, over a running sample counter.
pub(super) fn melody_microphone() -> Microphone {
    let mut sample = 0u64;
    Box::new(move || {
        let mut frame = vec![0i16; FRAME_20];
        melody_frame(sample, &mut frame);
        sample += FRAME_20 as u64;
        frame
    })
}

/// What the speaker channel holds now.
pub(super) fn pcm_of(rx: &mut mpsc::UnboundedReceiver<Vec<i16>>) -> Vec<i16> {
    let mut pcm = vec![];
    while let Ok(frame) = rx.try_recv() {
        pcm.extend(frame);
    }
    pcm
}

/// The loudest sample of `pcm`, 0 for none.
pub(super) fn peak(pcm: &[i16]) -> u16 {
    pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)
}

/// The 100 ms windows of `pcm` dominated by a note of the melody and by the tone of `PEER_TONE`, in that order.
pub(super) fn voices(pcm: &[i16]) -> (usize, usize) {
    let values: Vec<f64> = pcm.iter().map(|&v| f64::from(v)).collect();
    let notes = dominant_notes(&values, f64::from(RATE));
    let tone = notes.iter().filter(|&&hz| hz == PEER_TONE).count();
    (notes.iter().filter(|&&hz| hz != 0.0 && hz != PEER_TONE).count(), tone)
}

/// A libwebrtc peer of the hub answering a Teams style offer of a far end that sends the melody, the answer applied and
/// the microphone started (the melody or silence): connected within 10 s.
pub(super) async fn connected_call(melody_out: bool) -> (Media, FarEnd, mpsc::UnboundedReceiver<Vec<i16>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let media = Media::new(Backend::Libwebrtc, vec![], tx).await.expect("a libwebrtc peer");
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let offer = far.offer(true).await;
    let answer = media.accept_offer(&offer).await.expect("the offer is answered");
    far.apply_answer(&answer).await;
    media.start_sending(if melody_out { melody_microphone() } else { Box::new(|| vec![0; FRAME_20]) });
    assert!(wait_for(Duration::from_secs(10), || media.state() == LinkState::Connected).await, "connected within 10 s");
    (media, far, rx)
}

/// The next peer of `media` answers the offer of `mixer`, and `mixer` applies the answer; a refusal fails with its label.
pub(super) async fn escalate(media: &Media, mixer: &mut FarEnd) -> NextAnswer {
    let offer = mixer.offer(true).await;
    let answer = media.next_peer(vec![], &offer).await.unwrap_or_else(|e| panic!("the escalation offer is answered: {}", text_of(&e)));
    mixer.apply_answer(&answer.ngc).await;
    answer
}

/// Whether the next peer of `media` is connected within 10 s.
pub(super) async fn next_connected(media: &Media) -> bool {
    wait_for(Duration::from_secs(10), || media.next_state() == Some(LinkState::Connected)).await
}

/// A call that escalated and swapped: `connected_call(true)` with the mute set when asked, a mixer (a far end that plays
/// the tone) answered by `next_peer`, the next peer connected within 10 s, then `promote`. The old far end, the mixer and
/// the speaker of the hub come back.
pub(super) async fn promoted_call(muted: bool) -> (Media, FarEnd, FarEnd, mpsc::UnboundedReceiver<Vec<i16>>) {
    let (media, far, rx) = connected_call(true).await;
    if muted {
        media.muted.store(true, Ordering::Relaxed);
    }
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&media, &mut mixer).await;
    assert!(next_connected(&media).await, "the next peer connects within 10 s");
    media.promote().await.unwrap_or_else(|e| panic!("the next peer is promoted: {}", text_of(&e)));
    (media, far, mixer, rx)
}

/// A statistics counter as `u64`, whatever integer type the library gives it; one beyond `u64` panics.
fn count<T: TryInto<u64>>(n: T) -> u64 {
    n.try_into().unwrap_or_else(|_| panic!("a statistics counter beyond u64"))
}

/// The samples and packets of the one audio inbound RTP stream of `pc`, from a plain `get_stats` read: a failed read, or a
/// report with no such row or more than one, panics with the identity of the rows it had.
pub(super) async fn audio_count(pc: &PeerConnection) -> AudioCount {
    let stats = pc.get_stats().await.unwrap_or_else(|e| panic!("get_stats: {}", native_error(e)));
    let rows: Vec<AudioCount> = stats
        .iter()
        .filter_map(|s| match s {
            RtcStats::InboundRtp(i) if i.stream.kind == "audio" => {
                Some(AudioCount { stream: (i.stream.ssrc, i.rtc.id.clone()), samples: count(i.inbound.total_samples_received), packets: i.received.packets_received })
            }
            _ => None,
        })
        .collect();
    match <[AudioCount; 1]>::try_from(rows) {
        Ok([row]) => row,
        Err(rows) => panic!("exactly one audio inbound row wanted, the rows are {:?}", rows.iter().map(|r| &r.stream).collect::<Vec<_>>()),
    }
}

/// Whether `pc` has exactly one audio inbound RTP row that has started (a non-zero `ssrc`) within `secs` s: a statistics read
/// under 250 ms every 50 ms, retried while it fails or the row is absent. A stream announced again after a hold has no row
/// until its first packet; this is the precondition before `audio_count`, which wants the row.
pub(super) async fn started(pc: &PeerConnection, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(Ok(stats)) = tokio::time::timeout(Duration::from_millis(250), pc.get_stats()).await {
            let mut rows = stats.into_iter().filter_map(|s| match s {
                RtcStats::InboundRtp(i) if i.stream.kind == "audio" => Some(i.stream.ssrc),
                _ => None,
            });
            if rows.next().is_some_and(|ssrc| ssrc != 0) && rows.next().is_none() {
                return true;
            }
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the watch of `gone_within` saw of one far end: the stamp of the first read inside the deadline whose `dtls_state` was
/// `Closed` (`None` if there was none), the inbound packets of the first such read that had an inbound row and the largest
/// of those of all such reads inside the deadline (`None` if there was none), the last `dtls_state` text read inside the
/// deadline and the connection state when the watch ended.
struct Watch {
    closed: Option<Duration>,
    counted: Option<(u64, u64)>,
    dtls: String,
    state: LinkState,
}

/// Every far end of `ends` against one strict deadline of `limit` counted from `origin`. The transport statistics are read
/// first and stamped right after, in one step: a read counts only when its stamp is at or before the deadline, so a read that
/// ends after it, or that fails, earns nothing and is repeated while time is left. The watch runs to the deadline, so that the
/// inbound packets of a far end whose `dtls_state` read `Closed` can be compared with the last read inside it. The sleeps
/// never run past the budget that is left.
async fn gone_within(origin: tokio::time::Instant, limit: Duration, ends: &[&FarEnd]) -> Vec<Watch> {
    let mut seen: Vec<Watch> = ends.iter().map(|far| Watch { closed: None, counted: None, dtls: "none".to_owned(), state: far.state() }).collect();
    loop {
        for (watch, far) in seen.iter_mut().zip(ends) {
            let read = far.transport_read().await;
            let at = origin.elapsed();
            let Some((dtls, packets)) = read.filter(|_| at <= limit) else { continue };
            if dtls == "Some(Closed)" {
                watch.closed.get_or_insert(at);
                if let Some(p) = packets {
                    let counted = watch.counted.get_or_insert((p, p));
                    counted.1 = counted.1.max(p);
                }
            }
            watch.dtls = dtls;
        }
        let left = limit.saturating_sub(origin.elapsed());
        if left.is_zero() {
            break;
        }
        tokio::time::sleep(left.min(Duration::from_millis(100))).await;
    }
    for (watch, far) in seen.iter_mut().zip(ends) {
        watch.state = far.state();
    }
    seen
}

/// All of `ends` have their `dtls_state` at `Closed` within 5 s of `origin` and receive no more packets from the first
/// `Closed` read with an inbound row to the deadline: the one origin and the one deadline for every far end, one watch for
/// all of them, observed here before the test closes any of them. The connection state of a far end is logged and not
/// judged: libwebrtc keeps it `Connected` after the other side closed until the ICE transport times out, 5 to 8 s later.
///
/// With a `host`, the failure messages carry its report over the 5 s watch; the thread tests pass `None` and never own one.
pub(super) async fn gone_by_five(label: &str, origin: tokio::time::Instant, ends: &[&FarEnd], host: Option<&HostWatch>) {
    let seen = gone_within(origin, Duration::from_secs(5), ends).await;
    let line: Vec<String> = seen
        .iter()
        .map(|w| match (w.closed, w.counted) {
            (Some(at), Some((first, most))) => format!("{} ms dtls Closed, packets {first} then at most {most}, state {:?}", at.as_millis(), w.state),
            (Some(at), None) => format!("{} ms dtls Closed, no packet counter, state {:?}", at.as_millis(), w.state),
            (None, _) => format!("none by 5000 ms, last dtls {}, state {:?}", w.dtls, w.state),
        })
        .collect();
    println!("GONE {label}: {line:?}");
    assert!(seen.iter().all(|w| w.closed.is_some()), "{label}: every far end reports a closed DTLS transport within 5 s of one origin, saw {line:?}{}", host.map_or_else(String::new, |h| format!("; {}", h.report(5))));
    assert!(seen.iter().all(|w| w.counted.is_some_and(|(first, most)| most <= first)), "{label}: every far end has a packet counter at its closed DTLS transport and receives no more packets, saw {line:?}{}", host.map_or_else(String::new, |h| format!("; {}", h.report(5))));
}

/// The offer of Teams desktop with a synthetic fingerprint of the whole 32 bytes: the recorded fixture is cut to 3 and
/// libwebrtc refuses that.
pub(super) fn whole_offer() -> String {
    let full = (0..32).map(|i| format!("{:02X}", i * 7 + 1)).collect::<Vec<_>>().join(":");
    let whole = sdp::fixtures::DESKTOP_OFFER.replace("a=fingerprint:sha-256 B5:0F:53", &format!("a=fingerprint:sha-256 {full}"));
    assert!(whole != sdp::fixtures::DESKTOP_OFFER, "the fixture fingerprint was replaced");
    whole
}
