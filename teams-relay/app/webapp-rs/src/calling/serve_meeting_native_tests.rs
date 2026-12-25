//! A join of a meeting on the libwebrtc backend, end to end and offline: the worker joins a synthetic meeting whose conversation
//! service is the local `MeetingService` and whose mixer is a raw libwebrtc far end. The mixer answers the offer the join posts,
//! the lobby acceptance and the roster of the admission reach the worker as callbacks on links issued to the call, and the mixer
//! speaks the melody while the app hub of `serve_native_tests` says the tone. The tests change no environment variable: the
//! environment of the join builds the real media from the offline relay and names the loopback hub itself.

use super::super::tests::{new_rig_as, socket_of, trouter_status};
use super::*;
use crate::calling::join::account_now;
use crate::calling::meeting::testing::{MeetingService, ORGANIZER, OWN, TENANT, THREAD, delta, muted};

/// The media leg the join body carries.
const JOIN_LEG: &str = "LEGJOIN1";

/// Ids of the callbacks the tests send to the worker.
static CALLBACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(7000);

/// The environment of a join task on the libwebrtc backend: the media is made from the offline relay, so no relay is fetched,
/// the hub is the loopback one of the app, and the service is the one of the test.
struct NativeEnv {
    e: Arc<Endpoint>,
    hub: HubTarget,
    url: String,
}

#[async_trait]
impl JoinEnv for NativeEnv {
    async fn acquire(&self) -> R<Acquired> {
        let hub = hub_of(Some(self.hub.clone())).await;
        let mut chosen = None;
        let (media, ice) = make_media(&self.e, &account_now(&self.e), hub.clone(), Some(offline_relay()), &mut chosen).await?;
        let offer = media.offer().await?;
        let acquired = Acquired::new(media, hub.clone(), ice, offer, JOIN_LEG.into());
        Worker::start_audio(acquired.media(), hub);
        Ok(acquired)
    }

    async fn apply_answer(&self, media: Arc<Media>, ngc: String) -> R<()> {
        media.answer(&ngc).await
    }

    fn service_url(&self) -> R<String> {
        Ok(self.url.clone())
    }
}

/// The service answers a resolve, a subscribe and a join that leaves the client in the lobby, and every leave and state post.
fn serve_all(svc: &MeetingService) {
    svc.answer("/conversations#resolve", 201, &svc.conversation_answer());
    svc.answer("/conversations#subscribe", 201, &svc.subscribed_answer());
    svc.answer("/controller", 200, &svc.joined_answer(true));
    for path in ["/resolver/leave", "/subscription/leave", "/joined/leave", "/joined/state", "/subscription/notify"] {
        svc.answer(path, 200, &json!({}));
    }
}

/// The join command number 1: from the chat of the meeting, or by the code of its link.
fn join_op(link: bool) -> Map<String, Value> {
    let op = if link {
        json!({ "id": 1, "op": "join", "via": "link", "target": { "code": "123456789012", "passcode": "abc123" } })
    } else {
        json!({ "id": 1, "op": "join", "via": "chat", "expect": THREAD, "target": { "thread": THREAD, "tenant": TENANT, "organizer": ORGANIZER } })
    };
    op.as_object().cloned().expect("command")
}

/// The body of an acceptance from the lobby with `blob` as its answer.
fn lobby_acceptance_of(blob: &str) -> Value {
    json!({ "callAcceptance": { "mediaContent": { "blob": blob }, "controllerName": "lobby" } })
}

/// The mediaRenegotiation callback of a re-offer of the mixer, whose reply links are on `lsvc`.
fn reoffer_body(lsvc: &LocalCallService, offer: &str) -> Value {
    json!({ "mediaRenegotiation": {
        "mediaContent": { "blob": offer, "newOffer": false, "isTwoPartyToMultiPartyEscalation": false },
        "links": { "mediaAnswer": lsvc.link("mediaAnswer"), "rejection": lsvc.link("rejection") },
    }})
}

/// `done` holds within `secs`.
async fn until(secs: u64, what: &str, done: impl FnMut() -> bool) {
    assert!(wait_for(Duration::from_secs(secs), done).await, "not in {secs} s: {what}");
}

/// The loop's look at the join task, repeated until `done` holds on the call.
async fn collected(w: &mut Worker, what: &str, mut done: impl FnMut(&Call) -> bool) {
    until(10, what, || {
        w.collect_meeting();
        w.call.as_ref().is_some_and(&mut done)
    })
    .await;
}

