//! The libwebrtc backend through the facade, against a far end that speaks the dialect over a raw libwebrtc peer.

use super::super::{Backend, Inner, LinkState, Media, Reanswer};
use super::{Held, Next, REMOTE_SET, Step, Totals, locked, native, next_version, parse, totals};
use crate::agent::text_of;
use crate::calling::sdp::{self, Hold};
use crate::calling::testkit::{
    AudioCount, FarEnd, HostWatch, InboundAudio, NATIVE_ERRORS, RESTART_METHOD, connected_call, error_vector, escalate, gone_by_five, heard_melody, melody_microphone, next_connected, pcm_of, peak,
    promoted_call, std_instant, voices, whole_offer, wait_for, audio_count, started,
};
use libwebrtc::peer_connection::AnswerOptions;
use libwebrtc::peer_connection_factory::PeerConnectionFactory;
use libwebrtc::session_description::SdpType;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Closes both ends, then observes that the sink of the hub delivers nothing more.
async fn end(m: &Media, far: &FarEnd, rx: &mut mpsc::UnboundedReceiver<Vec<i16>>) {
    m.close().await;
    far.close().await;
    assert_eq!(m.state(), LinkState::Closed);
    let _ = pcm_of(rx);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(pcm_of(rx).is_empty(), "the sink delivers nothing after the close");
}

#[tokio::test]
async fn an_incoming_offer_is_answered_in_the_shape_of_the_offer() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let m = Media::new(Backend::Libwebrtc, vec![], tx).await.unwrap();
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let offer = far.offer(true).await;
    let answer = m.accept_offer(&offer).await.unwrap();
    let l: Vec<&str> = answer.split("\r\n").collect();
    assert!(l.contains(&"a=mid:audio_0") && l.contains(&"a=mid:video_1") && l.contains(&"a=setup:passive") && l.contains(&"a=group:BUNDLE audio_0"));
    assert!(l.iter().any(|x| x.starts_with("m=video 0 RTP/SAVP")) && l.iter().any(|x| x.starts_with("a=candidate:")) && !answer.contains("a=setup:active"));
    assert!(sdp::declines_every_other_line(&offer, &answer));
    m.close().await;
    far.close().await;
}

#[tokio::test]
async fn the_hub_hears_the_far_end_and_the_far_end_hears_the_hub() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (heard_by_hub, heard_by_far) = (pcm_of(&mut rx), far.heard());
    assert!(heard_by_hub.len() >= 48_000 * 3 && heard_by_far.len() >= 48_000 * 3, "hub {} samples, far end {}; {}", heard_by_hub.len(), heard_by_far.len(), host.report(5));
    assert!(heard_melody(&heard_by_hub) && heard_melody(&heard_by_far));
    let decoded = m.counters.decoded_samples.load(Ordering::Relaxed);
    assert!(decoded >= 48_000 * 3, "the hub decoded {decoded} samples; {}", host.report(5));
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn an_outgoing_offer_is_answered_by_the_far_end_and_both_sides_hear_each_other() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let m = Media::new(Backend::Libwebrtc, vec![], tx).await.unwrap();
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let offer = m.offer().await.unwrap();
    let answer = far.accept(&offer).await;
    m.answer(&answer).await.unwrap();
    m.start_sending(melody_microphone());
    assert!(wait_for(Duration::from_secs(10), || m.state() == LinkState::Connected).await, "connected within 10 s");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(heard_melody(&pcm_of(&mut rx)) && heard_melody(&far.heard()));
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn mute_sends_silence_and_keeps_the_packets_coming() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    m.muted.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (mark, packets) = (far.heard().len(), far.received_packets().await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let heard = far.heard();
    let quiet = &heard[mark..];
    assert!(quiet.len() >= 48_000, "the far end plays samples while the hub is muted, saw {}; {}", quiet.len(), host.report(2));
    assert!(quiet.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) < 50, "muted audio is silence");
    let arrived = far.received_packets().await - packets;
    assert!(arrived >= 80, "packets keep coming while muted, {arrived} in 2 s; {}", host.report(2));
    m.muted.store(false, Ordering::Relaxed);
    let mark = far.heard().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(heard_melody(&far.heard()[mark..]), "the melody returns after unmute");
    end(&m, &far, &mut rx).await;
}

/// The closure blocks the feeder thread once for 300 ms, inside the band the old reset dropped (over 200 ms, up to the 400 ms
/// of the rule), and the test reads only the log of the calls the closure received. The pulls are on a 20 ms grid, so the
/// pairs lost to the stall are the calls the grid has run ahead of the count by, taken from the calls on time after the
/// stall. The rule may skip the pairs beyond 40 ticks of the lateness at the wake, which the test computes from the measured
/// exit of the block (2 ms of margin for the anchor of the grid and the push after the closure), so a pause of the host that
/// lengthens the block is not counted against the feeder.
#[tokio::test]
async fn a_stall_of_the_feeder_is_made_up_for_by_the_pulls_it_missed() {
    type Stall = Option<(usize, std::time::Instant, std::time::Instant)>;
    let host = HostWatch::start();
    let calls: Arc<std::sync::Mutex<Vec<std::time::Instant>>> = Arc::default();
    let stalled: Arc<std::sync::Mutex<Stall>> = Arc::default();
    let arm = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let m = Media::new(Backend::Libwebrtc, vec![], tx).await.expect("a libwebrtc peer");
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let answer = m.accept_offer(&far.offer(false).await).await.unwrap_or_else(|e| panic!("the offer is answered: {}", text_of(&e)));
    far.apply_answer(&answer).await;
    {
        let (calls, stalled, arm) = (calls.clone(), stalled.clone(), arm.clone());
        m.start_sending(Box::new(move || {
            let entered = std::time::Instant::now();
            let n = {
                let mut log = locked(&calls);
                log.push(entered);
                log.len() - 1
            };
            if arm.swap(false, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(300));
                *locked(&stalled) = Some((n, entered, std::time::Instant::now()));
            }
            vec![0; 960]
        }));
    }
    assert!(wait_for(Duration::from_secs(10), || m.state() == LinkState::Connected).await, "connected within 10 s");
    tokio::time::sleep(Duration::from_secs(1)).await;
    arm.store(true, Ordering::SeqCst);
    let blocked = wait_for(Duration::from_secs(5), || locked(&stalled).is_some()).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let window = host.report(2);
    let seen = locked(&calls).clone();
    let hit: Stall = *locked(&stalled);
    let Some((b, entered, exited)) = hit else { panic!("setup: the closure was never blocked; {window}") };
    assert!(blocked && b >= 15 && seen.len() > b + 20, "setup: {} calls, the block at call {b}; {window}", seen.len());
    let base = seen[0];
    let us = |t: std::time::Instant| i64::try_from(t.saturating_duration_since(base).as_micros()).unwrap_or(i64::MAX);
    let tick = |n: usize| 20_000 * i64::try_from(n).unwrap_or(i64::MAX);
    let offsets: Vec<i64> = (b - 15..b).map(|n| us(seen[n]) - tick(n)).collect();
    let anchor = offsets.iter().copied().min().unwrap_or(0);
    let spread = offsets.iter().copied().max().unwrap_or(0) - anchor;
    let due = ((us(exited) - (anchor + tick(b)) + 2_000) / 10_000).max(0);
    let allowed = if due > 40 { ((due - 40) & !1) / 2 } else { 0 };
    let lost = (b + 1..seen.len()).map(|n| (us(seen[n]) - anchor + 10_000).div_euclid(20_000) - i64::try_from(n).unwrap_or(i64::MAX)).min().unwrap_or(0);
    let (loop_max, skipped) = (m.counters.loop_delay.max_ms(), m.counters.mic_skipped.load(Ordering::Relaxed));
    println!(
        "STALL blocked {} ms, {due} ticks due at the wake, {allowed} pairs may be skipped, {lost} lost, anchor spread {spread} us, loop delay maximum {loop_max} ms, {skipped} ticks skipped; {window}",
        (exited - entered).as_millis()
    );
    assert!(
        lost <= allowed,
        "the audio due during the stall was skipped: the closure blocked the feeder for {} ms, {due} ticks were due at the wake, the rule skips at most {allowed} pairs, {lost} pairs were lost, anchor spread {spread} us; {window}",
        (exited - entered).as_millis()
    );
    assert!(
        loop_max >= 280,
        "the loop delay of the call did not see the stall: maximum {loop_max} ms after a block of {} ms, anchor spread {spread} us; {window}",
        (exited - entered).as_millis()
    );
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn the_counters_follow_the_traffic_within_the_poll_interval() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let c = &m.counters;
    let followed = wait_for(Duration::from_secs(3), || c.sent.load(Ordering::Relaxed) >= 100 && c.received.load(Ordering::Relaxed) >= 100).await;
    assert!(followed, "50 packets a second for 4 s, minus the 1 s poll lag: sent {}, received {}; {}", c.sent.load(Ordering::Relaxed), c.received.load(Ordering::Relaxed), host.report(7));
    let decoded = c.decoded_samples.load(Ordering::Relaxed);
    assert!(decoded >= 100 * 480, "the hub decoded {decoded} samples; {}", host.report(7));
    assert_eq!(c.undecoded.load(Ordering::Relaxed), 0);
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn the_selected_pair_the_codec_and_the_device_state_are_reported() {
    let (m, far, mut rx) = connected_call(false).await;
    let mut pair = None;
    for _ in 0..50 {
        pair = m.selected_pair().await;
        if pair.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(pair.is_some_and(|p| p.contains("udp")), "a selected pair over udp");
    assert!(wait_for(Duration::from_secs(5), || m.sending().is_some()).await, "the codec comes from the statistics within 5 s");
    assert_eq!(m.sending().as_deref(), Some("opus"));
    assert_eq!(m.platform_adm_refs(), Some(0));
    end(&m, &far, &mut rx).await;
    assert_eq!(m.platform_adm_refs(), None);
}

#[tokio::test]
async fn a_second_call_in_the_same_process_delivers_audio_both_ways() {
    for round in 1..=2 {
        let (m, far, mut rx) = connected_call(true).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(heard_melody(&pcm_of(&mut rx)) && heard_melody(&far.heard()), "round {round}");
        end(&m, &far, &mut rx).await;
        m.close().await;
    }
}

#[tokio::test]
async fn bad_input_is_an_error_never_a_panic_and_the_next_call_works() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let whole = whole_offer();
    let mut only_unknown = whole.replace("RTP/SAVP 109 102 9 0 8 101", "RTP/SAVP 109");
    only_unknown = only_unknown.replace("a=rtpmap:102 opus/48000/2\r\n", "").replace("a=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\n", "");
    assert!(only_unknown != whole, "the codecs were taken out of the whole offer");
    let cases = [
        ("garbage", "libwebrtc: offer without audio"),
        ("v=0\r\nm=audio 0 RTP/SAVP 0\r\n", "libwebrtc: offer without audio"),
        (only_unknown.as_str(), "libwebrtc: no codec this client speaks"),
        (sdp::fixtures::DESKTOP_OFFER, "libwebrtc: fingerprint incomplete"),
    ];
    let m = Media::new(Backend::Libwebrtc, vec![], tx.clone()).await.unwrap();
    for (n, (bad, label)) in cases.into_iter().enumerate() {
        let refused = m.accept_offer(bad).await.err().unwrap_or_else(|| panic!("case {n} is refused"));
        assert_eq!(text_of(&refused), label, "case {n}");
    }
    // none of them reached libwebrtc: the same peer answers a whole offer
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let offer = far.offer(true).await;
    let answer = m.accept_offer(&offer).await.expect("a whole offer is answered after the refusals");
    far.apply_answer(&answer).await;
    m.close().await;
    far.close().await;
    let (m, far, mut rx) = connected_call(false).await;
    assert_eq!(m.state(), LinkState::Connected);
    end(&m, &far, &mut rx).await;
}

