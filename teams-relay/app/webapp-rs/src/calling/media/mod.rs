//! The audio of a call behind one facade: the legacy backend over webrtc-rs (`rs`), the libwebrtc one behind the cargo
//! feature of that name (`lk`) and, in tests, a scripted one (`fake`). The worker picks the backend with `CALLING_MEDIA`.

use super::sdp::Hold;
use super::signaling::Relay;
use super::R;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(feature = "libwebrtc")]
mod lk;
mod rs;

/// 20 ms of the microphone, 48 kHz mono, asked for each frame sent.
pub type Microphone = Box<dyn FnMut() -> Vec<i16> + Send>;

/// Statistics of the audio of a call.
#[derive(Debug, Default)]
pub struct Counters {
    pub sent: AtomicU64,
    pub received: AtomicU64,
    /// received with a payload type the far end did not name
    pub undecoded: AtomicU64,
    pub decoded_samples: AtomicU64,
    /// ticks of 10 ms the feeder skipped, beyond the stall it makes up for
    pub mic_skipped: AtomicU64,
    /// how late the feeder woke, one sample per wake
    pub loop_delay: LoopDelay,
}

/// The longest wake lateness with a bucket of its own, in ms; a later one goes to the overflow bucket.
const LOOP_LIMIT_MS: usize = 1000;
/// The buckets of a `LoopDelay`: one per whole ms from 0 to `LOOP_LIMIT_MS`, and the overflow one.
const LOOP_BUCKETS: usize = LOOP_LIMIT_MS + 2;

/// The wake lateness of a feeder: a count per whole ms up to `LOOP_LIMIT_MS`, one overflow bucket and the exact maximum, so
/// that its memory is the same for a call of any length.
#[derive(Debug)]
pub struct LoopDelay {
    buckets: [AtomicU64; LOOP_BUCKETS],
    max_us: AtomicU64,
}

impl Default for LoopDelay {
    fn default() -> LoopDelay {
        LoopDelay { buckets: std::array::from_fn(|_| AtomicU64::new(0)), max_us: AtomicU64::new(0) }
    }
}

impl LoopDelay {
    /// Takes one sample, rounded to the whole ms (half up).
    pub fn record(&self, late: Duration) {
        let us = u64::try_from(late.as_micros()).unwrap_or(u64::MAX);
        let ms = usize::try_from(us.saturating_add(500) / 1000).unwrap_or(usize::MAX);
        if let Some(bucket) = self.buckets.get(ms.min(LOOP_LIMIT_MS + 1)) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    /// The largest sample in whole ms, 0 without samples.
    pub fn max_ms(&self) -> u64 {
        self.max_us.load(Ordering::Relaxed).saturating_add(500) / 1000
    }

    /// The 99th percentile in whole ms by nearest rank, 0 without samples; a rank in the overflow bucket gives the maximum.
    pub fn p99_ms(&self) -> u64 {
        let counts: Vec<u64> = self.buckets.iter().map(|b| b.load(Ordering::Relaxed)).collect();
        let total: u64 = counts.iter().sum();
        let rank = total - total / 100;
        let mut below = 0u64;
        for (ms, count) in counts.iter().enumerate() {
            below += count;
            if rank > 0 && below >= rank {
                return if ms > LOOP_LIMIT_MS { self.max_ms() } else { u64::try_from(ms).unwrap_or(u64::MAX) };
            }
        }
        0
    }
}

/// The media stack a call runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    WebrtcRs,
    Libwebrtc,
}

/// What `CALLING_MEDIA` empty or unset gives: the native backend in a build that has it, the legacy one otherwise.
pub const DEFAULT_BACKEND: Backend = if cfg!(feature = "libwebrtc") { Backend::Libwebrtc } else { Backend::WebrtcRs };

impl Backend {
    /// The backend a setting names; empty or unset is `DEFAULT_BACKEND`, any other value an error.
    pub fn of(value: Option<&str>) -> Result<Backend, String> {
        match value {
            None | Some("") => Ok(DEFAULT_BACKEND),
            Some("webrtc-rs") => Ok(Backend::WebrtcRs),
            Some("libwebrtc") => Ok(Backend::Libwebrtc),
            Some(_) => Err("CALLING_MEDIA: expected one of webrtc-rs, libwebrtc".into()),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Backend::WebrtcRs => "webrtc-rs",
            Backend::Libwebrtc => "libwebrtc",
        }
    }