fn scope_of(w: &Worker) -> Scope {
    w.call.as_ref().and_then(|c| c.meeting.as_ref()).expect("a meeting call").scope
}

fn call_report(w: &Worker) -> Value {
    w.call.as_ref().expect("call").report()["call"].clone()
}

fn meeting_phase(w: &Worker) -> Value {
    call_report(w)["meeting"]["phase"].clone()
}

/// The callback at `url`, answered and acted on; the status the worker answered it with. The request is stamped with the socket
/// the endpoint is on, as the loop does for a delivery.
async fn deliver_to(rig: &mut Rig, url: &str, body: &Value) -> Option<u16> {
    let id = CALLBACKS.fetch_add(1, Ordering::Relaxed);
    let mut req = Request::arriving(id, 1, url, &body.to_string());
    req.generation = socket_of(&rig.w);
    feed(&mut rig.w, req).await;
    trouter_status(rig, id).await
}

/// A callback of `kind` on a link issued to the call.
async fn deliver(rig: &mut Rig, kind: &str, body: &Value) -> Option<u16> {
    let url = rig.w.e.link_in(scope_of(&rig.w), kind);
    deliver_to(rig, &url, body).await
}

/// Ticks the worker, as its loop does, until the call is in the record and the record has ended.
async fn ticked_out(w: &mut Worker) {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        w.tick().await;
        if w.call.is_none() && w.teardown.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the teardown did not end in 20 s");
}

/// The mute values posted to the service for the joined conversation, in order.
fn state_posts(svc: &MeetingService) -> Vec<bool> {
    svc.seen("/joined/state")
        .iter()
        .map(|p| serde_json::from_str::<Value>(&p.body).expect("json")["endpointState"]["state"]["isMuted"].as_bool().expect("a mute value"))
        .collect()
}

/// The leaves the service received: the resolver, the subscription and the joined conversation.
fn leaves_of(svc: &MeetingService) -> (usize, usize, usize) {
    (svc.seen("/resolver/leave").len(), svc.seen("/subscription/leave").len(), svc.seen("/joined/leave").len())
}

/// The body of the join the service received.
fn join_body(svc: &MeetingService) -> Value {
    serde_json::from_str(&svc.seen("/controller")[0].body).expect("the join body is JSON")
}

/// A worker that has joined a synthetic meeting and sits in its lobby: the join answered, the mixer's answer applied by the
/// media as a lobby acceptance, the mixer connected. The app hub says the tone and the mixer plays the melody.
struct Meet {
    rig: Rig,
    svc: MeetingService,
    app: AppHub,
    mixer: FarEnd,
}

impl Meet {
    async fn in_the_lobby(link: bool) -> Meet {
        let svc = MeetingService::start().await;
        serve_all(&svc);
        let app = AppHub::start(tone_pcm(30)).await;
        let mut rig = new_rig_as(Some(offline_http()), OWN.rsplit(':').next()).await;
        rig.w.join_env = Some(Arc::new(NativeEnv { e: rig.w.e.clone(), hub: HubTarget { url: app.url(), token: None }, url: svc.url("/conversations") }));
        within(10, "the join command", rig.w.run(&join_op(link))).await;
        assert!(sent_to(&mut rig, 1).await == Some(json!({ "command": 1, "ok": true })), "the join command was accepted");
        until(20, "the join was posted", || svc.seen("/controller").len() == 1).await;
        let mut mixer = FarEnd::new(&PeerConnectionFactory::default(), true).await;
        let offer = join_body(&svc)["callInvitation"]["mediaContent"]["blob"].as_str().expect("the join carries the offer").to_string();
        let answer = mixer.accept(&offer).await;
        collected(&mut rig.w, "the join answered", |c| c.report.has_step("joined", "")).await;
        assert!(meeting_phase(&rig.w) == "lobby", "the join answer left the client in the lobby");
        assert!(deliver(&mut rig, "call/acceptance", &lobby_acceptance_of(&answer)).await == Some(200), "the lobby acceptance was answered");
        collected(&mut rig.w, "the answer of the mixer was applied", |c| c.meeting.as_ref().is_some_and(|m| m.session.applied())).await;
        assert!(mixer.connected(10).await, "the mixer is connected within 10 s");
        Meet { rig, svc, app, mixer }
    }