/// The packets the one audio stream gained from the earliest read that saw it started to the last read. Reads before that
/// one may be missing; from there every read must be present, of the same stream and not below the one before, else `None`.
fn new_packets(reads: &[(u128, u128, Option<InboundAudio>)]) -> Option<u64> {
    let start = reads.iter().position(|(_, _, r)| r.as_ref().is_some_and(|r| r.packets > 0))?;
    let first = reads[start].2.as_ref()?;
    let mut before = first.packets;
    for (_, _, read) in &reads[start + 1..] {
        let read = read.as_ref()?;
        if read.stream != first.stream || read.packets < before {
            return None;
        }
        before = read.packets;
    }
    (start + 1 < reads.len()).then(|| before - first.packets)
}

async fn read_audio(far: &FarEnd, dropped: Instant, deadline: Instant) -> (u128, u128, Option<InboundAudio>) {
    let start = Instant::now();
    let row = if start < deadline {
        tokio::time::timeout_at(deadline, far.inbound_audio()).await.ok().flatten()
    } else {
        None
    };
    let end = Instant::now();
    (start.duration_since(dropped).as_micros(), end.duration_since(dropped).as_micros(), row.filter(|_| end <= deadline))
}

/// The lines of a dialect SDP that name the transport: ICE credentials, fingerprint and DTLS role.
fn transport_of(ngc: &str) -> Vec<&str> {
    ngc.split("\r\n").filter(|l| l.starts_with("a=ice-ufrag:") || l.starts_with("a=ice-pwd:") || l.starts_with("a=fingerprint:") || l.starts_with("a=setup:")).collect()
}

/// A call as `connected_call` builds it, with or without the video line in the first offer, and the answer the hub gave.
async fn established(video: bool) -> (Media, FarEnd, mpsc::UnboundedReceiver<Vec<i16>>, String) {
    let (tx, rx) = mpsc::unbounded_channel();
    let m = Media::new(Backend::Libwebrtc, vec![], tx).await.expect("a libwebrtc peer");
    let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
    let answer = m.accept_offer(&far.offer(video).await).await.unwrap_or_else(|e| panic!("the offer is answered: {}", text_of(&e)));
    far.apply_answer(&answer).await;
    m.start_sending(melody_microphone());
    assert!(wait_for(Duration::from_secs(10), || m.state() == LinkState::Connected).await, "connected within 10 s");
    (m, far, rx, answer)
}

/// The answer to a re-offer; a refusal fails the test with its fixed label, never with the offer.
async fn reanswer(m: &Media, offer: &str) -> Reanswer {
    m.reoffer(offer).await.unwrap_or_else(|e| panic!("the re-offer is answered: {}", text_of(&e)))
}

/// Three seconds after a negotiation: the far end receives at least 50 packets and hears the melody, and the hub hears the far end.
async fn audio_both_ways(far: &FarEnd, rx: &mut mpsc::UnboundedReceiver<Vec<i16>>, phase: &str, host: &HostWatch) {
    let _ = pcm_of(rx);
    let (before, mark) = (far.received_packets().await, far.heard().len());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let arrived = far.received_packets().await - before;
    assert!(arrived >= 50, "{phase}: packets reach the far end, {arrived} in 3 s; {}", host.report(3));
    assert!(heard_melody(&far.heard()[mark..]), "{phase}: the far end hears the melody of the hub");
    assert!(heard_melody(&pcm_of(rx)), "{phase}: the hub hears the melody of the far end");
}