    /// The backend of `CALLING_MEDIA` in the environment of this process.
    pub fn from_env() -> Result<Backend, String> {
        match std::env::var("CALLING_MEDIA") {
            Ok(v) => Backend::of(Some(&v)),
            Err(std::env::VarError::NotPresent) => Backend::of(None),
            Err(std::env::VarError::NotUnicode(_)) => Err("CALLING_MEDIA: not valid text".into()),
        }
    }
}

/// The answer to a re-offer of the far end: the dialect answer, whether the far end holds the call, and whether the
/// negotiated local direction may send.
pub struct Reanswer {
    pub ngc: String,
    pub hold: Hold,
    pub sending: bool,
}

/// The answer to the offer of a new peer of the call: the dialect answer.
#[derive(Clone, Debug)]
pub struct NextAnswer {
    pub ngc: String,
}

/// A TURN server of the peer connection.
#[derive(Clone, Debug)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

/// The state of the link of a call, whichever backend carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

enum Inner {
    Rs(rs::Media),
    #[cfg(feature = "libwebrtc")]
    Lk(Box<lk::Media>),
    #[cfg(test)]
    Fake(fake::Media),
}

/// One media session: a backend and what the worker shares with it, the mute switch and the counters.
pub struct Media {
    inner: Inner,
    pub muted: Arc<AtomicBool>,
    pub counters: Arc<Counters>,
}

impl Media {
    /// A session of `backend` through the relays of `ice`; what is decoded goes to `speaker`. A backend this build does
    /// not have is an error, never another backend.
    pub async fn new(backend: Backend, ice: Vec<IceServer>, speaker: mpsc::UnboundedSender<Vec<i16>>) -> R<Media> {
        let (muted, counters) = (Arc::<AtomicBool>::default(), Arc::<Counters>::default());
        let inner = match backend {
            Backend::WebrtcRs => Inner::Rs(rs::Media::new(ice, speaker, muted.clone(), counters.clone()).await?),
            #[cfg(feature = "libwebrtc")]
            Backend::Libwebrtc => Inner::Lk(Box::new(lk::Media::new(ice, speaker, muted.clone(), counters.clone()).await?)),
            #[cfg(not(feature = "libwebrtc"))]
            Backend::Libwebrtc => return Err(super::Fail::Other("libwebrtc backend not built".into())),
        };
        Ok(Media { inner, muted, counters })
    }

    /// A session that answers from `script` and logs each call.
    #[cfg(test)]
    pub fn fake(script: fake::Script) -> Media {
        Media { inner: Inner::Fake(fake::Media::new(script)), muted: Arc::default(), counters: Arc::default() }
    }

    pub fn backend(&self) -> Backend {
        match &self.inner {
            Inner::Rs(_) => Backend::WebrtcRs,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(_) => Backend::Libwebrtc,
            #[cfg(test)]
            Inner::Fake(_) => DEFAULT_BACKEND,
        }
    }

    pub fn state(&self) -> LinkState {
        match &self.inner {
            Inner::Rs(m) => m.state(),
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.state(),
            #[cfg(test)]
            Inner::Fake(m) => m.state(),
        }
    }

    /// Whether the session takes a renegotiation of the call: the legacy backend does not.
    pub fn supports_renegotiation(&self) -> bool {
        match &self.inner {
            Inner::Rs(_) => false,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.supports_renegotiation(),
            #[cfg(test)]
            Inner::Fake(m) => m.supports_renegotiation(),
        }
    }

    /// The reference count of the audio device module of the native factory, which stays 0 because no device is opened:
    /// `Some` on the libwebrtc backend only.
    #[cfg(test)]
    pub fn platform_adm_refs(&self) -> Option<i32> {
        match &self.inner {
            Inner::Rs(_) => None,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.platform_adm_refs(),
            #[cfg(test)]
            Inner::Fake(_) => None,
        }
    }

    /// The candidate pair ICE carries the call on, once it has one.
    pub async fn selected_pair(&self) -> Option<String> {
        match &self.inner {
            Inner::Rs(m) => m.selected_pair().await,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.selected_pair().await,
            #[cfg(test)]
            Inner::Fake(m) => m.selected_pair(),
        }
    }

