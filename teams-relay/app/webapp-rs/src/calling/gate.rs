//! The proof gate of the libwebrtc media backend: what the native build must do before the facade is written. Libopus
//! of the hub codec and of libwebrtc in one process, audio between two peers, the SDP of Teams as libwebrtc takes it,
//! a second call, the restart of the sender after a hold and the native errors of bad offers. The values it records are
//! printed (`OPUS_VERSION`, `FACTORY_MS`, `SHARED_FACTORY`, `SAME_VERSION`, `RESTART_METHOD`, `NATIVE_ERRORS`) and pinned
//! in the spec section `Proof gate results`.

use super::codec::{FRAME_20, OpusCodec};
use super::sdp::{self, fixtures};
use super::signaling::tests::relay_server_on;
use super::testkit::{
    ERROR_VECTORS, ESTABLISHED_ROLLBACK, HostWatch, NATIVE_ERRORS, Peer, RESTART_METHOD, STARTUP_RECOVERY, STARTUP_REFUSAL, error_vector, heard_melody, loopback, loopback_ended,
    teamsify, wait_for,
};
use libwebrtc::audio_source::{AudioSourceOptions, native::NativeAudioSource};
use libwebrtc::peer_connection_factory::{IceServer, PeerConnectionFactory, native::PeerConnectionFactoryExt};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn a_factory_opens_no_audio_device() {
    let factory = PeerConnectionFactory::default();
    let _track = factory.create_audio_track("t", NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0));
    assert!(!factory.is_platform_adm_active());
    assert_eq!(factory.platform_adm_ref_count(), 0);
}

#[tokio::test]
async fn the_hub_codec_and_libwebrtc_share_one_libopus_and_both_still_work() {
    let frame: Vec<i16> = (0..FRAME_20).map(|i| ((i as f64 * 0.1).sin() * 8000.0) as i16).collect();
    let mut hub = OpusCodec::new().expect("opus");
    let packet = hub.encode(&frame);
    assert!(!packet.is_empty() && hub.decode(&packet).len() == FRAME_20, "hub codec before libwebrtc");
    let factory = PeerConnectionFactory::default();
    assert!(heard_melody(&loopback(&factory, &factory, 4).await), "libwebrtc audio with the hub codec linked in");
    let packet = hub.encode(&frame);
    assert_eq!(hub.decode(&packet).len(), FRAME_20, "hub codec after libwebrtc");
    // SAFETY: libopus returns a pointer to a static NUL-terminated string
    let version = unsafe { std::ffi::CStr::from_ptr(super::codec::opus_get_version_string()) };
    println!("OPUS_VERSION {}", version.to_string_lossy());
}

#[tokio::test]
async fn two_peers_in_one_process_carry_a_melody() {
    let host = HostWatch::start();
    let factory = PeerConnectionFactory::default();
    let (pcm, ended) = loopback_ended(&factory, &factory, 4).await;
    assert!(pcm.len() >= 48_000 * 3, "heard {} samples; {}", pcm.len(), host.report_at(ended, 4));
    assert!(heard_melody(&pcm));
}

#[tokio::test]
async fn a_second_call_with_a_new_factory_delivers_audio() {
    for round in 1..=2 {
        let started = std::time::Instant::now();
        let (far, near) = (PeerConnectionFactory::default(), PeerConnectionFactory::default());
        println!("FACTORY_MS {round} {}", started.elapsed().as_millis());
        assert!(heard_melody(&loopback(&far, &near, 4).await), "round {round} is heard");
    }
}

#[tokio::test]
async fn a_second_call_with_the_first_factory() {
    let factory = PeerConnectionFactory::default();
    let first = heard_melody(&loopback(&factory, &factory, 4).await);
    let second = heard_melody(&loopback(&factory, &factory, 4).await);
    println!("SHARED_FACTORY first={first} second={second}");
    assert_eq!((first, second), (true, false));
}