    fn media(&self) -> Arc<Media> {
        self.rig.w.call.as_ref().and_then(|c| c.media.clone()).expect("the call has its media")
    }

    /// The command `op` with `rest` added, answered ok.
    async fn command(&mut self, id: u64, op: &str, rest: Value) {
        let mut command = json!({ "id": id, "op": op });
        for (key, value) in rest.as_object().cloned().unwrap_or_default() {
            command[key] = value;
        }
        within(15, "the command", self.rig.w.run(command.as_object().expect("command"))).await;
        assert!(sent_to(&mut self.rig, id).await == Some(json!({ "command": id, "ok": true })), "the {op} command succeeded");
    }

    /// The roster of the admission: the client is a participant of the meeting.
    async fn admit(&mut self) {
        let admission = delta(3, &[(OWN, muted("Sam", 3))]);
        assert!(deliver(&mut self.rig, "conversation/rosterUpdate", &admission).await == Some(200), "the admission was answered");
        assert!(meeting_phase(&self.rig.w) == "in", "the roster admitted the client");
    }

    /// The unmute the service confirmed reached the media.
    async fn unmuted(&mut self) {
        collected(&mut self.rig.w, "the confirmed unmute reached the media", |c| c.media.as_ref().is_some_and(|m| !m.muted.load(Ordering::SeqCst))).await;
    }

    /// The hang-up, and the teardown of the call ran out.
    async fn leave(&mut self) {
        self.command(90, "hangup", json!({})).await;
        ticked_out(&mut self.rig.w).await;
    }
}

/// What the mixer gets over five seconds from now, the first second included: silence, with the packets still coming.
async fn silence(meet: &Meet, what: &str) {
    let mut pull = since(&meet.mixer);
    let before = meet.mixer.received_packets().await;
    let heard = listen(Duration::from_secs(5), &mut pull).await;
    let packets = meet.mixer.received_packets().await - before;
    let (samples, loudest) = (heard.len(), peak(&heard));
    println!("FIGURE {what}: {samples} samples to the mixer, peak {loudest}, {packets} received packets");
    assert!(samples >= 96_000, "{what}: the mixer gets audio: {samples} samples");
    assert!(loudest < 50, "{what}: the audio the mixer gets is silent: peak {loudest}");
    assert!(packets >= 150, "{what}: the stream keeps running: {packets} packets");
}

#[test]
fn a_chat_join_reaches_the_lobby_and_the_mixer_hears_silence_until_admission_and_a_confirmed_unmute() {
    native(Some(2), || async {
        let mut meet = Meet::in_the_lobby(false).await;
        meet.svc.hold("/joined/state");
        meet.command(2, "mute", json!({ "on": false })).await;
        assert!(call_report(&meet.rig.w)["muted"] == false, "the wish to be unmuted is recorded");
        assert!(meet.media().muted.load(Ordering::SeqCst), "the media is muted in the lobby");
        silence(&meet, "in the lobby").await;
        assert!(meet.svc.seen("/joined/state").is_empty(), "no state post in the lobby");

        meet.admit().await;
        until(5, "the wish is posted at admission", || meet.svc.seen("/joined/state").len() == 1).await;
        assert!(state_posts(&meet.svc) == [false], "the unmute was posted once");
        collected(&mut meet.rig.w, "the answer is applied and the call is connected", |c| c.state == State::Connected).await;
        silence(&meet, "after admission, the unmute post held").await;
        assert!(meet.media().muted.load(Ordering::SeqCst), "an unmute that is not confirmed is not applied to the media");
        assert!(call_report(&meet.rig.w)["muted"] == false && meet.svc.seen("/joined/state").len() == 1, "the wish stays recorded, posted once");

        // the confirmed unmute: the mixer hears the tone of the app, which proves that the silence above was the mute and not a dead path
        meet.svc.release("/joined/state");
        meet.unmuted().await;
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "both ends hear each other once the unmute is confirmed");
        meet.leave().await;
        meet.mixer.close().await;
    });
}