    /// The codec the stream sends with, once bound.
    pub fn sending(&self) -> Option<String> {
        match &self.inner {
            Inner::Rs(m) => m.sending(),
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.sending(),
            #[cfg(test)]
            Inner::Fake(m) => m.sending(),
        }
    }

    /// The offer in the dialect of Teams, once ICE has an address to announce.
    pub async fn offer(&self) -> R<String> {
        match &self.inner {
            Inner::Rs(m) => m.offer().await,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.offer().await,
            #[cfg(test)]
            Inner::Fake(m) => m.offer(),
        }
    }

    /// The answer of the far end, in the dialect of Teams.
    pub async fn answer(&self, ngc: &str) -> R<()> {
        match &self.inner {
            Inner::Rs(m) => m.answer(ngc).await,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.answer(ngc).await,
            #[cfg(test)]
            Inner::Fake(m) => m.answer(),
        }
    }

    /// The offer of an incoming call (dialect of Teams) answered: this client's answer in the dialect.
    pub async fn accept_offer(&self, ngc: &str) -> R<String> {
        match &self.inner {
            Inner::Rs(m) => m.accept_offer(ngc).await,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.accept_offer(ngc).await,
            #[cfg(test)]
            Inner::Fake(m) => m.accept_offer(),
        }
    }

    /// The answer to a re-offer of the far end (dialect of Teams) on the same peer: the legacy backend does not take one.
    pub async fn reoffer(&self, ngc: &str) -> R<Reanswer> {
        match &self.inner {
            Inner::Rs(_) => {
                let _ = ngc;
                Err(super::Fail::Other("webrtc-rs: renegotiation not supported".into()))
            }
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.reoffer(ngc).await,
            #[cfg(test)]
            Inner::Fake(m) => m.reoffer().await,
        }
    }

    /// `reoffer` on an offer written as standard SDP, after the dialect conversion.
    #[cfg(test)]
    pub async fn reoffer_standard(&self, standard_offer: &str) -> R<Reanswer> {
        match &self.inner {
            Inner::Rs(_) => {
                let _ = standard_offer;
                Err(super::Fail::Other("webrtc-rs: renegotiation not supported".into()))
            }
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.reoffer_standard(standard_offer).await,
            Inner::Fake(m) => m.reoffer().await,
        }
    }

    /// The answer to an offer for a new peer of the call (an escalation) on a second peer connection, while the first keeps
    /// the call: the legacy backend does not take one.
    pub async fn next_peer(&self, ice: Vec<IceServer>, ngc: &str) -> R<NextAnswer> {
        match &self.inner {
            Inner::Rs(_) => {
                let _ = (ice, ngc);
                Err(super::Fail::Other("webrtc-rs: renegotiation not supported".into()))
            }
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.next_peer(ice, ngc).await,
            #[cfg(test)]
            Inner::Fake(m) => {
                let _ = (ice, ngc);
                m.next_peer().await
            }
        }
    }

    /// The answer to a re-offer for the peer the call is moving to: the same as `reoffer`, on the next peer.
    pub async fn reoffer_next(&self, ngc: &str) -> R<Reanswer> {
        match &self.inner {
            Inner::Rs(_) => {
                let _ = ngc;
                Err(super::Fail::Other("webrtc-rs: renegotiation not supported".into()))
            }
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.reoffer_next(ngc).await,
            #[cfg(test)]
            Inner::Fake(m) => m.reoffer_next().await,
        }
    }

    /// The state of the link of the next peer, `None` while there is none.
    pub fn next_state(&self) -> Option<LinkState> {
        match &self.inner {
            Inner::Rs(_) => None,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.next_state(),
            #[cfg(test)]
            Inner::Fake(m) => m.next_state(),
        }
    }

    /// How long the next peer has existed, counted from its answer on the clock of the runtime.
    pub fn next_age(&self) -> Option<Duration> {
        match &self.inner {
            Inner::Rs(_) => None,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.next_age(),
            #[cfg(test)]
            Inner::Fake(m) => m.next_age(),
        }
    }

