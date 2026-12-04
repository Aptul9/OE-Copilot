//! Typing pace of chat sends: a message to a conversation that had one from us a moment ago waits about as long as a
//! person takes to type it. Only our own sends count; the first message after a while goes out at once.

use crate::Result;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

type Slot = Arc<tokio::sync::Mutex<Option<Instant>>>;

pub struct Pacing {
    base: Duration,
    chars_per_sec: f64,
    jitter: f64,
    cap: Duration,
    last: Mutex<HashMap<String, Slot>>,
}

impl Default for Pacing {
    /// 2 s plus 5 characters a second, ±20 %, at most 30 s.
    fn default() -> Self {
        Pacing::new(Duration::from_secs(2), 5.0, 0.2, Duration::from_secs(30))
    }
}

impl Pacing {
    pub fn new(base: Duration, chars_per_sec: f64, jitter: f64, cap: Duration) -> Self {
        Pacing { base, chars_per_sec, jitter, cap, last: Mutex::default() }
    }

    /// No wait at all; sends to one conversation still go one at a time.
    pub fn off() -> Self {
        Pacing::new(Duration::ZERO, f64::INFINITY, 0.0, Duration::ZERO)
    }

    /// Time to type `text`, before the jitter: the base plus its characters at the typing speed, at most the cap.
    pub fn typing(&self, text: &str) -> Duration {
        let chars = text.trim().chars().count() as f64;
        (self.base + Duration::from_secs_f64(chars / self.chars_per_sec)).min(self.cap)
    }

    fn delay(&self, text: &str) -> Duration {
        let r = getrandom::u32().unwrap_or(u32::MAX / 2) as f64 / u32::MAX as f64;
        self.typing(text).mul_f64(1.0 + self.jitter * (2.0 * r - 1.0)).min(self.cap)
    }

    /// The slot of a conversation; slots nobody holds whose last send is older than the cap are dropped.
    fn slot(&self, key: String) -> Slot {
        let mut map = self.last.lock().expect("pacing");
        map.retain(|_, s| Arc::strong_count(s) > 1 || s.try_lock().is_ok_and(|at| at.is_some_and(|t| t.elapsed() < self.cap)));
        map.entry(key).or_default().clone()
    }

    /// Runs `send` once the previous send to `key` is over and the typing time of `text` has passed since it. Dropped
    /// while it waits (the client went away), nothing is sent. The time is kept whatever the outcome: a failed send may
    /// have gone out.
    pub async fn send<T>(&self, key: String, text: &str, send: impl Future<Output = Result<T>>) -> Result<T> {
        let slot = self.slot(key);
        let mut last = slot.lock().await;
        if let Some(at) = *last {
            let wait = self.delay(text).saturating_sub(at.elapsed());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        let r = send.await;
        *last = Some(Instant::now());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_time() {
        let p = Pacing::default();
        assert_eq!(p.typing("ok"), Duration::from_millis(2400));
        assert_eq!(p.typing(&"x".repeat(100)), Duration::from_secs(22));
        assert_eq!(p.typing(&"x".repeat(500)), Duration::from_secs(30));
        assert_eq!(Pacing::off().typing(&"x".repeat(500)), Duration::ZERO);
    }

    #[test]
    fn jitter_stays_within_bounds_and_cap() {
        let p = Pacing::default();
        for _ in 0..200 {
            let d = p.delay(&"x".repeat(100));
            assert!(d >= Duration::from_secs_f64(22.0 * 0.8) && d <= Duration::from_secs_f64(22.0 * 1.2), "{d:?}");
            assert!(p.delay(&"x".repeat(140)) <= Duration::from_secs(30));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_only_after_a_recent_send() {
        let p = Pacing::new(Duration::from_secs(2), 5.0, 0.0, Duration::from_secs(30));
        let start = Instant::now();
        p.send("a".into(), "first", async { Ok(()) }).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(10));
        p.send("a".into(), &"x".repeat(40), async { Ok(()) }).await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 10);
        p.send("b".into(), "other chat", async { Ok(()) }).await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 10);
    }
}