#[test]
fn after_a_confirmed_unmute_the_audio_runs_both_ways_and_mute_and_unmute_follow() {
    native(Some(2), || async {
        let mut meet = Meet::in_the_lobby(false).await;
        meet.command(2, "mute", json!({ "on": false })).await;
        meet.admit().await;
        meet.unmuted().await;
        assert!(state_posts(&meet.svc) == [false], "the server mute was posted once");
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "the app hears the melody of the mixer and the mixer the tone of the app");

        // mute: the mixer gets silence and its packets keep coming, the app still hears the melody
        let media = meet.media();
        meet.command(3, "mute", json!({ "on": true })).await;
        assert!(media.muted.load(Ordering::SeqCst), "the mute reached the media");
        let (sent, packets) = (media.counters.sent.load(Ordering::Relaxed), meet.mixer.received_packets().await);
        let (to_app, to_mixer) = both_listen(&meet.app, &meet.mixer, Duration::from_millis(1500), Duration::from_secs(3)).await;
        let (sent_now, packets_now) = (media.counters.sent.load(Ordering::Relaxed), meet.mixer.received_packets().await);
        let (samples, loudest, melody) = (to_mixer.len(), peak(&to_mixer), voices(&to_app).0);
        let (sent_more, packets_more) = (sent_now - sent, packets_now - packets);
        println!("FIGURE the mute: {samples} samples to the mixer, peak {loudest}, {sent_more} sent and {packets_more} received packets, {melody} melody windows to the app");
        assert!(samples >= 96_000, "the mixer gets audio while the call is muted: {samples} samples");
        assert!(loudest < 50, "the audio the mixer gets while the call is muted is silent: peak {loudest}");
        assert!(sent_more >= 100 && packets_more >= 100, "the packets keep flowing while the call is muted: {sent_more} sent, {packets_more} received");
        assert!(carries_melody(&to_app), "the app still hears the mixer while the call is muted: {melody} melody windows, {} tone windows", voices(&to_app).1);

        meet.command(4, "mute", json!({ "on": false })).await;
        meet.unmuted().await;
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "both ends hear each other after the unmute");
        assert!(state_posts(&meet.svc) == [false, true, false], "the service was told of the unmute, the mute and the unmute, in order");

        meet.leave().await;
        meet.mixer.close().await;
    });
}

#[test]
fn a_mixer_reoffer_with_video_declines_every_other_line_and_the_audio_goes_on_on_the_one_leg_and_the_calls_ice() {
    native(Some(2), || async {
        let mut meet = Meet::in_the_lobby(false).await;
        meet.command(2, "mute", json!({ "on": false })).await;
        meet.admit().await;
        meet.unmuted().await;
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "both ends hear each other before the re-offer");

        let lsvc = LocalCallService::start().await;
        let offer = meet.mixer.reoffer("sendrecv", true).await;
        let body = reoffer_body(&lsvc, &offer);

        // a callback on a link of another call is answered and ignored
        let foreign = meet.rig.w.e.new_scope();
        let url = meet.rig.w.e.link_in(foreign, "call/mediaRenegotiation");
        assert!(deliver_to(&mut meet.rig, &url, &body).await == Some(200), "a callback of another call was answered");
        let stale = meet.rig.w.call.as_ref().expect("call").report.steps().iter().filter(|s| s.1 == "stale callback").count();
        assert!(stale == 1 && lsvc.posts("mediaAnswer").is_empty() && lsvc.posts("rejection").is_empty(), "the callback of another call was counted and nothing was posted");

        // the re-offer on a link issued to the call is answered
        assert!(deliver(&mut meet.rig, "call/mediaRenegotiation", &body).await == Some(200), "the re-offer was answered");
        until(15, "the answer was posted", || !lsvc.posts("mediaAnswer").is_empty()).await;
        within(30, "the outcome of the renegotiation", meet.rig.w.next_outcome()).await;
        let posted = lsvc.posts("mediaAnswer");
        assert!(posted.len() == 1 && lsvc.posts("rejection").is_empty(), "one answer and no rejection");
        let answer = posted[0]["mediaAnswer"]["mediaContent"]["blob"].as_str().expect("an answer blob").to_string();
        assert!(sdp::declines_every_other_line(&offer, &answer), "the answer declines every line the offer has beyond the audio");
        assert!(answer.contains("m=video 0 ") && answer.contains("a=mid:video_1") && answer.contains("a=mid:audio_0"), "the video line is declined with port 0 and the mid of the offer");
        let leg = join_body(&meet.svc)["callInvitation"]["mediaContent"]["mediaLegId"].clone();
        assert!(leg == JOIN_LEG && posted[0]["mediaAnswer"]["mediaContent"]["mediaLegId"] == leg, "the answer carries the media leg of the join body");
        let ice = format!("{:?}", meet.rig.w.call.as_ref().expect("call").ice);
        assert!(ice == format!("{:?}", relay_servers(&offline_relay())), "the call keeps the ICE list of the join for its next peer");

        meet.mixer.apply_answer(&answer).await;
        assert!(meet.rig.w.call.as_ref().is_some_and(|c| c.state == State::Connected), "the call stays connected");
        assert!(meet.media().state() == LinkState::Connected, "the link stays connected");
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "both ends hear each other after the re-offer");

        meet.leave().await;
        meet.mixer.close().await;
    });
}