    /// Moves the call to the next peer: the sink and the statistics follow it and the old peer closes.
    pub async fn promote(&self) -> R<()> {
        match &self.inner {
            Inner::Rs(_) => Err(super::Fail::Other("webrtc-rs: renegotiation not supported".into())),
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.promote().await,
            #[cfg(test)]
            Inner::Fake(m) => m.promote(),
        }
    }

    /// Closes the next peer and forgets it; the first keeps the call.
    pub async fn drop_next(&self) {
        match &self.inner {
            Inner::Rs(_) => {}
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.drop_next().await,
            #[cfg(test)]
            Inner::Fake(m) => m.drop_next(),
        }
    }

    /// Sends the microphone every 20 ms until the link closes: silence while muted.
    pub fn start_sending(&self, mic: Microphone) {
        match &self.inner {
            Inner::Rs(m) => m.start_sending(mic),
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.start_sending(mic),
            #[cfg(test)]
            Inner::Fake(m) => m.start_sending(),
        }
    }

    pub async fn close(&self) {
        match &self.inner {
            Inner::Rs(m) => m.close().await,
            #[cfg(feature = "libwebrtc")]
            Inner::Lk(m) => m.close().await,
            #[cfg(test)]
            Inner::Fake(m) => m.close(),
        }
    }
}

#[cfg(feature = "libwebrtc")]
pub use lk::{factory_ok as native_factory_ok, unwind_probe};

/// Whether a libwebrtc peer connection factory can be created; true in a build without the backend.
#[cfg(not(feature = "libwebrtc"))]
pub fn native_factory_ok() -> bool {
    true
}

/// A build without the backend does not probe.
#[cfg(not(feature = "libwebrtc"))]
pub fn unwind_probe() -> &'static str {
    "not probed"
}

/// The ICE servers of Teams: its TURN relay (over UDP the server the gateway sends allocations to, over TCP the fqdn
/// of the ECS settings) with the credentials of the relay token service.
pub fn relay_servers(r: &Relay) -> Vec<IceServer> {
    vec![IceServer {
        urls: vec![format!("turn:{}:{}?transport=udp", r.udp_host, r.udp), format!("turn:{}:{}?transport=tcp", r.fqdn, r.tcp)],
        username: r.username.clone(),
        credential: r.credential.clone(),
    }]
}

#[cfg(test)]
mod tests {
    use super::fake::Script;
    use super::*;

    #[test]
    fn the_backend_comes_from_the_setting_and_the_default_follows_the_build() {
        assert_eq!(DEFAULT_BACKEND == Backend::Libwebrtc, cfg!(feature = "libwebrtc"));
        for unset in [None, Some("")] {
            assert_eq!(Backend::of(unset), Ok(DEFAULT_BACKEND));
        }
        assert_eq!(Backend::of(Some("webrtc-rs")), Ok(Backend::WebrtcRs));
        assert_eq!(Backend::of(Some("libwebrtc")), Ok(Backend::Libwebrtc));
        assert!(Backend::of(Some("gstreamer")).unwrap_err().contains("webrtc-rs, libwebrtc"));
        assert!(Backend::of(Some("gstreamer")).unwrap_err().starts_with("CALLING_MEDIA:"), "the refusal names the setting");
    }

