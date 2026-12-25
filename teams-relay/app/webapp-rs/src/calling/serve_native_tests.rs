//! The worker on the libwebrtc backend, end to end and offline: a loopback stand-in for the web app's audio hub on one side,
//! a raw libwebrtc far end on the other, the worker, its real media and Opus in between. Only the signaling endpoints (the
//! call controller of `LocalCallService`) and the app hub are faked. The app sends the 1 kHz tone, the first far end the
//! melody and the far end that escalates the tone again. From the confirmed promotion on the app says a steady 659 Hz note
//! that neither far end plays, so what each side hears says which way it came and from whom. The tests change no
//! environment variable: the hub URL reaches `Worker::hub` through the task scope `HUB_URL`, and an assertion that names
//! no value never prints one.

use super::super::codec::{OpusCodec, RATE, dominant_notes};
use super::super::sdp;
use super::super::testkit::{FarEnd, heard_melody, peak, tone_frame, voices, wait_for};
use super::tests::{
    LocalCallService, Rig, acknowledgement_request, feed, in_local, new_rig_with, offline_http, renegotiation_request_for, request, sent_to,
    settled,
};
use super::*;
use futures_util::{SinkExt, StreamExt};
use libwebrtc::peer_connection_factory::PeerConnectionFactory;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Callback, ErrorResponse, Request as UpgradeRequest, Response as UpgradeResponse};

const HUB_PATH: &str = "/api/call/audio/socket";
/// The media leg the push names; the worker keeps it for the acceptance and every answer of the call.
const LEG: &str = "LEGPUSH1";
/// What is looked at when a sound is awaited: the last 4 s of it, once 2 s have come.
const TAIL: usize = 192_000;
const TAIL_MIN: usize = 96_000;
/// The first sound of a call comes within this many seconds, the sound after a change of the call as well.
const FIRST: u64 = 6;
/// The sound of each of two calls in a row.
const NEXT: u64 = 5;
/// The end of the socket of a call after the stop or the hangup that ends it.
const ENDED: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Wire {
    heard: Mutex<Vec<i16>>,
    /// what the app says now, looped; `AppHub::say` replaces it
    voice: Mutex<Arc<Vec<i16>>>,
    accepted: AtomicUsize,
    /// sockets the worker ended with a Close frame after it had released the microphone (demand 0)
    ordered: AtomicUsize,
    /// sockets the worker ended with a Close frame
    closed: AtomicUsize,
    /// sockets that ended without one: an error or the end of the stream
    broken: AtomicUsize,
    stray: AtomicBool,
}

/// A loopback websocket server for /api/call/audio/socket as the web app serves it: after the worker's CAPTURE_DEMAND it
/// sends the PCM in a loop as 20 ms Opus frames behind the kind byte 2, and what the worker sends is decoded with Opus.
/// Every task of it ends with it.
struct AppHub {
    port: u16,
    wire: Arc<Wire>,
    tasks: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl AppHub {
    async fn start(microphone: Vec<i16>) -> AppHub {
        assert!(!microphone.is_empty(), "the app has something to say");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (wire, tasks) = (Arc::new(Wire::default()), Arc::new(Mutex::new(Vec::new())));
        *wire.voice.lock().expect("voice") = Arc::new(microphone);
        let (accepting_wire, accepting_tasks) = (wire.clone(), tasks.clone());
        let accepting = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let connection = tokio::spawn(app_side(tcp, accepting_wire.clone()));
                accepting_tasks.lock().expect("tasks").push(connection.abort_handle());
            }
        });
        tasks.lock().expect("tasks").push(accepting.abort_handle());
        AppHub { port, wire, tasks }
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}{HUB_PATH}", self.port)
    }

    /// From now on the app says `pcm`, looped, on every socket.
    fn say(&self, pcm: Vec<i16>) {
        assert!(!pcm.is_empty(), "the app has something to say");
        *self.wire.voice.lock().expect("voice") = Arc::new(pcm);
    }

    /// What the worker sent since the last call, decoded.
    fn take_heard(&self) -> Vec<i16> {
        std::mem::take(&mut *self.wire.heard.lock().expect("heard"))
    }

    /// Sockets the worker opened.
    fn accepted(&self) -> usize {
        self.wire.accepted.load(Ordering::SeqCst)
    }

    /// Sockets that are open now: neither closed by a Close frame nor broken.
    fn open(&self) -> usize {
        let ended = self.wire.closed.load(Ordering::SeqCst) + self.wire.broken.load(Ordering::SeqCst);
        self.accepted().saturating_sub(ended)
    }

    /// Every socket the worker opened was on the path of the hub.
    fn on_path(&self) -> bool {
        !self.wire.stray.load(Ordering::SeqCst)
    }

    /// At least one socket was opened and the worker ended each of them with a Close frame that came after its demand 0
    /// (the microphone released), none with an error or the end of the stream.
    fn closed(&self) -> bool {
        let opened = self.accepted();
        let count = |n: &AtomicUsize| n.load(Ordering::SeqCst);
        opened > 0 && count(&self.wire.closed) == opened && count(&self.wire.ordered) == opened && count(&self.wire.broken) == 0
    }
}