#[tokio::test]
async fn libwebrtc_takes_the_converted_teams_offer_and_the_converted_teams_answer() {
    // the fixture is cut to what the dialect layer reads, its fingerprint holds 3 of 32 bytes: libwebrtc refuses that (recorded)
    let cut = sdp::from_ngc_offer(fixtures::DESKTOP_OFFER).expect("audio").sdp;
    let near = Peer::new(&PeerConnectionFactory::default(), false).await;
    let refused = near.try_accept_as_server(&cut).await;
    println!("SDP_CUT_FINGERPRINT {}", refused.as_ref().err().map_or("accepted", String::as_str));
    assert_eq!(refused.err().as_deref(), Some(STARTUP_REFUSAL), "the cut fixture fingerprint is refused by libwebrtc");
    let full = (0..32).map(|i| format!("{:02X}", i * 7 + 1)).collect::<Vec<_>>().join(":");
    let whole = fixtures::DESKTOP_OFFER.replace("a=fingerprint:sha-256 B5:0F:53", &format!("a=fingerprint:sha-256 {full}"));
    assert_ne!(whole, fixtures::DESKTOP_OFFER, "the fixture fingerprint was replaced");
    let converted = sdp::from_ngc_offer(&whole).expect("audio").sdp;
    // the same peer, never connected, is offered the whole fixture right after the refusal: recorded, not assumed
    let same = near.try_accept_as_server(&converted).await;
    println!("STARTUP_RECOVERY {}", same.as_ref().err().map_or("accepted", String::as_str));
    assert_eq!(same.err().as_deref(), Some(STARTUP_RECOVERY), "a peer that refused the cut offer refuses a whole one: it is discarded");
    let near = Peer::new(&PeerConnectionFactory::default(), false).await;
    let answer = near.try_accept_as_server(&converted).await.expect("the converted Teams offer with a whole fingerprint is accepted");
    assert!(
        answer.contains("m=audio") && answer.contains("a=mid:0") && answer.contains("a=ice-ufrag:") && answer.contains("a=setup:passive"),
        "the answer lacks the audio section, the mid, the ICE credentials or the passive role"
    );
    // the answer of the far end to an own offer: the echo service answer carries comfort noise and telephone-event that were never offered
    let own = Peer::with_ice(&PeerConnectionFactory::default(), vec![]).await;
    own.offer().await;
    let back = sdp::from_ngc(fixtures::ECHO_ANSWER).expect("audio");
    own.try_apply(&back.sdp).await.expect("the converted Teams answer is accepted");
}

#[tokio::test]
async fn repeated_teams_shaped_offers_with_a_progressing_version_and_direction_keep_the_session() {
    let factory = PeerConnectionFactory::default();
    let (far, near) = (Peer::new(&factory, true).await, Peer::new(&factory, false).await);
    let a1 = near.accept_as_server(&teamsify(&far.offer().await, 1, None)).await;
    far.apply(&a1).await;
    assert!(far.connected(10).await && near.connected(10).await);
    let ufrag = |s: &str| s.lines().find_map(|l| l.strip_prefix("a=ice-ufrag:")).map(str::to_owned);
    let mut last = ufrag(&a1);
    for (version, direction, expect) in [(2, "inactive", "a=inactive"), (3, "sendrecv", "a=sendrecv"), (4, "sendonly", "a=recvonly"), (5, "sendrecv", "a=sendrecv")] {
        let a = near.accept_as_server(&teamsify(&far.reoffer().await, version, Some(direction))).await;
        assert!(a.contains(expect), "version {version}: the answer lacks {expect}");
        assert!(ufrag(&a) == last, "ICE credentials stay with the settled peer in version {version}");
        assert!(a.contains("a=setup:passive"), "the DTLS role stays server in version {version}");
        far.apply(&a).await;
        last = ufrag(&a);
    }
    assert!(near.connected(1).await, "still connected after five offers");
}