/// The mute across a negotiation: the flag survived, the far end plays at least 48 000 samples of silence in 2 s while at
/// least 80 packets keep coming, and the unmute brings the melody back within 3 s.
async fn muted_then_unmuted(m: &Media, far: &FarEnd, phase: &str, host: &HostWatch) {
    assert!(m.muted.load(Ordering::Relaxed), "{phase}: the mute survived");
    let (mark, packets) = (far.heard().len(), far.received_packets().await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let heard = far.heard();
    let quiet = &heard[mark..];
    assert!(quiet.len() >= 48_000, "{phase}: the far end plays samples while the hub is muted, saw {}; {}", quiet.len(), host.report(2));
    assert!(peak(quiet) < 50, "{phase}: still silent");
    let arrived = far.received_packets().await - packets;
    assert!(arrived >= 80, "{phase}: packets keep coming while muted, {arrived} in 2 s; {}", host.report(2));
    m.muted.store(false, Ordering::Relaxed);
    let mark = far.heard().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(heard_melody(&far.heard()[mark..]), "{phase}: the melody is back after the unmute");
}

#[tokio::test]
async fn a_hold_is_answered_inactive_and_reported_as_a_hold() {
    let (m, mut far, mut rx) = connected_call(true).await;
    let answer = reanswer(&m, &far.reoffer("inactive", false).await).await;
    assert_eq!((answer.hold, answer.sending), (Hold::Remote, false));
    assert!(answer.ngc.split("m=video").next().unwrap().contains("a=inactive\r\n"), "the audio line of the answer is inactive");
    far.apply_answer(&answer.ngc).await;
    assert_eq!(m.state(), LinkState::Connected);
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn a_resume_after_a_hold_restarts_the_sender_and_keeps_the_mute() {
    let host = HostWatch::start();
    let (m, mut far, mut rx) = connected_call(true).await;
    m.muted.store(true, Ordering::Relaxed);
    let held = reanswer(&m, &far.reoffer("inactive", false).await).await;
    assert_eq!((held.hold, held.sending), (Hold::Remote, false));
    far.apply_answer(&held.ngc).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at_hold = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let during = far.received_packets().await - at_hold;
    assert!(during <= 2, "no RTP while held, {during} in 1 s; {}", host.report(1));
    let resumed = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
    assert_eq!((resumed.hold, resumed.sending), (Hold::Active, true));
    far.apply_answer(&resumed.ngc).await;
    let before = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let arrived = far.received_packets().await - before;
    assert!(arrived >= 50, "the sender restarted ({RESTART_METHOD}), {arrived} in 3 s; {}", host.report(3));
    muted_then_unmuted(&m, &far, "after the hold", &host).await;
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn a_far_end_that_only_sends_then_sends_and_receives_restarts_the_sender() {
    let host = HostWatch::start();
    let (m, mut far, mut rx) = connected_call(true).await;
    m.muted.store(true, Ordering::Relaxed);
    let receive_only = reanswer(&m, &far.reoffer("sendonly", false).await).await;
    assert_eq!((receive_only.hold, receive_only.sending), (Hold::Active, false), "a sendonly offer is not a hold, and the local side may not send");
    assert!(receive_only.ngc.split("m=video").next().unwrap().contains("a=recvonly\r\n"), "the audio line of the answer is recvonly");
    far.apply_answer(&receive_only.ngc).await;
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let during = far.received_packets().await - at;
    assert!(during <= 2, "no RTP while the local side is receive-only, {during} in 1 s; {}", host.report(1));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let inbound = pcm_of(&mut rx);
    assert!(inbound.len() >= 48_000 * 2 && heard_melody(&inbound), "the far end is still heard while the local side is receive-only, {} samples; {}", inbound.len(), host.report(3));
    let resumed = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
    assert_eq!((resumed.hold, resumed.sending), (Hold::Active, true));
    far.apply_answer(&resumed.ngc).await;
    let before = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let arrived = far.received_packets().await - before;
    assert!(arrived >= 50, "the sender restarted from receive-only ({RESTART_METHOD}), {arrived} in 3 s; {}", host.report(3));
    muted_then_unmuted(&m, &far, "after the receive-only phase", &host).await;
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn video_the_far_end_adds_is_declined_and_the_audio_goes_on() {
    let (m, mut far, mut rx, _) = established(false).await;
    let offer = far.reoffer("sendrecv", true).await;
    assert!(offer.contains("a=mid:video_1"), "the re-offer adds the video line");
    let answer = reanswer(&m, &offer).await;
    assert_eq!((answer.hold, answer.sending), (Hold::Active, true));
    assert!(sdp::declines_every_other_line(&offer, &answer.ngc));
    assert!(answer.ngc.contains("a=mid:audio_0") && answer.ngc.contains("a=mid:video_1") && answer.ngc.contains("a=group:BUNDLE audio_0"));
    far.apply_answer(&answer.ngc).await;
    let mark = far.heard().len();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(heard_melody(&far.heard()[mark..]), "audio still reaches the far end");
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn an_offer_the_dialect_layer_refuses_never_reaches_libwebrtc_and_the_call_goes_on() {
    let host = HostWatch::start();
    let (m, mut far, mut rx, first) = established(true).await;
    let refusals = [("v=0\r\nm=audio 0 RTP/SAVP 0\r\n", "libwebrtc: offer without audio"), (sdp::fixtures::DESKTOP_OFFER, "libwebrtc: fingerprint incomplete")];
    for (n, (bad, label)) in refusals.into_iter().enumerate() {
        let refused = m.reoffer(bad).await.err().unwrap_or_else(|| panic!("case {n} is refused"));
        assert_eq!(text_of(&refused), label, "case {n}");
    }
    assert_eq!(m.state(), LinkState::Connected);
    let before = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let arrived = far.received_packets().await - before;
    assert!(arrived >= 50, "packets reach the far end after the refusals, {arrived} in 2 s; {}", host.report(2));
    let next = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
    assert!(transport_of(&next.ngc) == transport_of(&first), "a valid re-offer is still answered on the transport of the first answer");
    far.apply_answer(&next.ngc).await;
    audio_both_ways(&far, &mut rx, "after the refusals", &host).await;
    end(&m, &far, &mut rx).await;
}

#[tokio::test]
async fn an_offer_libwebrtc_refuses_before_it_is_applied_leaves_the_connected_peer_answering() {
    let host = HostWatch::start();
    assert!(!NATIVE_ERRORS.is_empty(), "Task 1 pinned at least one native error input");
    for name in NATIVE_ERRORS {
        let (m, mut far, mut rx, first) = established(true).await;
        let bad = error_vector(name, &far.reoffer_standard("sendrecv").await);
        let refused = m.reoffer_standard(&bad).await.err().unwrap_or_else(|| panic!("{name} is refused"));
        let label = text_of(&refused);
        assert!(label.starts_with("libwebrtc: set remote "), "{name}: refused when the remote description is set, not applied and not rolled back: {label}");
        assert_eq!(m.state(), LinkState::Connected, "{name}");
        let before = far.received_packets().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let arrived = far.received_packets().await - before;
        assert!(arrived >= 50, "{name}: media flows after the refusal, {arrived} in 2 s; {}", host.report(2));
        let next = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
        assert!(transport_of(&next.ngc) == transport_of(&first), "{name}: the next re-offer is answered on the transport of the first answer");
        far.apply_answer(&next.ngc).await;
        end(&m, &far, &mut rx).await;
    }
}

/// A refusal while the link reads `Disconnected`, on a peer that was connected and settled. This is not an outage: the
/// transport stays up, no packet is lost and no native event fires. Only what the hub reads of the link is set before the
/// refusal and restored after it, to show that a peer that was connected is not discarded for what the link reads at the
/// moment of a refusal that left it as it was.
#[tokio::test]
async fn a_refusal_while_the_link_reads_disconnected_does_not_discard_a_peer_that_was_connected() {
    let host = HostWatch::start();
    let (m, mut far, mut rx, first) = established(true).await;
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    audio_both_ways(&far, &mut rx, "before the refusal", &host).await;
    assert_eq!(m.state(), LinkState::Connected, "setup: the peer was connected and settled");
    assert!(!lk.shared.discarded.load(Ordering::SeqCst), "setup: nothing is discarded before the refusal");
    assert!(NATIVE_ERRORS.contains(&"mid-changed"), "setup: mid-changed is a vector the gate recorded as refused by libwebrtc");
    let bad = error_vector("mid-changed", &far.reoffer_standard("sendrecv").await);
    *locked(&lk.shared.state) = LinkState::Disconnected;
    let refused = m.reoffer_standard(&bad).await.err().unwrap_or_else(|| panic!("mid-changed is refused"));
    let (label, read, discarded) = (text_of(&refused), m.state(), lk.shared.discarded.load(Ordering::SeqCst));
    *locked(&lk.shared.state) = LinkState::Connected;
    let restored = m.state();
    assert_eq!(label, "libwebrtc: set remote internal", "setup: refused by libwebrtc at the remote description, with the kind the gate recorded for mid-changed");
    assert_eq!(read, LinkState::Disconnected, "setup: the link read Disconnected through the refusal");
    assert_eq!(restored, LinkState::Connected, "setup: the restored state reads back before the discard is judged");
    assert!(!discarded, "a peer that was connected is not discarded by a refusal while the link reads Disconnected");
    let next = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
    assert_eq!((next.hold, next.sending), (Hold::Active, true));
    assert!(transport_of(&next.ngc) == transport_of(&first), "the ICE credentials, the fingerprint and the DTLS role are those of the first answer");
    assert!(next.ngc.contains("a=setup:passive"), "the role of the first answer");
    far.apply_answer(&next.ngc).await;
    audio_both_ways(&far, &mut rx, "after the refusal", &host).await;
    end(&m, &far, &mut rx).await;
}

/// A negotiation step that sets `standard` as the remote offer and stops there: the controlled abort between the remote
/// description and the answer of a connected peer. No native failure was provoked to reach that boundary.
async fn abort_after_remote(step: Step, standard: String) -> Result<(), String> {
    let remote = parse(&standard, SdpType::Offer, "set remote")?;
    step.pc.set_remote_description(remote).await.map_err(|e| native("set remote", e))?;
    step.reached.store(REMOTE_SET, Ordering::SeqCst);
    Err("controlled abort".to_owned())
}

#[tokio::test]
async fn an_offer_abandoned_after_it_was_applied_is_rolled_back_and_the_next_one_is_answered_on_the_same_peer() {
    let host = HostWatch::start();
    let (m, mut far, mut rx, first) = established(true).await;
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let offer = far.reoffer("sendrecv", false).await;
    let standard = sdp::from_ngc_offer_at(&offer, next_version(&lk.negotiation).await).expect("a dialect offer with audio").sdp;
    let aborted = lk.negotiate(move |step| Box::pin(abort_after_remote(step, standard))).await;
    assert_eq!(text_of(&aborted.err().unwrap_or_else(|| panic!("the abort fails the step"))), "libwebrtc: controlled abort");
    assert_eq!(m.state(), LinkState::Connected);
    assert!(!lk.shared.discarded.load(Ordering::SeqCst), "a connected peer whose remote offer was applied is rolled back, not discarded");
    let pc = lk.pc().expect("the peer connection");
    assert!(pc.create_answer(AnswerOptions::default()).await.is_err(), "the rollback left no remote offer to answer");
    let next = reanswer(&m, &far.reoffer("sendrecv", false).await).await;
    assert_eq!((next.hold, next.sending), (Hold::Active, true));
    assert!(transport_of(&next.ngc) == transport_of(&first), "the ICE credentials, the fingerprint and the DTLS role are those of the first answer");
    assert!(next.ngc.contains("a=setup:passive"), "the role of the first answer");
    far.apply_answer(&next.ngc).await;
    assert_eq!(m.state(), LinkState::Connected);
    audio_both_ways(&far, &mut rx, "after the rollback", &host).await;
    end(&m, &far, &mut rx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_negotiation_entering_a_peer_that_is_closing_leaves_no_task_behind() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let m = Arc::new(Media::new(Backend::Libwebrtc, vec![], tx).await.expect("a libwebrtc peer"));
    let Inner::Lk(lk) = &m.inner else { panic!("setup: the libwebrtc backend") };
    // Install the blocker before entering `negotiate`. Close drains the set, then aborts and awaits the blocker.
    let (started_tx, started) = oneshot::channel();
    let (open, opened) = std::sync::mpsc::channel::<()>();
    let (blocker_tx, blocker) = oneshot::channel();
    locked(&lk.tasks).push(tokio::spawn(async move {
        started_tx.send(()).expect("setup: blocker entry received");
        blocker_tx.send(opened.recv_timeout(Duration::from_secs(20)).is_ok()).expect("setup: blocker outcome received");
    }));
    tokio::time::timeout(Duration::from_secs(5), started).await.expect("setup: blocker entry timed out").expect("setup: blocker entered");

    // `run` executes after the closed check and before registration. Its future does no native work.
    let (entered_tx, entered) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (released_tx, callback) = oneshot::channel();
    let mut entering = tokio::spawn({
        let m = m.clone();
        async move {
            let Inner::Lk(lk) = &m.inner else { panic!("setup: the libwebrtc backend") };
            lk.negotiate(move |_step| {
                entered_tx.send(()).expect("setup: negotiation entry received");
                released_tx.send(released.recv_timeout(Duration::from_secs(20)).is_ok()).expect("setup: callback outcome received");
                Box::pin(async { Ok::<(), String>(()) })
            })
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered).await.expect("setup: callback entry timed out").expect("setup: callback entered");
    let mut closing = tokio::spawn({
        let m = m.clone();
        async move { m.close().await }
    });
    let drained = wait_for(Duration::from_secs(5), || lk.tasks.try_lock().is_ok_and(|tasks| tasks.is_empty())).await;
    let closing_before_release = !closing.is_finished();
    let released_in_time = release.send(()).is_ok();
    let settled = wait_for(Duration::from_secs(3), || entering.is_finished() || lk.tasks.try_lock().is_ok_and(|tasks| !tasks.is_empty())).await;
    let opened_in_time = open.send(()).is_ok();
    let (closed, negotiated) = tokio::join!(join_overlap(&mut closing), join_overlap(&mut entering));

    let escaped: Vec<_> = locked(&lk.tasks).drain(..).collect();
    let registered = escaped.len();
    for task in &escaped {
        task.abort();
    }
    for mut task in escaped {
        assert!(join_overlap(&mut task).await.is_ok_and(|joined| joined.is_ok() || joined.is_err_and(|e| e.is_cancelled())),
            "race: escaped work did not finish or cancel cleanly");
    }
    assert!(released_in_time && opened_in_time, "setup: both releases arrived before their deadlines");
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), callback).await, Ok(Ok(true))), "setup: callback witnessed its release");
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), blocker).await, Ok(Ok(true))), "setup: blocker witnessed its release");
    assert!(drained && closing_before_release, "setup: close drained the set and was still in flight before callback release");
    assert!(settled, "setup: observed task registration or negotiation completion before blocker release");
    assert!(closed.is_ok_and(|joined| joined.is_ok()), "race: close did not finish cleanly");
    assert!(negotiated.is_ok_and(|joined| joined.is_ok_and(|result| result.is_ok() || result.is_err_and(|e| text_of(&e) == "libwebrtc: closed"))),
        "race: negotiation did not finish cleanly");
    assert_eq!(m.state(), LinkState::Closed, "race: the close ended");
    assert!(locked(&lk.native).is_none(), "race: the close released the native peer");
    assert!(registered == 0, "race: {registered} task(s) registered after the close took the task set (drained {drained}, settled {settled})");
}