impl Drop for AppHub {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

/// How a socket of the worker ended.
enum End {
    Closed,
    Broken,
}

/// The handshake of a socket: it is accepted whatever its path, and a path other than the hub's is noted.
struct OnPath(Arc<Wire>);

impl Callback for OnPath {
    fn on_request(self, req: &UpgradeRequest, response: UpgradeResponse) -> Result<UpgradeResponse, ErrorResponse> {
        if req.uri().path() != HUB_PATH {
            self.0.stray.store(true, Ordering::SeqCst);
        }
        Ok(response)
    }
}

/// One socket of the worker: the microphone goes out every 20 ms while the worker demands it, what comes in is decoded.
async fn app_side(tcp: TcpStream, wire: Arc<Wire>) {
    let Ok(socket) = tokio_tungstenite::accept_hdr_async(tcp, OnPath(wire.clone())).await else { return };
    wire.accepted.fetch_add(1, Ordering::SeqCst);
    let (mut write, mut read) = socket.split();
    let (mut encoder, mut decoder) = (OpusCodec::new().expect("opus"), OpusCodec::new().expect("opus"));
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut demanded, mut released, mut at) = (false, false, 0usize);
    let end = loop {
        tokio::select! {
            message = read.next() => match message {
                Some(Ok(Message::Text(text))) => match text.as_str() {
                    "CAPTURE_DEMAND microphone 1" => {
                        demanded = true;
                        released = false;
                    }
                    "CAPTURE_DEMAND microphone 0" if demanded => {
                        released = true;
                        demanded = false;
                    }
                    _ => {}
                },
                Some(Ok(Message::Binary(frame))) => {
                    let pcm = decoder.decode(&frame);
                    wire.heard.lock().expect("heard").extend(pcm);
                }
                Some(Ok(Message::Close(_))) => break End::Closed,
                Some(Err(_)) | None => break End::Broken,
                Some(Ok(_)) => {}
            },
            _ = tick.tick(), if demanded => {
                let microphone = wire.voice.lock().expect("voice").clone();
                let frame: Vec<i16> = (0..FRAME_20).map(|i| microphone[(at + i) % microphone.len()]).collect();
                at = (at + FRAME_20) % microphone.len();
                let mut packet = vec![2u8];
                packet.extend(encoder.encode(&frame));
                if write.send(Message::Binary(packet.into())).await.is_err() {
                    break End::Broken;
                }
            }
        }
    };
    match end {
        End::Closed => {
            if released {
                wire.ordered.fetch_add(1, Ordering::SeqCst);
            }
            wire.closed.fetch_add(1, Ordering::SeqCst)
        }
        End::Broken => wire.broken.fetch_add(1, Ordering::SeqCst),
    };
}

/// The tone of the app, whole beats of the cadence of the melody, so the loop has no seam.
fn tone_pcm(seconds: u64) -> Vec<i16> {
    let mut pcm = vec![0i16; (seconds * u64::from(RATE)) as usize];
    tone_frame(0, &mut pcm);
    pcm
}

/// The third voice, for what the app says once the call has been promoted: one steady note of the melody, 659 Hz, in the
/// cadence of the melody. It is not the tone of the escalating far end and it is not the melody of the first one: the melody
/// changes its notes, this one never does.
const NOTE: f64 = 659.0;

fn note_pcm(seconds: u64) -> Vec<i16> {
    let beat = 12_000u64;
    (0..seconds * u64::from(RATE))
        .map(|n| if n % beat < 9_600 { (9000.0 * (2.0 * std::f64::consts::PI * NOTE * n as f64 / f64::from(RATE)).sin()).round() as i16 } else { 0 })
        .collect()
}

/// The 100 ms windows of `pcm` dominated by the note of the app, and those dominated by anything else.
fn note_windows(pcm: &[i16]) -> (usize, usize) {
    let values: Vec<f64> = pcm.iter().map(|&v| f64::from(v)).collect();
    let notes = dominant_notes(&values, f64::from(RATE));
    let own = notes.iter().filter(|&&hz| hz == NOTE).count();
    (own, notes.iter().filter(|&&hz| hz != 0.0 && hz != NOTE).count())
}

/// The note of the app and next to nothing of the tone or of the melody: what a far end gets from the app after the swap,
/// and neither its own tone back nor the melody of the first far end.
fn carries_note(pcm: &[i16]) -> bool {
    let (own, others) = note_windows(pcm);
    own >= 12 && others <= 2
}

/// 100 ms windows of `pcm` carrying anything of either voice.
fn sounding(pcm: &[i16]) -> usize {
    let (melody, tone) = voices(pcm);
    melody + tone
}

fn carries_melody(pcm: &[i16]) -> bool {
    heard_melody(pcm) && voices(pcm).1 <= 2
}

fn carries_tone(pcm: &[i16]) -> bool {
    let (melody, tone) = voices(pcm);
    tone >= 12 && melody <= 2
}

/// What a far end heard since this was called.
fn since(far: &FarEnd) -> impl FnMut() -> Vec<i16> + '_ {
    let mut seen = far.heard().len();
    move || {
        let all = far.heard();
        let fresh = all[seen..].to_vec();
        seen = all.len();
        fresh
    }
}