#[test]
fn a_link_join_by_code_runs_the_same_chain_to_audio() {
    native(Some(2), || async {
        let mut meet = Meet::in_the_lobby(true).await;
        let resolves = meet.svc.seen("/conversations");
        assert!(resolves.len() == 2, "a resolve and a subscribe");
        let (first, second): (Value, Value) = (serde_json::from_str(&resolves[0].body).expect("json"), serde_json::from_str(&resolves[1].body).expect("json"));
        assert!(first["meetingData"].is_object() && second["groupChat"]["threadId"] == THREAD, "the code is resolved, then the thread is subscribed");
        until(5, "the resolver was left", || meet.svc.seen("/resolver/leave").len() == 1).await;
        assert!(leaves_of(&meet.svc) == (1, 0, 0), "one leave of the resolver, none yet of the conversation");

        meet.command(2, "mute", json!({ "on": false })).await;
        meet.admit().await;
        meet.unmuted().await;
        assert!(state_posts(&meet.svc) == [false], "the unmute was posted once and confirmed");
        let (app_hears, mixer_hears) = both_hear(&meet.app, &meet.mixer, FIRST).await;
        both(&app_hears, &mixer_hears, "both ends hear each other after the link join");

        meet.leave().await;
        assert!(leaves_of(&meet.svc) == (1, 0, 1), "one leave for each conversation the join made");
        meet.mixer.close().await;
    });
}

mod isolated {
    use super::*;
    use crate::calling::testkit::gone_by_five;

    fn threads() -> usize {
        std::fs::read_dir("/proc/self/task").expect("the task directory").count()
    }

    /// A joined and admitted call, left by the app: the mixer, the hub, the leaves and the record are all done with.
    async fn join_and_leave(round: usize) {
        let mut meet = Meet::in_the_lobby(false).await;
        meet.admit().await;
        collected(&mut meet.rig.w, "the answer is applied and the call is connected", |c| c.state == State::Connected).await;
        assert!(meet.app.accepted() == 1 && meet.app.open() == 1 && meet.app.on_path(), "round {round}: the worker opened one socket of the hub, open before the leave");

        let (begun, origin) = (Instant::now(), tokio::time::Instant::now());
        meet.leave().await;
        assert!(meet.rig.w.call.is_none() && meet.rig.w.teardown.is_none(), "round {round}: the call and its teardown record are gone");
        assert!(leaves_of(&meet.svc) == (0, 0, 1), "round {round}: one leave, of the joined conversation");
        let hub = by_from(begun, Duration::from_secs(5), || meet.app.closed()).await;
        holds(&hub, &format!("round {round}: the worker released the microphone and closed its socket of the hub"));
        gone_by_five(&format!("round {round}"), origin, &[&meet.mixer], None).await;
        let reports = saved(&meet.rig);
        assert!(reports.len() == 1 && reports[0].1["end"] == "meeting left", "round {round}: one report, of a meeting that was left");
        let wanted: [(&str, Option<&str>); 4] = [("joined", None), ("admitted", None), ("left", Some("1 left, 0 failed, 0 abandoned")), ("end", Some("meeting left"))];
        assert!(follows(&steps_of(&reports[0].1), &wanted), "round {round}: the leave was counted as left");
        within(10, "the close of the mixer", meet.mixer.close()).await;
    }

    #[test]
    fn a_leave_tears_everything_down_and_leaves_no_thread_socket_or_task_behind() {
        native(Some(2), || async {
            join_and_leave(0).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let baseline = threads();
            for round in 1..=3 {
                join_and_leave(round).await;
            }
            until(15, "the threads are back within 2 of the warmed baseline", || threads() <= baseline + 2).await;
        });
    }
}