/// A timed-out task is aborted and reaped before returning a timeout to the test.
async fn join_overlap<T>(task: &mut JoinHandle<T>) -> Result<Result<T, tokio::task::JoinError>, tokio::time::error::Elapsed> {
    let done = tokio::time::timeout(Duration::from_secs(15), &mut *task).await;
    if done.is_err() {
        task.abort();
        assert!(tokio::time::timeout(Duration::from_secs(5), task).await.is_ok(), "race: a timed-out task did not end after abort");
    }
    done
}

#[tokio::test]
async fn a_dropped_speaker_receiver_ends_the_sink_without_ending_the_call() {
    let host = HostWatch::start();
    let (m, far, rx) = connected_call(true).await;
    drop(rx);
    let dropped = Instant::now();
    let deadline = dropped + Duration::from_secs(3);
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    let pcm_mark = far.heard().len();
    // fixed checkpoints, every read made after the drop: a read that finds no stream is no baseline, one that fails or runs late proves nothing
    let mut reads = Vec::with_capacity(7);
    reads.push(read_audio(&far, dropped, deadline).await);
    for ms in [100, 200, 300] {
        tokio::time::sleep_until(dropped + Duration::from_millis(ms)).await;
        reads.push(read_audio(&far, dropped, deadline).await);
    }
    tokio::time::sleep_until(dropped + Duration::from_secs(1)).await;
    let decoded = m.counters.decoded_samples.load(Ordering::Relaxed);
    reads.push(read_audio(&far, dropped, deadline).await);
    tokio::time::sleep_until(dropped + Duration::from_millis(2700)).await;
    // a sink that has already finished is taken out of its slot and awaited, which returns at once with how it ended; one still running is left alone
    let finished = {
        let mut slot = locked(&lk.shared.sink);
        if slot.as_ref().is_some_and(|sink| sink.task.is_finished()) { slot.take() } else { None }
    };
    let sink_returned = match finished {
        Some(sink) => Some(sink.task.await.is_ok()),
        None => None,
    };
    let decoded_mid = m.counters.decoded_samples.load(Ordering::Relaxed);
    reads.push(read_audio(&far, dropped, deadline).await);
    let heard = far.heard();
    let in_time = Instant::now() <= deadline;
    let fresh = heard.get(pcm_mark..).unwrap_or_default();
    tokio::time::sleep_until(dropped + Duration::from_millis(2850)).await;
    reads.push(read_audio(&far, dropped, deadline).await);
    let (fresh_len, melody) = (fresh.len(), heard_melody(fresh));
    tokio::time::sleep_until(deadline).await;
    let (state, decoded_final) = (m.state(), m.counters.decoded_samples.load(Ordering::Relaxed));
    let window_end = std::time::Instant::now();
    let at_2700 = new_packets(&reads[..6]);
    let at_2850 = new_packets(&reads);
    m.close().await;
    far.close().await;
    assert_eq!(sink_returned, Some(true), "the sink task finished on its own before the closing read");
    assert!(decoded > 0 && decoded_mid == decoded && decoded_final == decoded, "the sink delivered, then nothing once the speaker is gone: {decoded}, {decoded_mid}, {decoded_final}; {}", host.report_at(window_end, 3));
    assert_eq!(state, LinkState::Connected);
    assert!(fresh_len >= 48_000 && melody, "the far end hears the hub after the drop: {fresh_len} new samples, melody {melody}; {}", host.report_at(window_end, 3));
    assert!(in_time, "the closing read and the new samples were in by the three seconds; {}", host.report_at(window_end, 3));
    if !at_2700.is_some_and(|n| n >= 100) && !at_2850.is_some_and(|n| n >= 100) {
        let baseline = reads.iter().position(|(_, _, row)| row.as_ref().is_some_and(|r| r.packets > 0));
        let counts: Vec<_> = reads.iter().map(|(start, end, row)| (*start, *end, row.as_ref().map(|r| r.packets))).collect();
        panic!("insufficient evidence of 100 new packets by 3 s: baseline index {baseline:?}, deltas {at_2700:?}/{at_2850:?}, checkpoints (request us, completion us, packets) {counts:?}; {}", host.report_at(window_end, 3));
    }
}

/// 100 ms of PCM at 48 kHz: the window `voices` classifies.
const WINDOW: usize = 4_800;

/// Closes the hub and every far end within bounds, then observes that the sink of the hub delivers nothing more. The far
/// ends were observed by the test before this: closing them here is cleanup, never the evidence of a close.
async fn end_all(m: &Media, ends: &[&FarEnd], rx: &mut mpsc::UnboundedReceiver<Vec<i16>>) {
    tokio::time::timeout(Duration::from_secs(15), m.close()).await.expect("the hub closes within 15 s");
    for far in ends {
        tokio::time::timeout(Duration::from_secs(10), far.close()).await.expect("a far end closes within 10 s");
    }
    assert_eq!(m.state(), LinkState::Closed);
    let _ = pcm_of(rx);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(pcm_of(rx).is_empty(), "the sink delivers nothing after the close");
}

/// The packets sent and received so far, as the hub counts them.
fn readings(m: &Media) -> (u64, u64) {
    (m.counters.sent.load(Ordering::Relaxed), m.counters.received.load(Ordering::Relaxed))
}

/// The counters of the hub next to the packets of the active far end: what it received from the hub and what it sent to it.
/// `at` is stamped in the same step as the counters, with no await between, so on the one thread of the test the stamps
/// give the real order of the reads.
struct Reading {
    at: Instant,
    sent: u64,
    received: u64,
    arrived: u64,
    left: u64,
}

async fn reading(m: &Media, far: &FarEnd) -> Reading {
    let at = Instant::now();
    let (sent, received) = readings(m);
    Reading { at, sent, received, arrived: far.received_packets().await, left: far.sent_packets().await }
}

/// What the speaker carried in a window the test drained at its start: at least `min` samples, at least half of the
/// 100 ms windows of the wanted voice (the tone of the mixer, or the melody of the old far end) and at most a twentieth of
/// the other. The counts are printed, nothing else of the PCM.
fn speaker_carries(label: &str, pcm: &[i16], min: usize, mixer: bool, host: &HostWatch, secs: u64, end: Option<std::time::Instant>) {
    speaker_window(label, pcm, Some(min), mixer, false, &|| host_line(host, secs, end));
}

/// What the speaker carried in a window the test drained at its start, with no amount asked: the two identity clauses of
/// `speaker_carries` and at least one 100 ms window of the wanted voice.
fn speaker_plays(label: &str, pcm: &[i16], mixer: bool, host: &HostWatch, secs: u64, end: Option<std::time::Instant>) {
    speaker_window(label, pcm, None, mixer, true, &|| host_line(host, secs, end));
}

/// The checks of `speaker_carries` and `speaker_plays` on one window of the speaker: the amount when `min` is given, the two
/// identity clauses, and at least one window of the wanted voice when `present` is set. `host` is the host report a failure
/// carries.
fn speaker_window(label: &str, pcm: &[i16], min: Option<usize>, mixer: bool, present: bool, host: &dyn Fn() -> String) {
    let (melody, tone) = voices(pcm);
    println!("SPEAKER {label}: {} samples, {melody} melody windows, {tone} tone windows", pcm.len());
    let (wanted, other, name, rival) = if mixer { (tone, melody, "mixer", "old far end") } else { (melody, tone, "old far end", "mixer") };
    let windows = pcm.len() / WINDOW;
    if let Some(min) = min {
        assert!(pcm.len() >= min, "{label}: the speaker carried {} samples, wanted {min}; {}", pcm.len(), host());
    }
    assert!(wanted * 2 >= windows, "{label}: {wanted} of {windows} windows carry the {name}; {}", host());
    assert!(other * 20 <= windows, "{label}: {other} of {windows} windows carry the {rival}; {}", host());
    assert!(!present || wanted >= 1, "{label}: no window carries the {name}; {}", host());
}