/// The start of a phase: what either side heard before is dropped, and the two readers yield what comes after, the app's
/// and the far end's.
fn phase<'a>(app: &'a AppHub, far: &'a FarEnd) -> (impl FnMut() -> Vec<i16> + 'a, impl FnMut() -> Vec<i16> + 'a) {
    drop(app.take_heard());
    (move || app.take_heard(), since(far))
}

/// What a timed wait saw when it ended: whether it held in time, and the figures the judgement rested on, integers and
/// flags only, so that a failure says how far from its limit the wait was and a slow host reads differently from a fault.
struct Figure {
    ok: bool,
    text: String,
}

impl std::fmt::Display for Figure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// The wait `what` held in time; its figure is printed, and a failure carries it.
#[track_caller]
fn holds(figure: &Figure, what: &str) {
    println!("FIGURE {what}: {figure}");
    assert!(figure.ok, "{what}: {figure}");
}

/// Both waits held in time, the first the app's and the second the other end's.
#[track_caller]
fn both(app: &Figure, other: &Figure, what: &str) {
    println!("FIGURE {what}: app {app}; other end {other}");
    assert!(app.ok && other.ok, "{what}: app {app}; other end {other}");
}

/// `done` holds within `limit`; a hold that is seen later is no credit.
async fn by(limit: Duration, done: impl FnMut() -> bool) -> Figure {
    let start = Instant::now();
    let held = wait_for(limit, done).await;
    let took = start.elapsed();
    Figure { ok: held && took <= limit, text: format!("held {held}, took {} ms of {} ms", took.as_millis(), limit.as_millis()) }
}

/// `done` holds within `limit` of `begun`, the one origin of every check of an end; a hold seen later is no credit.
async fn by_from(begun: Instant, limit: Duration, done: impl FnMut() -> bool) -> Figure {
    let held = wait_for(limit.saturating_sub(begun.elapsed()), done).await;
    let took = begun.elapsed();
    Figure { ok: held && took <= limit, text: format!("held {held}, {} ms of {} ms from the origin", took.as_millis(), limit.as_millis()) }
}

/// The last seconds of what `pull` yields hold `holds` within `limit` of `origin`, the one origin and the one deadline of
/// everything a phase waits for: only what comes after the start of the phase counts, a sample pulled after the deadline
/// is no credit, a hold judged after it is none either, and no sleep runs past it.
async fn hears(origin: Instant, limit: Duration, mut pull: impl FnMut() -> Vec<i16>, holds: fn(&[i16]) -> bool) -> Figure {
    let mut got = Vec::<i16>::new();
    let seen = |ok: bool, got: &[i16]| {
        let tail = &got[got.len().saturating_sub(TAIL)..];
        let (melody, tone) = voices(tail);
        let text = format!(
            "after {} ms of {} ms, {} samples of the tail, {melody} melody, {tone} tone, {} note windows",
            origin.elapsed().as_millis(),
            limit.as_millis(),
            tail.len(),
            note_windows(tail).0
        );
        Figure { ok, text }
    };
    loop {
        got.extend(pull());
        let left = limit.saturating_sub(origin.elapsed());
        if origin.elapsed() > limit {
            return seen(false, &got);
        }
        let tail = &got[got.len().saturating_sub(TAIL)..];
        if tail.len() >= TAIL_MIN && holds(tail) {
            return seen(origin.elapsed() <= limit, &got);
        }
        if left.is_zero() {
            return seen(false, &got);
        }
        tokio::time::sleep(left.min(Duration::from_millis(250))).await;
    }
}

/// Everything `pull` yields over `span`.
async fn listen(span: Duration, mut pull: impl FnMut() -> Vec<i16>) -> Vec<i16> {
    let (end, mut got) = (Instant::now() + span, Vec::<i16>::new());
    while Instant::now() < end {
        got.extend(pull());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    got.extend(pull());
    got
}

/// What `pull` yields over `span` once `settle` has let what was in flight arrive.
async fn after(settle: Duration, span: Duration, mut pull: impl FnMut() -> Vec<i16>) -> Vec<i16> {
    listen(settle, &mut pull).await;
    listen(span, pull).await
}

/// From now on, within `secs` of `origin` for both ends: what the app hears holds `at_app` and what `far` hears holds `at_far`.
async fn exchange(origin: Instant, secs: u64, app: &AppHub, far: &FarEnd, at_app: fn(&[i16]) -> bool, at_far: fn(&[i16]) -> bool) -> (Figure, Figure) {
    let (to_app, to_far) = phase(app, far);
    let limit = Duration::from_secs(secs);
    tokio::join!(hears(origin, limit, to_app, at_app), hears(origin, limit, to_far, at_far))
}

/// From now on, within `secs`: the app hears the melody of `far` and `far` hears the tone of the app.
async fn both_hear(app: &AppHub, far: &FarEnd, secs: u64) -> (Figure, Figure) {
    exchange(Instant::now(), secs, app, far, carries_melody, carries_tone).await
}

/// The socket of call `n` was opened by the worker, on the path of the hub, and is still open: within 3 s of `origin`, which
/// is inside the `secs` of `origin` the sound of the call has, not before them.
async fn socket_up(app: &AppHub, n: usize, origin: Instant, secs: u64) -> Figure {
    let limit = ENDED.min(Duration::from_secs(secs));
    let held = by_from(origin, limit, || app.accepted() == n).await;
    let (on_path, open) = (app.on_path(), app.open());
    Figure { ok: held.ok && on_path && open == 1, text: format!("{held}; {} accepted, on the path {on_path}, {open} open", app.accepted()) }
}

/// Call number `n` is up: from `origin`, the moment its answer completed, the socket of the hub and the sound both ways
/// share the one budget of `secs`.
async fn call_is_up(app: &AppHub, far: &FarEnd, n: usize, origin: Instant, secs: u64) -> (Figure, Figure, Figure) {
    let socket = socket_up(app, n, origin, secs).await;
    let (app_hears, far_hears) = exchange(origin, secs, app, far, carries_melody, carries_tone).await;
    (socket, app_hears, far_hears)
}

/// What the app and `far` get over `span` from now on, `settle` after the moment of the call.
async fn both_listen(app: &AppHub, far: &FarEnd, settle: Duration, span: Duration) -> (Vec<i16>, Vec<i16>) {
    let (to_app, to_far) = phase(app, far);
    tokio::join!(after(settle, span, to_app), after(settle, span, to_far))
}

/// `work` ends within `secs` or the test fails with `what`.
async fn within<T>(secs: u64, what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(secs), work).await.unwrap_or_else(|_| panic!("not in {secs} s: {what}"))
}