#[tokio::test]
async fn an_unchanged_session_version_is_recorded() {
    let factory = PeerConnectionFactory::default();
    let (far, near) = (Peer::new(&factory, false).await, Peer::new(&factory, false).await);
    let a1 = near.accept_as_server(&teamsify(&far.offer().await, 1, None)).await;
    far.apply(&a1).await;
    assert!(far.connected(10).await && near.connected(10).await);
    let offer = teamsify(&far.reoffer().await, 2, Some("inactive"));
    assert!(near.try_accept_as_server(&offer).await.is_ok(), "the first offer of version 2 is answered");
    let again = near.try_accept_as_server(&offer).await;
    println!("SAME_VERSION {}", if again.is_ok() { "accepted" } else { "rejected" });
    assert!(near.connected(1).await, "the peer is still connected either way");
}

/// One hold and resume of the near peer on a settled call: the packets the far peer received during the hold, the packets
/// of the 3 s after the resume offer, and whether the far peer heard the melody of the near peer in them, with the instants
/// right after the closing reads of the two windows.
async fn resume_cycle(first: &str) -> (u64, u64, bool, std::time::Instant, std::time::Instant) {
    let factory = PeerConnectionFactory::default();
    let (far, near) = (Peer::new(&factory, false).await, Peer::new(&factory, true).await);
    let a = near.accept_as_server(&teamsify(&far.offer().await, 1, None)).await;
    far.apply(&a).await;
    assert!(far.connected(10).await && near.connected(10).await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let held = near.accept_as_server(&teamsify(&far.reoffer().await, 2, Some(first))).await;
    far.apply(&held).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at_hold = far.received_packets().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let during = far.received_packets().await.saturating_sub(at_hold);
    let during_ended = std::time::Instant::now();
    let resumed = near.accept_as_server(&teamsify(&far.reoffer().await, 3, Some("sendrecv"))).await;
    far.apply(&resumed).await;
    let (before, mark) = (far.received_packets().await, far.heard().len());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = far.received_packets().await.saturating_sub(before);
    let melody = heard_melody(&far.heard()[mark..]);
    let after_ended = std::time::Instant::now();
    println!("RESTART_COUNTS first={first} during={during} after={after} melody={melody}");
    far.close().await;
    near.close().await;
    (during, after, melody, during_ended, after_ended)
}

#[tokio::test]
async fn a_hold_and_a_receive_only_offer_both_stop_the_sender_and_restart_it_on_resume() {
    let host = HostWatch::start();
    // control: the same two offers without a change of direction
    let (_, control, heard, _, ended) = resume_cycle("sendrecv").await;
    assert!(control >= 50 && heard, "the control keeps both senders running: {control} packets, melody {heard}; {}", host.report_at(ended, 3));
    for first in ["inactive", "sendonly"] {
        let (during, after, melody, during_ended, after_ended) = resume_cycle(first).await;
        assert!(during <= 2, "{first}: no RTP while the local side cannot send, saw {during}; {}", host.report_at(during_ended, 1));
        assert!(after >= 50, "{first}: the resume offer alone does not restart the sender, saw {after}; {}", host.report_at(after_ended, 3));
        assert!(melody, "{first}: the far peer hears the melody after the resume");
    }
    println!("RESTART_METHOD {RESTART_METHOD}");
    assert_eq!(RESTART_METHOD, "none", "a plain resume offer restarts the sender");
}

/// The lines of an SDP that name the transport: ICE credentials, fingerprint and DTLS role.
fn transport(sdp: &str) -> Vec<&str> {
    sdp.split("\r\n").filter(|l| l.starts_with("a=ice-ufrag:") || l.starts_with("a=ice-pwd:") || l.starts_with("a=fingerprint:") || l.starts_with("a=setup:")).collect()
}

#[tokio::test]
async fn a_failure_after_the_remote_offer_is_applied_is_recovered_on_the_same_peer() {
    let host = HostWatch::start();
    let factory = PeerConnectionFactory::default();
    let (far, near) = (Peer::new(&factory, false).await, Peer::new(&factory, true).await);
    let first = near.accept_as_server(&teamsify(&far.offer().await, 1, None)).await;
    far.apply(&first).await;
    assert!(far.connected(10).await && near.connected(10).await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    // the controlled abort: the offer of version 2 is applied, then the answer is never made
    near.set_remote_only(&teamsify(&far.reoffer().await, 2, None)).await.expect("the offer of version 2 is applied");
    let rollback = near.rollback().await;
    println!("RECOVERY_ROLLBACK {rollback}");
    assert_eq!(rollback, ESTABLISHED_ROLLBACK, "the rollback of an unanswered remote offer");
    let second = near.try_accept_as_server(&teamsify(&far.reoffer().await, 3, None)).await.expect("a valid offer is answered on the same peer");
    far.apply(&second).await;
    let same = transport(&first) == transport(&second);
    assert!(same && second.contains("a=setup:passive"), "the ICE credentials, the fingerprint and the passive role are those of the first answer");
    assert!(far.connected(5).await && near.connected(5).await, "both peers are still connected");
    let (before, mark) = (far.received_packets().await, far.heard().len());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let packets = far.received_packets().await.saturating_sub(before);
    let melody = heard_melody(&far.heard()[mark..]);
    println!("RECOVERY transport_unchanged={same} packets={packets} melody={melody}");
    assert!(packets >= 50 && melody, "the far peer hears the melody of the recovered peer: {packets} packets, melody {melody}; {}", host.report(3));
    far.close().await;
    near.close().await;
}

#[tokio::test]
async fn native_error_inputs_are_recorded_and_the_peer_survives_them() {
    let factory = PeerConnectionFactory::default();
    let (far, near) = (Peer::new(&factory, true).await, Peer::new(&factory, false).await);
    far.apply(&near.accept_as_server(&teamsify(&far.offer().await, 1, None)).await).await;
    assert!(far.connected(10).await && near.connected(10).await);
    let (mut errors, mut version) = (vec![], 2);
    for name in ERROR_VECTORS {
        let bad = error_vector(name, &teamsify(&far.reoffer().await, version, None));
        match near.try_accept_as_server(&bad).await {
            Err(text) => {
                println!("NATIVE_ERROR {name} {text}");
                errors.push(name);
            }
            Ok(_) => println!("NATIVE_ACCEPTED {name}"),
        }
        version += 1;
        let good = near.try_accept_as_server(&teamsify(&far.reoffer().await, version, None)).await;
        assert!(good.is_ok(), "{name}: a valid re-offer is answered afterwards: {:?}", good.as_ref().err());
        far.apply(&good.unwrap_or_default()).await;
        version += 1;
    }
    println!("NATIVE_ERRORS {errors:?}");
    assert_eq!(errors, NATIVE_ERRORS);
}

/// The address of the outbound interface: a UDP socket connected to a documentation address sends nothing and names the route.
fn local_ipv4() -> std::net::IpAddr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").expect("bind");
    socket.connect("192.0.2.1:9").expect("a route out");
    socket.local_addr().expect("local address").ip()
}

#[tokio::test]
async fn libwebrtc_sends_its_allocate_to_the_alternate_server_of_a_try_alternate_answer() {
    let ip = local_ipv4();
    let (target, target_hits) = relay_server_on(ip, 401, None, 0).await;
    let (gateway, gateway_hits) = relay_server_on(ip, 300, Some(target), 0).await;
    let (idle, idle_hits) = relay_server_on(ip, 401, None, 0).await;
    assert_ne!(idle, target);
    let ice = IceServer { urls: vec![format!("turn:{gateway}?transport=udp")], username: "u".into(), password: "c".into() };
    let peer = Peer::with_ice(&PeerConnectionFactory::default(), vec![ice]).await;
    let _ = peer.offer().await;
    let redirected = wait_for(Duration::from_secs(8), || target_hits.load(Ordering::Relaxed) >= 1).await;
    peer.close().await;
    assert!(redirected, "no Allocate reached the alternate server");
    assert!(gateway_hits.load(Ordering::Relaxed) >= 1, "the gateway was asked first");
    assert_eq!(idle_hits.load(Ordering::Relaxed), 0, "a server nobody named saw nothing");
}