/// The host report of a window of `secs` s: ending at `end` when it is known, else now.
fn host_line(host: &HostWatch, secs: u64, end: Option<std::time::Instant>) -> String {
    end.map_or_else(|| host.report(secs), |end| host.report_at(end, secs))
}

/// What a peer connection took in between two statistics reads: its samples, and its packets when `packets` is asked. Both
/// reads must show the same inbound row, and the growth must reach `samples`.
fn library_took(label: &str, from: &AudioCount, to: &AudioCount, samples: u64, packets: Option<u64>, host: &HostWatch, secs: u64) {
    assert!(from.stream == to.stream, "{label}: the inbound row changed between the reads, {from:?} then {to:?}");
    let (ds, dp) = (to.samples.saturating_sub(from.samples), to.packets.saturating_sub(from.packets));
    assert!(ds >= samples, "{label}: the library received {ds} samples, wanted {samples}, {from:?} then {to:?}; {}", host.report(secs));
    assert!(dp >= packets.unwrap_or(0), "{label}: the library received {dp} packets, wanted {packets:?}, {from:?} then {to:?}; {}", host.report(secs));
}

#[tokio::test]
async fn an_escalation_offer_is_answered_on_a_second_peer_while_the_first_keeps_the_call() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    let next = escalate(&m, &mut mixer).await.ngc;
    assert!(!transport_of(&next).is_empty() && transport_of(&next) != transport_of(far.answered()), "the next peer answers on a transport of its own");
    assert!(next_connected(&m).await, "the next peer connects within 10 s");
    let (mark, packets) = (far.heard().len(), far.received_packets().await);
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let heard = far.heard();
    assert!(heard.len() - mark >= 48_000 * 2 && heard_melody(&heard[mark..]), "the old far end hears the hub during the overlap, {} samples; {}", heard.len() - mark, host.report(3));
    let arrived = far.received_packets().await - packets;
    assert!(arrived >= 100, "the old far end keeps receiving the hub during the overlap, {arrived} packets in 3 s; {}", host.report(3));
    speaker_carries("overlap", &pcm_of(&mut rx), 48_000 * 2, false, &host, 3, None);
    let offer = mixer.reoffer("sendrecv", true).await;
    let same = m.reoffer_next(&offer).await.unwrap_or_else(|e| panic!("a same-peer offer during the overlap is answered on the next peer: {}", text_of(&e)));
    assert_eq!((same.hold, same.sending), (Hold::Active, true));
    assert!(transport_of(&same.ngc) == transport_of(&next), "the answer is the one of the next peer, on its transport");
    mixer.apply_answer(&same.ngc).await;
    assert_eq!((m.state(), m.next_state()), (LinkState::Connected, Some(LinkState::Connected)));
    let (before, mark) = (mixer.received_packets().await, far.heard().len());
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let arrived = mixer.received_packets().await - before;
    assert!(arrived >= 50, "the next peer receives the hub after its re-offer, {arrived} packets in 3 s; {}", host.report(3));
    let heard = far.heard();
    assert!(heard.len() - mark >= 48_000 * 2 && heard_melody(&heard[mark..]), "the old far end still hears the hub after the re-offer, {} samples; {}", heard.len() - mark, host.report(3));
    speaker_carries("after the re-offer", &pcm_of(&mut rx), 48_000 * 2, false, &host, 3, None);
    assert!(m.supports_renegotiation(), "the native backend takes a renegotiation once the same-peer and next-peer operations exist");
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

#[tokio::test]
async fn promoting_moves_the_sink_and_never_lowers_the_counters_beyond_the_poll_interval() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut mixer).await;
    assert!(next_connected(&m).await, "the next peer connects within 10 s");
    assert!(wait_for(Duration::from_secs(10), || readings(&m).0 >= 50 && readings(&m).1 >= 50).await, "both counters read positive before the swap");
    assert!(far.receives(10).await, "the old far end has received a packet before the swap; {}", host.report(10));
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(2)).await;
    speaker_carries("before the swap", &pcm_of(&mut rx), 48_000, false, &host, 2, None);
    // each sample is stamped in the step that reads it, with no await between, so the stamps give the real order of the reads
    let mut series: Vec<(Instant, u64, u64)> = vec![];
    let sampler = async {
        for _ in 0..30 {
            let at = Instant::now();
            let (sent, received) = readings(&m);
            series.push((at, sent, received));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // from the moment the swap returns: the speaker drained, the old far end watched against 5 s, a first counter reading 2 s
    // after the swap (a poll has seen the new statistics source by then), the speaker and the mixer at 4 s, and a second
    // counter reading 3 s after the first
    let swap = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        m.promote().await.unwrap_or_else(|e| panic!("the next peer is promoted: {}", text_of(&e)));
        let promoted = Instant::now();
        let _ = pcm_of(&mut rx);
        let mark = mixer.heard().len();
        let window = async {
            tokio::time::sleep_until(promoted + Duration::from_secs(2)).await;
            let first = reading(&m, &mixer).await;
            tokio::time::sleep_until(promoted + Duration::from_secs(4)).await;
            let carried = (pcm_of(&mut rx), mixer.heard().get(mark..).unwrap_or_default().to_vec());
            tokio::time::sleep_until(first.at + Duration::from_secs(3)).await;
            (first, carried, reading(&m, &mixer).await)
        };
        let watched = [&far];
        let ((), (a, carried, b)) = tokio::join!(gone_by_five("the old far end after the swap", promoted, &watched, Some(&host)), window);
        (promoted, a, carried, b)
    };
    let ((), (promoted, a, (pcm, heard), b)) = tokio::join!(sampler, swap);
    let window_end = std_instant(b.at);
    let counts: Vec<(u64, u64)> = series.iter().map(|&(_, sent, received)| (sent, received)).collect();
    let (first, last) = (counts[0], counts[counts.len() - 1]);
    println!("COUNTERS series: {} samples, sent {}..{}, received {}..{}", counts.len(), first.0, last.0, first.1, last.1);
    assert!(counts.len() == 30 && first.0 >= 50 && first.1 >= 50, "the series has 30 samples and starts from positive readings: {} samples, sent {}, received {}; {}", counts.len(), first.0, first.1, host.report(8));
    let (before_swap, after_swap) = (series.iter().filter(|s| s.0 < promoted).count(), series.iter().filter(|s| s.0 > promoted).count());
    assert!(before_swap >= 5 && after_swap >= 5, "the series runs through the swap: {before_swap} samples before it, {after_swap} after; {}", host.report(8));
    assert!(counts.windows(2).all(|w| w[1].0 >= w[0].0 && w[1].1 >= w[0].1), "counters never decrease in the series: {counts:?}");
    assert!(last.0 - first.0 >= 80 && last.1 - first.1 >= 80, "the counters advance across the swap: sent +{}, received +{}; {}", last.0 - first.0, last.1 - first.1, host.report(8));
    assert!(a.at.duration_since(promoted) >= Duration::from_secs(2) && b.at.duration_since(a.at) >= Duration::from_secs(3), "the two readings are 2 s after the swap and 3 s apart: {:?} after the swap, {:?} apart; {}", a.at.duration_since(promoted), b.at.duration_since(a.at), host.report(5));
    // every pair of reads is compared in the order the stamps give it, whichever tick or reading came late; equal stamps compare nothing
    for (name, r) in [("first", &a), ("second", &b)] {
        let in_order = series.iter().all(|&(at, sent, received)| {
            if at < r.at {
                sent <= r.sent && received <= r.received
            } else if at > r.at {
                sent >= r.sent && received >= r.received
            } else {
                true
            }
        });
        assert!(in_order, "the {name} reading after the swap is not below the series samples before it nor above those after it: sent {}, received {}", r.sent, r.received);
    }
    assert!(b.sent >= a.sent && b.received >= a.received, "the second reading is not below the first");
    assert_eq!(m.next_state(), None);
    speaker_carries("four seconds after the swap", &pcm, 48_000 * 3, true, &host, 5, Some(window_end));
    assert!(heard.len() >= 48_000 * 3 && heard_melody(&heard), "the mixer hears the hub after the swap, {} samples; {}", heard.len(), host.report_at(window_end, 5));
    // a counter reading lags the traffic by up to one poll of 1 s, about 50 packets: the delta of each counter over the 3 s
    // between the two readings stays within 60 of what the far end of the active peer actually saw or sent, and a counter
    // that kept adding the packets of both peers would be 150 further
    let (ds, dr, da, dl) = (b.sent - a.sent, b.received - a.received, b.arrived - a.arrived, b.left - a.left);
    println!("COUNTERS after the swap over {} ms: sent +{ds} against {da} arrived at the mixer, received +{dr} against {dl} left the mixer", b.at.duration_since(a.at).as_millis());
    assert!(da >= 120 && dl >= 120, "the mixer exchanged packets with the hub: {da} arrived, {dl} left; {}", host.report(3));
    assert!(ds >= 80 && ds.abs_diff(da) <= 60, "the sent counter follows the traffic to the mixer: +{ds} against {da}; {}", host.report(3));
    assert!(dr >= 80 && dr.abs_diff(dl) <= 60, "the received counter follows the traffic from the mixer: +{dr} against {dl}; {}", host.report(3));
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

#[tokio::test]
async fn promoting_reads_the_next_peer_so_that_its_baseline_is_current_at_the_swap() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut mixer).await;
    assert!(next_connected(&m).await, "the next peer connects within 10 s");
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    let next = match &*locked(&lk.next) {
        Next::Ready { peer, .. } => peer.clone(),
        _ => panic!("the next peer answered"),
    };
    assert!(wait_for(Duration::from_secs(10), || locked(&next.shared.seen).sent >= 50).await, "the next peer carries packets; {}", host.report(3));
    // right after a poll of the next peer its following poll is about a second away; the baseline then goes back to zero,
    // so that only a read by the promotion can make it current before the swap
    let polled = locked(&next.shared.seen).sent;
    assert!(wait_for(Duration::from_secs(3), || locked(&next.shared.seen).sent != polled).await, "the next peer is polled");
    *locked(&next.shared.seen) = Totals::default();
    m.promote().await.unwrap_or_else(|e| panic!("the next peer is promoted: {}", text_of(&e)));
    let seen = locked(&next.shared.seen).sent;
    let pc = next.pc().expect("the promoted peer has its connection");
    let now = tokio::time::timeout(Duration::from_secs(2), pc.get_stats()).await.expect("the statistics are read within 2 s").map(|s| totals(&s).sent).unwrap_or_else(|e| panic!("get_stats: {:?}", e.error_type));
    println!("BASELINE at the swap: {seen} of {now} sent");
    assert!(now.saturating_sub(seen) <= 25, "the promotion left the baseline of the next peer behind: {seen} of {now}; {}", host.report(3));
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