/// The settings the worker reads for itself are the ones these tests rely on: the backend setting is unset, so the build
/// default applies, no audio hub URL is set, so only the scope of the test names one, and no audio token file is named, so
/// no file of the host is read.
fn environment_is_isolated() -> bool {
    let unset = ["CALLING_MEDIA", "CALL_AUDIO_URL", "CALL_AUDIO_TOKEN_FILE"].iter().all(|k| std::env::var_os(k).is_none());
    unset && Backend::from_env() == Ok(Backend::Libwebrtc)
}

/// Runs `body` on a runtime of its own. The tests change no environment variable; the lock the others take to change one
/// is held for as long, outside the runtime, so no guard crosses an await.
fn native<F: Future<Output = ()>>(threads: Option<usize>, body: impl FnOnce() -> F) {
    let _lock = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
    assert!(environment_is_isolated(), "the environment is not the isolated one: the backend setting, the audio hub URL or the audio token file is set");
    let runtime = match threads {
        Some(n) => tokio::runtime::Builder::new_multi_thread().worker_threads(n).enable_all().build(),
        None => tokio::runtime::Builder::new_current_thread().enable_all().build(),
    }
    .expect("runtime");
    runtime.block_on(in_local(body()));
}

/// The relay of a call that has none to fetch: its servers are closed loopback ports, so nothing outside is asked.
fn offline_relay() -> Relay {
    Relay { fqdn: "127.0.0.1".into(), udp_host: "127.0.0.1".into(), udp: 9, tcp: 9, username: "user".into(), credential: "secret".into() }
}

/// The attach answer: the links of the call and those of the conversation, all on the service.
fn attach_answer(svc: &LocalCallService) -> Value {
    json!({
        "callInvitation": { "links": { "progress": svc.link("progress"), "acceptance": svc.link("acceptance"), "callLeg": svc.link("callLeg") } },
        "additionalActionResponses": [{ "output": { "links": { "leave": svc.link("leave"), "updateEndpointState": svc.link("updateEndpointState") } } }],
    })
}

/// The Trouter push 107 of a call `call` that carries `offer`.
fn ring_push(svc: &LocalCallService, call: &str, offer: &str) -> Value {
    json!({ "evt": 107, "gp": {
        "callNotification": {
            "from": { "id": "8:orgid:00000000-0000-4000-8000-000000000001", "displayName": "Caller" },
            "to": { "participantId": "p-1" },
            "links": { "attach": svc.link("attach") },
            "mediaContent": { "blob": offer, "mediaLegId": LEG },
        },
        "conversationInvitation": { "conversationController": svc.link("join"), "isMultiParty": false },
        "debugContent": { "callId": call },
    }})
}

/// The Task 8 rig without a scripted media: the media is the build default (libwebrtc), the endpoint reaches nothing but
/// loopback, the negotiations keep the limits of the worker, and the service answers the attach with the links of the call
/// and takes the ringing, the acceptance, the mute and the leave.
async fn rig_native_call() -> (Rig, LocalCallService) {
    let svc = LocalCallService::start().await;
    svc.set_reply("attach", &attach_answer(&svc));
    let rig = new_rig_with(Some(offline_http())).await;
    (rig, svc)
}

/// The answer blob of the latest acceptance.
fn acceptance_blob(svc: &LocalCallService) -> String {
    let accepted = svc.posts("acceptance");
    accepted.last().expect("an acceptance")["callAcceptance"]["mediaContent"]["blob"].as_str().expect("an answer blob").to_string()
}

