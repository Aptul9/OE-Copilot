//! Edges of the peer that the facade tests do not reach: a peer libwebrtc refused before it connected, a track announced
//! again, a caller that stops waiting.

use super::super::{Counters, Inner};
use super::{Media, Stage, start_sink};
use crate::agent::text_of;
use crate::calling::sdp::{self, fixtures};
use crate::calling::testkit::{HostWatch, connected_call, pcm_of, wait_for, whole_offer};
use libwebrtc::media_stream_track::MediaStreamTrack;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;

#[tokio::test]
async fn a_peer_that_refused_an_offer_before_it_connected_is_discarded() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let m = Media::new(vec![], tx, Arc::default(), Arc::<Counters>::default()).await.unwrap();
    // past the checks of the facade: the refusal the proof gate recorded for the cut fingerprint of the fixture
    let cut = sdp::from_ngc_offer(fixtures::DESKTOP_OFFER).expect("audio").sdp;
    let ngc = fixtures::DESKTOP_OFFER.to_owned();
    let refused = m.negotiate(move |step| Box::pin(step.accept(cut, ngc))).await.err().unwrap_or_else(|| panic!("libwebrtc refuses the cut fingerprint"));
    assert!(text_of(&refused).starts_with("libwebrtc: set "), "refused at a native stage: {}", text_of(&refused));
    let again = m.accept_offer(&whole_offer()).await.err().unwrap_or_else(|| panic!("a peer that refused is discarded"));
    assert_eq!(text_of(&again), "libwebrtc: peer discarded");
    m.close().await;
}

#[tokio::test]
async fn a_track_announced_again_keeps_one_sink() {
    let host = HostWatch::start();
    let (m, far, mut rx) = connected_call(true).await;
    let Inner::Lk(lk) = &m.inner else { panic!("the libwebrtc backend") };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let decoded = || m.counters.decoded_samples.load(Ordering::Relaxed);
    let mark = decoded();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let one_sink = decoded() - mark;
    assert!(one_sink >= 48_000, "the sink delivered {one_sink} samples in 2 s; {}", host.report(2));
    let track = lk.pc().and_then(|pc| pc.receivers().into_iter().find_map(|r| r.track())).and_then(|t| if let MediaStreamTrack::Audio(a) = t { Some(a) } else { None });
    let track = track.expect("the peer received an audio track");
    for _ in 0..3 {
        start_sink(&lk.shared, track.clone());
    }
    let mark = decoded();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = decoded() - mark;
    assert!(after >= one_sink / 2 && after <= one_sink + one_sink / 4, "three announcements deliver {after} samples in 2 s against {one_sink} for one; {}", host.report(2));
    assert!(!pcm_of(&mut rx).is_empty());
    m.close().await;
    far.close().await;
}

#[tokio::test]
async fn a_negotiation_finishes_on_its_own_when_the_caller_stops_waiting() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let m = Media::new(vec![], tx, Arc::default(), Arc::<Counters>::default()).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(1), m.offer()).await.is_err(), "the caller gave up before the offer was ready");
    let done = wait_for(Duration::from_secs(8), || m.negotiation.try_lock().is_ok_and(|n| n.stage == Stage::Offered)).await;
    assert!(done, "the step of the peer ran to its end");
    assert!(m.negotiation.try_lock().is_ok_and(|n| n.stage == Stage::Offered && !n.candidates.is_empty()), "with the candidates it gathered");
    m.close().await;
    assert_eq!(m.platform_adm_refs(), None);
}

#[tokio::test]
async fn a_peer_takes_one_offer_and_nothing_after_the_close() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let m = Media::new(vec![], tx, Arc::default(), Arc::<Counters>::default()).await.unwrap();
    assert!(m.offer().await.is_ok());
    assert_eq!(text_of(&m.offer().await.err().unwrap_or_else(|| panic!("a second offer"))), "libwebrtc: offer on a negotiated peer");
    assert_eq!(m.state(), crate::calling::media::LinkState::New);
    m.close().await;
    assert_eq!(text_of(&m.offer().await.err().unwrap_or_else(|| panic!("an offer after the close"))), "libwebrtc: closed");
}