#[tokio::test]
async fn a_release_that_is_cancelled_still_detaches_and_closes_the_peer() {
    use futures_util::FutureExt;
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut mixer).await;
    assert!(next_connected(&m).await, "the next peer connects within 10 s");
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    let peer = match &*locked(&lk.next) {
        Next::Ready { peer, .. } => peer.clone(),
        _ => panic!("the next peer answered"),
    };
    assert!(wait_for(Duration::from_secs(10), || locked(&peer.shared.sink).is_some()).await, "the next peer has a live sink; {}", host.report(10));
    // the first poll ends the sink and waits for its task, so the release is cancelled while it is pending
    assert!(Held(Some(peer.clone())).release().now_or_never().is_none(), "the release waits for the sink task");
    assert!(locked(&peer.native).is_none(), "the cancelled release left the native objects of the peer to the drop");
    assert_eq!(*locked(&peer.shared.state), LinkState::Closed);
    *locked(&lk.next) = Next::Empty;
    drop(peer);
    mixer.close().await;
    end_all(&m, &[&far], &mut rx).await;
}

#[tokio::test]
async fn a_hold_after_the_swap_is_answered_on_the_promoted_peer() {
    let host = HostWatch::start();
    let (m, far, mut mixer, mut rx) = promoted_call(false).await;
    let promoted = mixer.answered().to_owned();
    assert!(!transport_of(&promoted).is_empty() && transport_of(&promoted) != transport_of(far.answered()), "the promoted peer has a transport of its own");
    let held = reanswer(&m, &mixer.reoffer("inactive", false).await).await;
    assert_eq!((held.hold, held.sending), (Hold::Remote, false));
    assert!(transport_of(&held.ngc) == transport_of(&promoted), "the hold is answered on the transport of the promoted peer");
    mixer.apply_answer(&held.ngc).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at = mixer.received_packets().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let during = mixer.received_packets().await - at;
    assert!(during <= 2, "the promoted peer stopped sending, {during} in 1 s; {}", host.report(1));
    let resumed = reanswer(&m, &mixer.reoffer("sendrecv", false).await).await;
    assert_eq!((resumed.hold, resumed.sending), (Hold::Active, true));
    assert!(transport_of(&resumed.ngc) == transport_of(&promoted), "the resume is answered on the transport of the promoted peer");
    mixer.apply_answer(&resumed.ngc).await;
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    let hub = lk.pc().expect("the promoted peer of the hub");
    assert!(started(&hub, 10).await, "the hub has an audio inbound row after the resume; {}", host.report(10));
    assert!(mixer.started(10).await, "the mixer has an audio inbound row after the resume; {}", host.report(10));
    let (hub_from, mixer_from) = (audio_count(&hub).await, mixer.audio_count().await);
    let (before, mark) = (mixer.received_packets().await, mixer.heard().len());
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = mixer.received_packets().await;
    let heard = mixer.heard();
    let pcm = pcm_of(&mut rx);
    let (hub_to, mixer_to) = (audio_count(&hub).await, mixer.audio_count().await);
    println!("LIBRARY after the resume: hub +{} samples +{} packets, mixer +{} samples +{} packets, speaker {} samples, mixer sink {} samples", hub_to.samples.saturating_sub(hub_from.samples), hub_to.packets.saturating_sub(hub_from.packets), mixer_to.samples.saturating_sub(mixer_from.samples), after.saturating_sub(before), pcm.len(), heard.len() - mark);
    assert!(after - before >= 50, "the promoted peer sends again after the resume, {} in 3 s; {}", after - before, host.report(3));
    library_took("the hub after the resume", &hub_from, &hub_to, 48_000 * 2, Some(50), &host, 3);
    library_took("the mixer after the resume", &mixer_from, &mixer_to, 48_000 * 2, None, &host, 3);
    assert!(heard_melody(&heard[mark..]), "the mixer hears the melody of the hub after the resume");
    speaker_plays("after the resume", &pcm, true, &host, 3, None);
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

#[tokio::test]
async fn a_dropped_or_refused_next_peer_leaves_the_old_peer_alone_and_allows_another() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let mut first = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut first).await;
    assert!(next_connected(&m).await && first.connected(10).await, "both ends of the first next peer are connected before the drop");
    assert!(first.receives(10).await, "the far end of the next peer has received a packet before the drop; {}", host.report(10));
    m.drop_next().await;
    let dropped = Instant::now();
    assert_eq!(m.next_state(), None);
    let (mark, packets) = (far.heard().len(), far.received_packets().await);
    let _ = pcm_of(&mut rx);
    let window = async {
        tokio::time::sleep_until(dropped + Duration::from_secs(3)).await;
        (far.heard().get(mark..).unwrap_or_default().to_vec(), far.received_packets().await, pcm_of(&mut rx))
    };
    let watched = [&first];
    let ((heard, received, pcm), ()) = tokio::join!(window, gone_by_five("the dropped next peer", dropped, &watched, Some(&host)));
    assert!(heard.len() >= 48_000 * 2 && heard_melody(&heard), "the old peer kept the call, {} samples; {}", heard.len(), host.report(3));
    assert!(received - packets >= 100, "the old far end keeps receiving the hub: {} packets in 3 s; {}", received - packets, host.report(3));
    speaker_carries("three seconds after the drop", &pcm, 48_000 * 2, false, &host, 3, None);
    let mut second = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    let offer = second.offer(true).await;
    assert!(m.next_peer(vec![], &offer).await.is_ok(), "another attempt is answered");
    assert!(m.next_peer(vec![], &offer).await.is_err(), "a second next peer while one is pending is an error");
    assert!(m.next_state().is_some(), "the pending next peer survives the refused one");
    m.drop_next().await;
    assert_eq!(m.next_state(), None);
    assert!(m.next_peer(vec![], "garbage").await.is_err(), "an offer that is no offer is refused");
    assert_eq!(m.next_state(), None, "a refused offer leaves no pending peer");
    let mut third = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut third).await;
    assert!(next_connected(&m).await, "an attempt after the refusals connects");
    assert_eq!((m.next_state(), m.state()), (Some(LinkState::Connected), LinkState::Connected));
    end_all(&m, &[&far, &first, &second, &third], &mut rx).await;
}

#[tokio::test]
async fn mute_set_before_the_swap_is_still_set_after_it() {
    let host = HostWatch::start();
    let (m, far, mixer, mut rx) = promoted_call(true).await;
    assert!(m.muted.load(Ordering::Relaxed), "the mute is still set after the swap");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (mark, packets) = (mixer.heard().len(), mixer.received_packets().await);
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let heard = mixer.heard();
    let quiet = &heard[mark..];
    let (loudest, arrived) = (peak(quiet), mixer.received_packets().await - packets);
    println!("MUTE quiet window: {} samples, peak {loudest}, {arrived} packets", quiet.len());
    assert!(quiet.len() >= 96_000, "the mixer plays samples while the hub is muted, saw {}; {}", quiet.len(), host.report(3));
    assert!(loudest < 50, "the promoted peer sends silence, peak {loudest}");
    assert!(arrived >= 120, "packets keep coming while muted, {arrived} in 3 s; {}", host.report(3));
    speaker_carries("while muted", &pcm_of(&mut rx), 72_000, true, &host, 3, None);
    m.muted.store(false, Ordering::Relaxed);
    let from = mixer.audio_count().await;
    let mark = mixer.heard().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let heard = mixer.heard();
    let to = mixer.audio_count().await;
    let fresh = &heard[mark..];
    let loudest = peak(fresh);
    println!("MUTE fresh window: {} samples, peak {loudest}, library +{} samples +{} packets", fresh.len(), to.samples.saturating_sub(from.samples), to.packets.saturating_sub(from.packets));
    assert!(loudest >= 3000 && heard_melody(fresh), "the melody reaches the mixer after the unmute: {} samples, peak {loudest}; {}", fresh.len(), host.report(3));
    library_took("the mixer after the unmute", &from, &to, 48_000 * 2, Some(50), &host, 3);
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

#[tokio::test]
async fn next_age_runs_from_the_answer() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(false).await;
    assert_eq!(m.next_age(), None);
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    let offer = mixer.offer(true).await;
    assert!(m.next_peer(vec![], &offer).await.is_ok(), "the offer is answered");
    let first = m.next_age().expect("a next peer exists");
    assert!(first < Duration::from_secs(1), "the age starts at the answer: {first:?}; {}", host.report(1));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let age = m.next_age().expect("a next peer exists");
    assert!(age >= Duration::from_secs(1) && age < Duration::from_secs(5), "{age:?}; {}", host.report(2));
    // the limit of the worker counts on the clock of the runtime: a paused clock moved by 30 s moves the age by 30 s
    tokio::time::pause();
    let before = m.next_age().expect("a next peer exists");
    tokio::time::advance(Duration::from_secs(30)).await;
    let after = m.next_age().expect("a next peer exists");
    tokio::time::resume();
    let grown = after.saturating_sub(before);
    println!("AGE first {first:?}, after 1.2 s {age:?}, moved by the clock {grown:?}");
    assert!(grown >= Duration::from_secs(30) && grown < Duration::from_secs(31), "the age follows the clock of the runtime: {grown:?}");
    m.drop_next().await;
    assert_eq!(m.next_age(), None);
    end_all(&m, &[&far, &mixer], &mut rx).await;
}