/// The blob of the latest answer to an offer of the far end.
fn last_answer(svc: &LocalCallService) -> String {
    svc.posts("mediaAnswer").last().expect("an answer")["mediaAnswer"]["mediaContent"]["blob"].as_str().expect("an answer blob").to_string()
}

/// Call number `n` of the rig: the push 107 carrying the offer of `far`, the ring, the answer command with the hub of `app`
/// in reach of `Worker::hub`, then the answer of the acceptance applied by `far`. The relay is the offline one in place of
/// the fetch of the ring.
async fn answer_incoming(rig: &mut Rig, svc: &LocalCallService, app: &AppHub, far: &mut FarEnd, n: u64) {
    let offer = far.offer(true).await;
    within(10, "the push rings", rig.w.on_request(request(900 + n, &ring_push(svc, &format!("call-{n}"), &offer)))).await;
    let call = rig.w.call.as_mut().expect("the push rang");
    assert!(call.state == State::Ringing, "the call rings");
    call.prefetch = Some(Prefetch::start(async { Ok(offline_relay()) }));
    settled("the offline relay was kept", || rig.w.call.as_ref().is_some_and(|c| c.prefetch.as_ref().is_some_and(|p| p.fresh(Instant::now()).is_some()))).await;
    let since = rig.w.call.as_ref().expect("call").since;
    let id = n * 10;
    let answer = json!({ "id": id, "op": "answer", "since": since });
    let command = answer.as_object().expect("command");
    within(40, "the answer command", HUB_URL.scope(app.url(), rig.w.run(command))).await;
    assert!(sent_to(rig, id).await == Some(json!({ "command": id, "ok": true })), "the answer command succeeded");
    let accepted = svc.posts("acceptance");
    assert!(accepted.len() as u64 == n, "one acceptance for each call");
    assert!(accepted[n as usize - 1]["callAcceptance"]["mediaContent"]["mediaLegId"] == LEG, "the acceptance carries the media leg of the push");
    far.apply_answer(&acceptance_blob(svc)).await;
}

/// The hangup command number `id`: answered, the call ended and its media and hub closed.
async fn hang_up(rig: &mut Rig, id: u64) {
    let hangup = json!({ "id": id, "op": "hangup" });
    within(15, "the hangup command", rig.w.run(hangup.as_object().expect("command"))).await;
    assert!(sent_to(rig, id).await == Some(json!({ "command": id, "ok": true })), "the hangup command succeeded");
    within(15, "the tick that ends the call", rig.w.tick()).await;
    assert!(rig.w.call.is_none(), "the call ended");
}

/// An offer of `peer` with `direction`, handed to the worker and answered by it, the answer applied by `peer`.
async fn negotiate(rig: &mut Rig, svc: &LocalCallService, peer: &mut FarEnd, direction: &str) {
    let offer = peer.reoffer(direction, false).await;
    feed(&mut rig.w, renegotiation_request_for(svc, &offer, false)).await;
    within(30, "the outcome of the negotiation", rig.w.next_outcome()).await;
    peer.apply_answer(&last_answer(svc)).await;
}

fn recorded(rig: &Rig, name: &str, detail: &str) -> bool {
    rig.w.call.as_ref().is_some_and(|c| c.report.has_step(name, detail))
}

fn holds_recorded(rig: &Rig) -> usize {
    rig.w.call.as_ref().map_or(0, |c| c.report.steps().iter().filter(|s| s.1 == "renegotiation" && s.2 == "hold").count())
}

/// The reports on disk, oldest first, each with its text.
fn saved(rig: &Rig) -> Vec<(String, Value)> {
    let mut paths: Vec<PathBuf> =
        std::fs::read_dir(rig.w.state_dir.join("call-reports")).expect("the report directory").map(|e| e.expect("an entry").path()).collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).expect("a report");
            let report: Value = serde_json::from_str(&text).expect("a report is JSON");
            (text, report)
        })
        .collect()
}

/// A report holds no SDP, no candidate line, no token and no link of the service.
fn clean(text: &str, rig: &Rig, svc: &LocalCallService) -> bool {
    let (token, service) = (rig.w.e.token(), svc.link("leave"));
    let service = service.trim_end_matches("leave/");
    !token.is_empty() && !text.contains("v=0") && !text.contains("a=candidate") && !text.contains(&token) && !text.contains(service)
}

fn steps_of(report: &Value) -> Vec<(u64, String, String)> {
    let text = |s: &Value, i: usize| s[i].as_str().expect("a step text").to_string();
    report["steps"].as_array().expect("steps").iter().map(|s| (s[0].as_u64().expect("a step time"), text(s, 1), text(s, 2))).collect()
}

/// `wanted` appear in `steps` in this order, each a name and, when given, its exact detail, and the times never go back.
fn follows(steps: &[(u64, String, String)], wanted: &[(&str, Option<&str>)]) -> bool {
    let mut at = 0;
    for (_, name, detail) in steps {
        if at < wanted.len() && wanted[at].0 == name && wanted[at].1.is_none_or(|d| d == detail) {
            at += 1;
        }
    }
    at == wanted.len() && steps.windows(2).all(|w| w[0].0 <= w[1].0)
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().expect("an object").keys().cloned().collect();
    keys.sort();
    keys
}

