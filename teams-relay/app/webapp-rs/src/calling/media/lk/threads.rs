//! Thread counts of the libwebrtc backend. They are measured in a process of their own after a warm-up, never beside other
//! tests: run only with `-Isolated`, each test in a fresh process.

use super::super::{Backend, Media};
use crate::calling::testkit::{FarEnd, connected_call, escalate, gone_by_five, next_connected};
use libwebrtc::peer_connection_factory::PeerConnectionFactory;
use std::time::Duration;
use tokio::sync::mpsc;

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifty_open_and_close_cycles_leave_no_threads_behind() {
    async fn cycle(n: usize) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let m = Media::new(Backend::Libwebrtc, vec![], tx).await.unwrap();
        match n % 5 {
            0 => {}
            1 => {
                m.offer().await.unwrap();
            }
            2 => {
                let mut far = FarEnd::new(&PeerConnectionFactory::default(), true).await;
                let o = far.offer(true).await;
                let a = m.accept_offer(&o).await.unwrap();
                far.apply_answer(&a).await;
                m.start_sending(Box::new(|| vec![0; 960]));
                tokio::time::sleep(Duration::from_millis(1500)).await;
                far.close().await;
            }
            3 => m.close().await,
            _ => {
                let _ = m.accept_offer("garbage").await;
            }
        }
        let started = std::time::Instant::now();
        m.close().await;
        m.close().await;
        assert!(started.elapsed() < Duration::from_secs(5), "cycle {n} closes in time");
    }
    let fresh = threads();
    for n in 0..3 {
        cycle(n).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let baseline = threads();
    for n in 0..50 {
        cycle(n).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    println!("THREADS fresh={fresh} baseline={baseline} final={}", threads());
    assert!(threads() <= baseline + 2, "threads {} against warmed baseline {baseline}", threads());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_call_with_a_pending_next_peer_closes_both_peers() {
    async fn cycle(n: usize) {
        let (m, far, _rx) = connected_call(true).await;
        let mut mixer = FarEnd::with_tone(&PeerConnectionFactory::default()).await;
        escalate(&m, &mut mixer).await;
        assert!(next_connected(&m).await, "cycle {n}: the next peer connects within 10 s");
        assert!(far.connected(10).await && mixer.connected(10).await, "cycle {n}: both far ends are connected before the close");
        assert!(far.receives(10).await && mixer.receives(10).await, "cycle {n}: both far ends have received a packet before the close");
        let started = tokio::time::Instant::now();
        assert!(tokio::time::timeout(Duration::from_secs(5), m.close()).await.is_ok(), "cycle {n}: the hub closes in time");
        // one origin, one deadline of 5 s for both far ends, observed before the test closes either of them
        let origin = tokio::time::Instant::now();
        println!("CLOSE cycle {n}: the hub closed in {} ms", (origin - started).as_millis());
        gone_by_five(&format!("cycle {n}"), origin, &[&far, &mixer], None).await;
        far.close().await;
        mixer.close().await;
    }
    for n in 0..3 {
        cycle(n).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let baseline = threads();
    for n in 0..10 {
        cycle(n).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let now = threads();
    println!("THREADS baseline={baseline} final={now}");
    assert!(now <= baseline + 2, "threads {now} against warmed baseline {baseline}");
}