    #[tokio::test]
    async fn the_legacy_backend_is_explicit_and_an_unbuilt_one_is_an_error() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let legacy = Media::new(Backend::WebrtcRs, vec![], tx.clone()).await.expect("webrtc-rs builds in every build");
        assert_eq!(legacy.backend(), Backend::WebrtcRs);
        assert!(!legacy.supports_renegotiation(), "a legacy peer takes no renegotiation");
        if !cfg!(feature = "libwebrtc") {
            let other = Media::new(Backend::Libwebrtc, vec![], tx).await;
            assert_eq!(crate::agent::text_of(&other.err().expect("error")), "libwebrtc backend not built");
        }
    }

    #[test]
    fn the_relay_urls_are_the_ones_of_today() {
        let r = Relay { fqdn: "turn.example".into(), udp_host: "52.1.1.1".into(), udp: 3478, tcp: 443, username: "u".into(), credential: "c".into() };
        let s = relay_servers(&r);
        assert_eq!(s[0].urls, ["turn:52.1.1.1:3478?transport=udp", "turn:turn.example:443?transport=tcp"]);
        assert_eq!((s[0].username.as_str(), s[0].credential.as_str()), ("u", "c"));
    }

    #[tokio::test]
    async fn the_scripted_media_answers_from_its_script_and_logs_each_call() {
        let script = Script { renegotiation: false, ..Script::new() };
        let m = Media::fake(script.clone());
        assert_eq!(
            (m.offer().await.unwrap(), m.accept_offer("x").await.unwrap(), m.state(), m.supports_renegotiation()),
            ("OFFER".to_string(), "ANSWER".to_string(), LinkState::Connected, false)
        );
        m.close().await;
        assert_eq!(script.calls(), ["offer", "accept_offer", "close"]);
        assert_eq!((script.count("close"), script.count("answer")), (1, 0));
    }

    #[tokio::test]
    async fn the_scripted_media_answers_a_reoffer_from_its_queue_and_holds_it_back_behind_a_gate() {
        let wait = std::time::Duration::from_millis(200);
        let held = Reanswer { ngc: "HELD".into(), hold: Hold::Remote, sending: false };
        let (script, gate) = Script::new().reoffer(Ok(held)).reoffer(Err("refused".into())).reoffer_never().gated();
        let m = Media::fake(script.clone());
        assert!(tokio::time::timeout(wait, m.reoffer("x")).await.is_err(), "a gated call waits for the gate");
        gate.open();
        let first = m.reoffer("x").await.unwrap_or_else(|_| panic!("the queued answer"));
        assert_eq!((first.ngc.as_str(), first.hold, first.sending), ("HELD", Hold::Remote, false));
        let second = m.reoffer_standard("x").await.err().unwrap_or_else(|| panic!("the queued refusal"));
        assert_eq!(crate::agent::text_of(&second), "refused");
        assert!(tokio::time::timeout(wait, m.reoffer("x")).await.is_err(), "a queued call that never returns does not");
        let empty = m.reoffer("x").await.unwrap_or_else(|_| panic!("an empty queue answers"));
        assert_eq!((empty.hold, empty.sending), (Hold::Active, true));
        assert_eq!(script.count("reoffer"), 5);
    }

    #[tokio::test]
    async fn the_scripted_media_keeps_a_next_peer_apart_from_the_first_and_logs_every_operation() {
        let wait = std::time::Duration::from_millis(200);
        let on_next = Reanswer { ngc: "ONNEXT".into(), hold: Hold::Remote, sending: false };
        let (script, gate) = Script::new().next_peer(Ok(NextAnswer { ngc: "NEXT".into() })).next_state(LinkState::Connecting).reoffer(Ok(on_next)).gated();
        let m = Media::fake(script.clone());
        assert_eq!((m.next_state(), m.next_age()), (None, None), "no next peer before the first answer");
        let answer = m.next_peer(vec![], "x").await.unwrap_or_else(|_| panic!("the queued answer"));
        assert_eq!(answer.ngc, "NEXT", "a new peer is not held back by the gate of the re-offers");
        script.set_next_age(Duration::from_secs(7));
        assert_eq!((m.next_state(), m.next_age()), (Some(LinkState::Connecting), Some(Duration::from_secs(7))));
        assert!(tokio::time::timeout(wait, m.reoffer_next("x")).await.is_err(), "a re-offer for the next peer waits for the gate");
        assert_eq!((script.count("reoffer_next"), script.count("reoffer")), (1, 0), "it logs itself on entry and nothing else");
        gate.open();
        let held = m.reoffer_next("x").await.unwrap_or_else(|_| panic!("the queued answer of the shared queue"));
        assert_eq!((held.ngc.as_str(), held.hold, held.sending), ("ONNEXT", Hold::Remote, false));
        assert!(m.next_peer(vec![], "x").await.is_err(), "a new peer with nothing queued fails");
        m.promote().await.unwrap_or_else(|_| panic!("a pending peer is promoted"));
        assert_eq!((m.next_state(), m.next_age()), (None, None), "the promotion clears the pending peer");
        m.drop_next().await;
        m.drop_next().await;
        assert_eq!(script.calls(), ["next_peer", "reoffer_next", "reoffer_next", "next_peer", "promote", "drop_next", "drop_next"]);
        assert_eq!(script.count("close"), 0, "a promotion closes nothing");
    }

    #[tokio::test]
    async fn the_scripted_media_refuses_what_the_native_one_refuses() {
        let script = Script::new().next_peer(Ok(NextAnswer { ngc: "A".into() })).next_peer(Ok(NextAnswer { ngc: "B".into() })).next_state(LinkState::Connecting);
        let m = Media::fake(script);
        assert!(m.reoffer_next("x").await.is_err(), "no re-offer on a next peer that does not exist");
        m.next_peer(vec![], "x").await.unwrap_or_else(|_| panic!("the first next peer"));
        assert_eq!(crate::agent::text_of(&m.next_peer(vec![], "x").await.expect_err("refused")), "next peer pending");
        assert_eq!(m.next_state(), Some(LinkState::Connecting));
        m.close().await;
        assert_eq!(m.next_state(), None, "the close takes the pending next peer with it");
        assert_eq!(crate::agent::text_of(&m.reoffer("x").await.err().unwrap_or_else(|| panic!("refused"))), "closed");
        assert!(m.reoffer_next("x").await.is_err() && m.next_peer(vec![], "x").await.is_err(), "no negotiation after the close");
    }

    fn delays(samples: &[(u64, Duration)]) -> LoopDelay {
        let d = LoopDelay::default();
        for (times, late) in samples {
            for _ in 0..*times {
                d.record(*late);
            }
        }
        d
    }

    #[test]
    fn a_loop_delay_without_samples_reads_zero() {
        let d = LoopDelay::default();
        assert_eq!((d.p99_ms(), d.max_ms()), (0, 0));
    }

    #[test]
    fn the_loop_delay_is_the_99th_percentile_by_nearest_rank_and_the_exact_maximum() {
        let ms = Duration::from_millis;
        let hundred = delays(&[(99, ms(3)), (1, Duration::from_micros(250_400))]);
        assert_eq!((hundred.p99_ms(), hundred.max_ms()), (3, 250), "the 99th of 100 is the largest but one");
        let short = delays(&[(98, ms(3)), (1, ms(40))]);
        assert_eq!((short.p99_ms(), short.max_ms()), (40, 40), "the 99th of 99 is the largest");
        let long = delays(&[(198, ms(1)), (1, ms(20)), (1, ms(500))]);
        assert_eq!((long.p99_ms(), long.max_ms()), (1, 500), "the 198th of 200 leaves the two largest out");
        let one = delays(&[(1, ms(7))]);
        assert_eq!((one.p99_ms(), one.max_ms()), (7, 7));
    }

    #[test]
    fn the_loop_delay_rounds_to_the_whole_ms_half_up() {
        for (micros, whole) in [(0, 0), (499, 0), (500, 1), (1_499, 1), (1_500, 2), (1_000_400, 1000)] {
            let d = delays(&[(1, Duration::from_micros(micros))]);
            assert_eq!((d.p99_ms(), d.max_ms()), (whole, whole), "{micros} us");
        }
    }

    #[test]
    fn a_loop_delay_beyond_a_second_goes_to_the_overflow_bucket_and_reads_the_maximum() {
        let ms = Duration::from_millis;
        let d = delays(&[(98, ms(2)), (2, ms(1500))]);
        assert_eq!((d.p99_ms(), d.max_ms()), (1500, 1500), "the 99th of 100 is in the overflow bucket");
        let edge = delays(&[(1, Duration::from_micros(1_000_500))]);
        assert_eq!((edge.p99_ms(), edge.max_ms()), (1001, 1001), "a sample that rounds above 1000 ms overflows");
        let most = delays(&[(99, ms(2)), (1, ms(1500))]);
        assert_eq!(most.p99_ms(), 2, "one overflow sample of 100 leaves the 99th below it");
        let huge = delays(&[(1, Duration::MAX)]);
        assert_eq!(huge.p99_ms(), huge.max_ms(), "a sample past every range does not panic");
    }

    #[test]
    fn the_loop_delay_is_a_fixed_set_of_buckets_and_a_maximum_whatever_the_number_of_samples() {
        assert_eq!(std::mem::size_of::<LoopDelay>(), (LOOP_LIMIT_MS + 2 + 1) * 8);
    }
}