#[test]
fn an_incoming_call_is_answered_end_to_end_and_the_app_hears_the_far_end() {
    native(Some(2), || async {
        let app = AppHub::start(tone_pcm(10)).await;
        let (mut rig, svc) = rig_native_call().await;
        let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
        answer_incoming(&mut rig, &svc, &app, &mut far, 1).await;
        let up = Instant::now();
        let blob = acceptance_blob(&svc);
        assert!(blob.contains("a=setup:passive") && blob.contains("a=mid:audio_0"), "the answer has the shape of the dialect");
        assert!(sdp::declines_every_other_line(&far.last_offer(), &blob), "the answer declines every line the offer has beyond the audio");
        let (opened, app_hears, far_hears) = call_is_up(&app, &far, 1, up, FIRST).await;
        holds(&opened, "the worker opened one socket on the path of the hub, still open, within 3 s of the answer");
        holds(&app_hears, "the app hears the melody of the far end and none of its own tone");
        holds(&far_hears, "the far end hears the tone of the app and none of the melody");
        let media = rig.w.call.as_ref().and_then(|c| c.media.clone()).expect("the call has its media");
        assert!(media.backend() == Backend::Libwebrtc, "the build default is the native backend");
        hang_up(&mut rig, 11).await;
        assert!(svc.posts("leave").len() == 1, "the call was left once");
        holds(&by(ENDED, || app.closed()).await, "the worker released the microphone and closed its socket of the hub");
        far.close().await;
    });
}