/// The close of a call held in flight by a task of the test that only ends on its release, after `closed` is set and the
/// task set is drained, with a connected next peer not yet promoted. Late work on the call finds it closing: it installs
/// and registers nothing, the pending peer is released with the first one, and both far ends see the close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_work_on_a_closing_call_installs_nothing_and_the_pending_peer_is_released_with_the_call() {
    let host = HostWatch::start();
    let (media, far, mut rx) = connected_call(true).await;
    let m = Arc::new(media);
    let Inner::Lk(lk) = &m.inner else { panic!("setup: the libwebrtc backend") };
    let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    escalate(&m, &mut mixer).await;
    assert!(next_connected(&m).await && mixer.connected(10).await && far.connected(10).await, "setup: the pending next peer and both far ends are connected");
    assert!(far.receives(10).await && mixer.receives(10).await, "setup: both far ends have received a packet before the close; {}", host.report(10));
    assert_eq!(m.platform_adm_refs(), Some(0), "setup: no audio device is open with a pending next peer");
    let mut late = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
    let late_offer = late.offer(true).await;
    // the blocker keeps the close in flight after it drained the task set and before it takes the native peers
    let (started_tx, started) = oneshot::channel();
    let (open, opened) = std::sync::mpsc::channel::<()>();
    let (blocker_tx, blocker) = oneshot::channel();
    locked(&lk.tasks).push(tokio::spawn(async move {
        started_tx.send(()).expect("setup: blocker entry received");
        blocker_tx.send(opened.recv_timeout(Duration::from_secs(20)).is_ok()).expect("setup: blocker outcome received");
    }));
    tokio::time::timeout(Duration::from_secs(5), started).await.expect("setup: blocker entry timed out").expect("setup: blocker entered");
    let mut closing = tokio::spawn({
        let m = m.clone();
        async move {
            m.close().await;
            Instant::now()
        }
    });
    let drained = wait_for(Duration::from_secs(5), || lk.tasks.try_lock().is_ok_and(|tasks| tasks.is_empty())).await;
    let in_flight = !closing.is_finished() && m.state() != LinkState::Closed;
    let mut late_next = tokio::spawn({
        let (m, offer) = (m.clone(), late_offer.clone());
        async move { m.next_peer(vec![], &offer).await.err().map(|e| text_of(&e)) }
    });
    let mut late_promote = tokio::spawn({
        let m = m.clone();
        async move { m.promote().await.err().map(|e| text_of(&e)) }
    });
    let answered_early = wait_for(Duration::from_secs(2), || late_next.is_finished() && late_promote.is_finished()).await;
    let still_in_flight = !closing.is_finished();
    let released = open.send(()).is_ok();
    let (closed, next, promote) = tokio::join!(join_overlap(&mut closing), join_overlap(&mut late_next), join_overlap(&mut late_promote));
    // the 5 s of the far ends count from the moment the close itself ended, whichever join returned late
    let origin = closed.as_ref().ok().and_then(|joined| joined.as_ref().ok()).copied();
    println!("LATE refused while the close was in flight: {}", answered_early && still_in_flight);
    let escaped: Vec<_> = locked(&lk.tasks).drain(..).collect();
    let registered = escaped.len();
    for task in &escaped {
        task.abort();
    }
    for mut task in escaped {
        assert!(join_overlap(&mut task).await.is_ok_and(|joined| joined.is_ok() || joined.is_err_and(|e| e.is_cancelled())), "race: escaped work did not finish or cancel cleanly");
    }
    assert!(released, "setup: the release arrived before its deadline");
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), blocker).await, Ok(Ok(true))), "setup: blocker witnessed its release");
    assert!(drained && in_flight, "setup: close drained the set and was still in flight when the late calls were made");
    assert!(answered_early && still_in_flight, "setup: both late calls entered and were refused while the close was still in flight");
    let origin = origin.unwrap_or_else(|| panic!("race: close did not finish cleanly"));
    let label = |r: Result<Result<Option<String>, tokio::task::JoinError>, tokio::time::error::Elapsed>| r.ok().and_then(Result::ok).flatten();
    assert_eq!(label(next).as_deref(), Some("libwebrtc: closed"), "race: a next peer offered to a closing call is refused");
    assert_eq!(label(promote).as_deref(), Some("libwebrtc: closed"), "race: a promotion on a closing call is refused");
    assert!(registered == 0, "race: {registered} task(s) registered after the close took the task set");
    assert_eq!(m.state(), LinkState::Closed, "race: the close ended");
    assert!(locked(&lk.native).is_none(), "race: the close released the native peer");
    assert_eq!((m.next_state(), m.next_age()), (None, None), "race: no pending peer is left");
    assert_eq!(m.platform_adm_refs(), None, "the close released the factory with the pending peer");
    gone_by_five("both far ends after the close", origin, &[&far, &mixer], Some(&host)).await;
    for after in [m.next_peer(vec![], &late_offer).await.err().map(|e| text_of(&e)), m.promote().await.err().map(|e| text_of(&e))] {
        assert_eq!(after.as_deref(), Some("libwebrtc: closed"), "late work after the close");
    }
    m.drop_next().await;
    let _ = pcm_of(&mut rx);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(pcm_of(&mut rx).is_empty(), "the sink delivers nothing after the close");
    for peer in [&far, &mixer, &late] {
        tokio::time::timeout(Duration::from_secs(10), peer.close()).await.expect("a far end closes within 10 s");
    }
}

/// Takes the one thread of the blocking pool: what the call hands to `spawn_blocking` now queues behind it until the
/// returned sender releases it (20 s at most). The handle tells whether it was released.
async fn hold_blocking_pool() -> (std::sync::mpsc::Sender<()>, JoinHandle<bool>) {
    let (started_tx, started) = oneshot::channel();
    let (open, opened) = std::sync::mpsc::channel::<()>();
    let held = tokio::task::spawn_blocking(move || {
        let _ = started_tx.send(());
        opened.recv_timeout(Duration::from_secs(20)).is_ok()
    });
    tokio::time::timeout(Duration::from_secs(5), started).await.expect("setup: the blocking thread was taken in time").expect("setup: the blocker entered");
    (open, held)
}

/// What the construction of a next peer has done on the blocking pool: submitted to it (counted once `spawn_blocking`
/// has returned), started on it, finished on it.
fn construction(lk: &super::Media) -> (u64, u64, u64) {
    let probe = &lk.probe;
    (probe.submitted.load(Ordering::SeqCst), probe.started.load(Ordering::SeqCst), probe.finished.load(Ordering::SeqCst))
}

/// A second peer under construction while its caller gives up, and while the call closes. The runtime has one blocking
/// thread, held by the test from a point it has seen the blocker enter, so a construction submitted meanwhile cannot start:
/// `construction` reads submitted and not started. Releasing the thread lets it run to its end whatever became of its
/// caller (an abort of the caller is not assumed to stop it), and only then is the outcome judged: nothing is installed late.
#[test]
fn a_next_peer_under_construction_when_the_caller_gives_up_or_the_call_closes_is_never_installed() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).max_blocking_threads(1).enable_all().build().expect("a runtime");
    runtime.block_on(async {
        let host = HostWatch::start();
        let (media, far, _rx) = connected_call(true).await;
        let m = Arc::new(media);
        let Inner::Lk(lk) = &m.inner else { panic!("setup: the libwebrtc backend") };
        let (mut gave_up, mut closing_mixer, mut after) = (FarEnd::with_tone(&PeerConnectionFactory::default()).await, FarEnd::with_tone(&PeerConnectionFactory::default()).await, FarEnd::with_tone(&PeerConnectionFactory::default()).await);
        let (give_up_offer, closing_offer) = (gave_up.offer(true).await, closing_mixer.offer(true).await);

        // the caller gives up while the construction is queued
        let (open, held) = hold_blocking_pool().await;
        let mut call = tokio::spawn({
            let m = m.clone();
            async move { m.next_peer(vec![], &give_up_offer).await.is_ok() }
        });
        let submitted = wait_for(Duration::from_secs(5), || construction(lk).0 == 1).await;
        let waiting = construction(lk);
        call.abort();
        let cancelled = join_overlap(&mut call).await.is_ok_and(|joined| joined.is_err_and(|e| e.is_cancelled()));
        let released = open.send(()).is_ok();
        let outcome = tokio::time::timeout(Duration::from_secs(5), held).await;
        let finished = wait_for(Duration::from_secs(5), || construction(lk).2 == 1).await;
        println!("INFLIGHT give-up: submitted {submitted}, while held {waiting:?}, cancelled {cancelled}, then {:?}", construction(lk));
        assert!(submitted && waiting == (1, 0, 0), "setup: the construction was submitted while the one blocking thread was held, and had not started");
        assert!(cancelled && released && matches!(outcome, Ok(Ok(true))), "setup: its caller was cancelled and the pool released");
        assert!(finished && construction(lk) == (1, 1, 1), "setup: the construction ran to its end after the release");
        // the construction that nobody waits for is over: no reservation and no peer is left, another attempt is answered
        assert_eq!(m.next_state(), None, "the cancelled construction installed nothing");
        let answered = escalate(&m, &mut after).await;
        assert!(!answered.ngc.is_empty() && next_connected(&m).await, "another attempt after the cancelled one is answered and connects");
        assert_eq!(construction(lk), (2, 2, 2), "setup: the second attempt is the only other construction");
        m.drop_next().await;
        assert_eq!((m.next_state(), m.next_age()), (None, None), "the dropped peer is gone");
        assert!(far.receives(10).await, "setup: the old far end has received a packet before the close; {}", host.report(10));

        // the call closes while the construction is queued
        let (open, held) = hold_blocking_pool().await;
        let mut call = tokio::spawn({
            let m = m.clone();
            async move { m.next_peer(vec![], &closing_offer).await.err().map(|e| text_of(&e)) }
        });
        let submitted = wait_for(Duration::from_secs(5), || construction(lk).0 == 3).await;
        let waiting = construction(lk);
        let mut closing = tokio::spawn({
            let m = m.clone();
            async move {
                m.close().await;
                Instant::now()
            }
        });
        let closing_set = wait_for(Duration::from_secs(5), || lk.shared.closed.load(Ordering::SeqCst)).await;
        let in_flight = !closing.is_finished() && !call.is_finished();
        let released = open.send(()).is_ok();
        let outcome = tokio::time::timeout(Duration::from_secs(5), held).await;
        let (ended, refused) = tokio::join!(join_overlap(&mut closing), join_overlap(&mut call));
        let finished = wait_for(Duration::from_secs(5), || construction(lk).2 == 3).await;
        println!("INFLIGHT close: submitted {submitted}, while held {waiting:?}, close set {closing_set}, both in flight {in_flight}, then {:?}", construction(lk));
        assert!(submitted && waiting == (3, 2, 2), "setup: the construction was submitted while the one blocking thread was held, and had not started");
        assert!(closing_set && in_flight && released && matches!(outcome, Ok(Ok(true))), "setup: the close was in flight with the construction pending and the pool released");
        assert!(finished && construction(lk) == (3, 3, 3), "setup: the construction ran to its end after the release and the close");
        let origin = ended.ok().and_then(Result::ok).unwrap_or_else(|| panic!("race: close did not finish cleanly"));
        assert_eq!(refused.ok().and_then(Result::ok).flatten().as_deref(), Some("libwebrtc: closed"), "race: the peer built after the close began is refused, not installed");
        assert_eq!(m.state(), LinkState::Closed, "race: the close ended");
        assert!(locked(&lk.native).is_none() && locked(&lk.tasks).is_empty(), "race: nothing of the call is left");
        assert_eq!((m.next_state(), m.next_age(), m.platform_adm_refs()), (None, None, None), "race: no peer and no factory outlive the close");
        gone_by_five("the old far end after the close", origin, &[&far], Some(&host)).await;
        for peer in [&far, &gave_up, &closing_mixer, &after] {
            tokio::time::timeout(Duration::from_secs(10), peer.close()).await.expect("a far end closes within 10 s");
        }
    });
}