#[test]
fn hold_mute_escalation_and_hangup_in_one_call() {
    native(Some(2), || async {
        let app = AppHub::start(tone_pcm(30)).await;
        let (mut rig, svc) = rig_native_call().await;
        let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
        answer_incoming(&mut rig, &svc, &app, &mut far, 1).await;
        let (opened, app_hears, far_hears) = call_is_up(&app, &far, 1, Instant::now(), FIRST).await;
        holds(&opened, "the worker opened one socket on the path of the hub, still open, within 3 s of the answer");
        both(&app_hears, &far_hears, "both ends hear each other before anything else happens");

        // hold, then resume: nothing crosses while it lasts, and both ways come back
        negotiate(&mut rig, &svc, &mut far, "inactive").await;
        assert!(recorded(&rig, "renegotiation", "hold"), "the hold was recorded");
        let (to_app, to_far) = both_listen(&app, &far, Duration::from_millis(1500), Duration::from_secs(2)).await;
        let (heard_app, heard_far) = (sounding(&to_app), sounding(&to_far));
        println!("FIGURE the hold: {heard_app} windows to the app, {heard_far} to the far end");
        assert!(heard_app <= 2 && heard_far <= 2, "nothing crosses during the hold: {heard_app} windows to the app, {heard_far} to the far end");
        negotiate(&mut rig, &svc, &mut far, "sendrecv").await;
        assert!(recorded(&rig, "renegotiation", "resume"), "the resume was recorded");
        let (app_hears, far_hears) = both_hear(&app, &far, FIRST).await;
        both(&app_hears, &far_hears, "both ends hear each other again after the resume");

        // mute: the far end gets silence and its packets keep coming, the app still hears the melody, then the tone returns
        let media = rig.w.call.as_ref().and_then(|c| c.media.clone()).expect("the call has its media");
        for (id, on) in [(20u64, true), (21, false)] {
            let mute = json!({ "id": id, "op": "mute", "on": on });
            within(15, "the mute command", rig.w.run(mute.as_object().expect("command"))).await;
            assert!(sent_to(&mut rig, id).await == Some(json!({ "command": id, "ok": true })), "the mute command succeeded");
            assert!(rig.w.call.as_ref().is_some_and(|c| c.muted == on), "the call is muted as asked");
            if on {
                let (sent, packets) = (media.counters.sent.load(Ordering::Relaxed), far.received_packets().await);
                let (to_app, to_far) = both_listen(&app, &far, Duration::from_millis(1500), Duration::from_secs(3)).await;
                let (sent_now, packets_now) = (media.counters.sent.load(Ordering::Relaxed), far.received_packets().await);
                let (samples, loudest, melody) = (to_far.len(), peak(&to_far), voices(&to_app).0);
                let (sent_more, packets_more) = (sent_now - sent, packets_now - packets);
                println!("FIGURE the mute: {samples} samples to the far end, peak {loudest}, {sent_more} sent and {packets_more} received packets, {melody} melody windows to the app");
                assert!(samples >= 96_000, "the far end gets audio while the call is muted: {samples} samples");
                assert!(loudest < 50, "the audio the far end gets while the call is muted is silent: peak {loudest}");
                assert!(sent_more >= 100 && packets_more >= 100, "the packets keep flowing while the call is muted: {sent_more} sent, {packets_more} received");
                assert!(carries_melody(&to_app), "the app still hears the far end while the call is muted: {melody} melody windows, {} tone windows", voices(&to_app).1);
            } else {
                let (app_hears, far_hears) = both_hear(&app, &far, FIRST).await;
                both(&app_hears, &far_hears, "both ends hear each other after the unmute");
            }
        }
        let marks: Vec<bool> = svc.posts("updateEndpointState").iter().map(|b| b["endpointState"]["state"]["isMuted"] == true).collect();
        assert!(marks == [true, false], "the service was told of the mute and of the unmute, in order");

        // escalation: a far end that plays the tone offers, the answer is posted, and it is promoted by its acknowledgement
        let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
        let offer = mixer.offer(true).await;
        feed(&mut rig.w, renegotiation_request_for(&svc, &offer, true)).await;
        within(30, "the outcome of the escalation", rig.w.next_outcome()).await;
        let escalation = svc.posts("mediaAnswer").len() - 1;
        mixer.apply_answer(&last_answer(&svc)).await;
        holds(&by(Duration::from_secs(10), || media.next_state() == Some(LinkState::Connected)).await, "the next peer connected within 10 s");
        feed(&mut rig.w, acknowledgement_request(&svc.ack_tag(escalation))).await;
        // three voices tell the sources apart: the first far end plays the melody, the mixer its tone, and from the promotion
        // on the app says a steady note that neither far end plays. The samples are made before the promotion and the app
        // switches to them only once it is confirmed, so the note cannot reach the first far end while that one may still
        // receive from the app. The first far end stays open, so a speaker that did not move would still bring its melody,
        // and a microphone that stayed on the first peer would bring the note to it
        let note = note_pcm(10);
        within(10, "the tick after the acknowledgement", rig.w.tick()).await;
        assert!(recorded(&rig, "peer-promoted", ""), "the acknowledgement promotes");
        let origin = Instant::now();
        let mut old = since(&far);
        app.say(note);
        let (app_hears, mixer_hears) = exchange(origin, FIRST, &app, &mixer, carries_tone, carries_note).await;
        holds(&app_hears, "the app hears the tone of the promoted peer and none of the melody of the first far end");
        holds(&mixer_hears, "the promoted peer hears the new note of the app, neither its own tone back nor the old tone or melody");
        let old_note = note_windows(&old()).0;
        println!("FIGURE the first far end after the promotion: {old_note} note windows");
        assert!(old_note <= 2, "the first far end no longer gets the voice of the app: {old_note} note windows");
        far.close().await;

        // a hold on the promoted peer is answered on it
        negotiate(&mut rig, &svc, &mut mixer, "inactive").await;
        assert!(holds_recorded(&rig) == 2, "the hold of the promoted peer was recorded");
        let (to_app, to_mixer) = both_listen(&app, &mixer, Duration::from_millis(1500), Duration::from_secs(2)).await;
        let (heard_app, heard_mixer) = (sounding(&to_app), sounding(&to_mixer));
        println!("FIGURE the hold of the promoted peer: {heard_app} windows to the app, {heard_mixer} to the promoted peer");
        assert!(heard_app <= 2 && heard_mixer <= 2, "nothing crosses during the hold of the promoted peer: {heard_app} windows to the app, {heard_mixer} to the promoted peer");
        let answers = svc.posts("mediaAnswer");
        let one_leg = answers.iter().all(|a| a["mediaAnswer"]["mediaContent"]["mediaLegId"] == LEG);
        assert!(answers.len() == 4 && one_leg, "one media leg for the call, whichever peer answers");

        let ipc = rig.w.call.as_ref().expect("call").report();
        let ipc_keys = ["active", "answered", "caller", "ended", "muted", "ringing", "seen", "since"];
        assert!(sorted_keys(&ipc["call"]) == ipc_keys, "the IPC report keys did not change");

        hang_up(&mut rig, 22).await;
        assert!(svc.posts("leave").len() == 1, "the call was left once");
        holds(&by(ENDED, || app.closed()).await, "the worker released the microphone and closed its socket of the hub");
        let reports = saved(&rig);
        assert!(reports.len() == 1, "one report was saved");
        let (text, report) = &reports[0];
        assert!(clean(text, &rig, &svc), "the report holds no SDP, candidate, token or link");
        let wanted: [(&str, Option<&str>); 10] = [
            ("ring", None),
            ("attached", None),
            ("answer", None),
            ("accepted", None),
            ("renegotiation", Some("hold")),
            ("renegotiation", Some("resume")),
            ("renegotiation", Some("escalation")),
            ("peer-promoted", Some("")),
            ("renegotiation", Some("hold")),
            ("end", Some("hangup")),
        ];
        assert!(follows(&steps_of(report), &wanted), "the steps of the report are these, in this order");
        assert!(
            sorted_keys(report) == ["answered", "direction", "end", "group", "media", "peer", "since", "steps", "trouterLost", "video"],
            "the report has the keys it had"
        );
        assert!(report["answered"] == true && report["end"] == "hangup" && report["direction"] == "in", "the report says how the call went");
        assert!(sorted_keys(&report["media"]) == ["backend", "codec", "decodedMs", "pair", "rtp"], "the media of the report has its keys");
        assert!(report["media"]["backend"] == "libwebrtc", "the report names the backend");
        let rtp = &report["media"]["rtp"];
        assert!(rtp["sent"].as_u64().unwrap_or(0) > 0 && rtp["received"].as_u64().unwrap_or(0) > 0, "the report counts packets both ways");
        mixer.close().await;
    });
}