/// The catch-up rule of the feeder with no clock and no sleep: a wake is handed the number of ticks it finds overdue.
mod catch_up {
    use super::super::{CATCH_UP, FRAME_10, Microphone, Pairs, TICK, Wake, make_up, overdue};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    /// A feeder whose closure returns pulls numbered by their call: pull `p` is 10 ms of `2p - 1` and 10 ms of `2p`, so the
    /// frame pushed by the tick `t` (from 1) is `t` repeated.
    struct Feeder {
        pairs: Pairs,
        mic: Microphone,
        calls: Arc<AtomicUsize>,
        muted: AtomicBool,
        stop: AtomicBool,
        pushed: i16,
    }

    impl Feeder {
        fn new() -> Feeder {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let mic: Microphone = Box::new(move || {
                let p = i16::try_from(seen.fetch_add(1, Ordering::SeqCst) + 1).unwrap_or(i16::MAX);
                let mut pcm = vec![2 * p - 1; FRAME_10];
                pcm.extend(vec![2 * p; FRAME_10]);
                pcm
            });
            Feeder { pairs: Pairs::new(), mic, calls, muted: AtomicBool::new(false), stop: AtomicBool::new(false), pushed: 0 }
        }

        /// A wake of `due` overdue ticks: the plan, the frames it pushed and the calls of the closure it made.
        fn wake(&mut self, due: u64) -> (Option<Wake>, Vec<Vec<i16>>, usize) {
            let before = self.calls.load(Ordering::SeqCst);
            let mut frames = vec![];
            let plan = make_up(due, &mut self.pairs, &mut self.mic, &self.muted, &self.stop, &mut |f: Vec<i16>| frames.push(f));
            self.pushed += i16::try_from(frames.len()).unwrap_or(0);
            (plan, frames, self.calls.load(Ordering::SeqCst) - before)
        }
    }

    /// The frames of the ticks `from` up to `to`.
    fn ticks(from: i16, to: i16) -> Vec<Vec<i16>> {
        (from..=to).map(|t| vec![t; FRAME_10]).collect()
    }

    #[test]
    fn the_bound_is_40_ticks_of_10_ms_which_is_400_ms() {
        assert_eq!(TICK * u32::try_from(CATCH_UP).unwrap_or(0), Duration::from_millis(400));
    }

    #[test]
    fn the_ticks_overdue_are_counted_on_the_grid_of_10_ms() {
        let ms = Duration::from_millis;
        for (late, due) in [(ms(0), 1), (Duration::from_micros(9_999), 1), (ms(10), 2), (ms(295), 30), (ms(399), 40), (ms(400), 41), (Duration::MAX, u64::MAX)] {
            assert_eq!(overdue(late), due, "{late:?} late");
        }
    }

    #[test]
    fn a_wake_handles_up_to_40_ticks_and_skips_only_the_oldest_beyond_in_whole_pairs() {
        // (ticks overdue, ticks handled, ticks skipped, calls of the closure)
        let table: [(u64, usize, u64, usize); 11] =
            [(0, 0, 0, 0), (1, 1, 0, 1), (20, 20, 0, 10), (39, 39, 0, 20), (40, 40, 0, 20), (41, 41, 0, 21), (42, 40, 2, 20), (60, 40, 20, 20), (100, 40, 60, 20), (101, 41, 60, 21), (1_000, 40, 960, 20)];
        for (due, handled, skipped, pulls) in table {
            let mut f = Feeder::new();
            let (plan, frames, calls) = f.wake(due);
            let plan = plan.unwrap_or_else(|| panic!("{due} overdue: the wake ran to its end"));
            assert_eq!((frames.len(), plan.skip, calls), (handled, skipped, pulls), "{due} overdue: handled, skipped, calls");
            assert_eq!(frames, ticks(1, i16::try_from(handled).unwrap_or(0)), "{due} overdue: the frames are the first pulls, in order, none left out");
            assert_eq!(plan.first + plan.skip + plan.last, due, "{due} overdue: every tick is handled or skipped");
        }
    }

    #[test]
    fn a_wake_whose_oldest_tick_is_the_second_half_of_a_pair_pushes_that_half_and_skips_whole_pairs_after_it() {
        // after one tick, the next one is the second half of the first pull; the frames start at 2
        let table: [(u64, usize, u64, usize); 7] = [(1, 1, 0, 0), (2, 2, 0, 1), (40, 40, 0, 20), (41, 41, 0, 20), (42, 40, 2, 20), (100, 40, 60, 20), (101, 41, 60, 20)];
        for (due, handled, skipped, pulls) in table {
            let mut f = Feeder::new();
            let (_, first, _) = f.wake(1);
            assert_eq!(first, ticks(1, 1));
            let (plan, frames, calls) = f.wake(due);
            let plan = plan.unwrap_or_else(|| panic!("{due} overdue: the wake ran to its end"));
            assert_eq!((frames.len(), plan.skip, calls), (handled, skipped, pulls), "{due} overdue after a half pair: handled, skipped, calls");
            assert_eq!(frames, ticks(2, 1 + i16::try_from(handled).unwrap_or(0)), "{due} overdue after a half pair: the half already pulled goes out first");
            assert_eq!(plan.skip % 2, 0, "{due} overdue after a half pair: only whole pairs are skipped");
        }
    }

    #[test]
    fn every_sample_taken_from_the_closure_is_pushed_once_and_in_order_across_wakes() {
        let mut f = Feeder::new();
        let mut frames = vec![];
        for due in [3, 100, 41, 7, 1, 101, 2, 55] {
            let (plan, pushed, _) = f.wake(due);
            assert!(plan.is_some());
            frames.extend(pushed);
        }
        let taken = f.calls.load(Ordering::SeqCst);
        let held = usize::from(!f.pairs.even);
        assert_eq!(frames.len(), 2 * taken - held, "every pulled frame is pushed, but the half still held");
        assert_eq!(frames, ticks(1, f.pushed), "in order, none twice");
    }

    #[test]
    fn muted_the_handled_ticks_push_silence_and_the_closure_is_still_called() {
        let mut f = Feeder::new();
        f.muted.store(true, Ordering::Relaxed);
        let (plan, frames, calls) = f.wake(100);
        assert_eq!(plan.map(|p| p.skip), Some(60));
        assert_eq!((frames.len(), calls), (40, 20));
        assert!(frames.iter().all(|frame| frame == &vec![0; FRAME_10]), "silence");
    }

    #[test]
    fn stop_is_checked_before_every_tick_of_a_wake() {
        let mut f = Feeder::new();
        let mut frames = 0;
        let plan = make_up(100, &mut f.pairs, &mut f.mic, &f.muted, &f.stop, &mut |_| {
            frames += 1;
            if frames == 3 {
                f.stop.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!((plan, frames, f.calls.load(Ordering::SeqCst)), (None, 3, 2), "no tick after the stop, the catch-up ticks included");
        let (plan, frames, calls) = Feeder::new().wake(0);
        assert_eq!((plan.map(|p| p.ticks()), frames.len(), calls), (Some(0), 0, 0));
    }
}