#[test]
fn two_calls_in_a_row_in_one_worker() {
    native(Some(2), || async {
        let app = AppHub::start(tone_pcm(30)).await;
        let (mut rig, svc) = rig_native_call().await;
        for round in 1..=2u64 {
            let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
            answer_incoming(&mut rig, &svc, &app, &mut far, round).await;
            let (opened, app_hears, far_hears) = call_is_up(&app, &far, round as usize, Instant::now(), NEXT).await;
            holds(&opened, &format!("round {round}: the call has a socket of its own, open, within 3 s of the answer"));
            both(&app_hears, &far_hears, &format!("round {round}: both ends hear each other"));
            hang_up(&mut rig, round * 10 + 1).await;
            assert!(svc.posts("leave").len() as u64 == round, "round {round}: the call was left once");
            holds(&by(ENDED, || app.closed()).await, &format!("round {round}: the worker released the microphone and closed the socket of the call"));
            far.close().await;
        }
        let reports = saved(&rig);
        assert!(reports.len() == 2, "a report for each call");
        for (text, report) in &reports {
            assert!(clean(text, &rig, &svc), "a report holds no SDP, candidate, token or link");
            assert!(report["end"] == "hangup" && report["answered"] == true && report["media"]["backend"] == "libwebrtc", "a report says how its call went");
        }
    });
}

mod isolated {
    use super::*;

    fn threads() -> usize {
        std::fs::read_dir("/proc/self/task").expect("the task directory").count()
    }

    /// A call with an offer of the far end answered by the media and its POST held by the service, then the stop of the worker.
    async fn call_and_stop(round: usize) {
        let app = AppHub::start(tone_pcm(10)).await;
        let (mut rig, svc) = rig_native_call().await;
        let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
        answer_incoming(&mut rig, &svc, &app, &mut far, 1).await;
        let up = Instant::now();
        let marker = rig.w.state_dir.join("owned-registration.json");
        let owned = json!({ "endpoint": rig.w.e.registration, "registrar": rig.w.e.registrar() });
        crate::agent::write_private(&marker, owned.to_string().as_bytes()).expect("the registration marker");
        let (opened, app_hears, far_hears) = call_is_up(&app, &far, 1, up, FIRST).await;
        holds(&opened, &format!("round {round}: the worker opened one socket on the path of the hub, still open, within 3 s of the answer"));
        both(&app_hears, &far_hears, &format!("round {round}: both ends hear each other before the stop"));
        let (media, hub) = {
            let call = rig.w.call.as_ref().expect("call");
            (Arc::downgrade(call.media.as_ref().expect("media")), Arc::downgrade(call.hub.as_ref().expect("hub")))
        };

        svc.hold("mediaAnswer");
        let offer = far.reoffer("inactive", false).await;
        feed(&mut rig.w, renegotiation_request_for(&svc, &offer, false)).await;
        let posted = by(Duration::from_secs(10), || !svc.posts("mediaAnswer").is_empty()).await;
        holds(&posted, &format!("round {round}: the media answered and the service holds its POST"));
        assert!(
            rig.w.call.as_ref().is_some_and(|c| c.negotiation.as_ref().is_some_and(Task::running)),
            "round {round}: the negotiation is in flight when the worker stops"
        );
        assert!(marker.exists(), "round {round}: the registration marker exists before the stop");
        assert!(app.accepted() == 1 && app.open() == 1 && app.on_path() && !app.closed(), "round {round}: the socket of the hub is open just before the stop");

        let begun = Instant::now();
        within(20, "the stop of the worker", rig.w.stop()).await;
        assert!(rig.w.call.is_none(), "round {round}: the call is gone");
        assert!(svc.posts("leave").len() == 1, "round {round}: the call was left once");
        assert!(!marker.exists(), "round {round}: the registration marker is gone");
        let closed = by_from(begun, ENDED, || app.closed()).await;
        holds(&closed, &format!("round {round}: the worker released the microphone and closed its socket of the hub within 3 s of the stop"));
        let released = by_from(begun, ENDED, || media.upgrade().is_none() && hub.upgrade().is_none()).await;
        holds(&released, &format!("round {round}: nothing keeps the media or the hub within 3 s of the stop"));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let received = far.received_packets().await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(far.received_packets().await == received, "round {round}: the far end receives nothing more");
        svc.release("mediaAnswer");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(svc.posts("mediaAnswer").len() == 1 && svc.posts("rejection").is_empty(), "round {round}: the cancelled negotiation posts nothing more");
        assert!(rig.w.outcomes.try_recv().is_err(), "round {round}: a negotiation outlived the stop and reported its outcome");
        within(10, "the close of the far end", far.close()).await;
    }

    #[test]
    fn the_worker_stops_cleanly_with_a_call_and_a_negotiation_in_progress() {
        native(Some(2), || async {
            call_and_stop(0).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let baseline = threads();
            for round in 1..=3 {
                call_and_stop(round).await;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            let now = threads();
            assert!(now <= baseline + 2, "threads {now} against warmed baseline {baseline}");
        });
    }
}

#[path = "serve_meeting_native_tests.rs"]
mod meeting;
