//! Teams calls without a browser and without Microsoft's JavaScript (in place of calling-live-host.mjs, which ran the
//! calling stack of Teams web in Node): the signaling of Teams reimplemented from a trace of that stack, the media over
//! webrtc-rs or, in a build with the feature, libwebrtc. One worker per account, run by the light host on the IPC channel of fork as the Node worker was.

pub mod bridge;
pub mod codec;
pub mod join;
pub mod media;
pub mod meeting;
pub mod renegotiation;
pub mod report;
pub mod sdp;
pub mod serve;
pub mod signaling;
pub mod trouter;

#[cfg(all(test, feature = "libwebrtc"))]
mod gate;
#[cfg(all(test, feature = "libwebrtc"))]
mod testkit;

pub use crate::agent::{Fail, R};

use codec::{FRAME_20, RATE, dominant_notes, melody_frame, melody_heard};
use serde_json::{Value, json};
use signaling::{Account, CallLinks, Conversation, ECHO_BOT, EarlyAnswers, Endpoint, Event, event_of, relay, uuid};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// What `--check` reports for the environment `env` gives: the codecs load, `CALLING_MEDIA` resolves to a backend this
/// build has and, in a build with libwebrtc, a peer connection factory is created. With `panic_probe` (never on a plain
/// check) a deliberate panic is caught, which shows that the binary unwinds. The code is 0, 1 when a codec or the factory
/// fails, 2 when the setting is invalid or names a backend that is not built.
pub fn check_with(env: &dyn Fn(&str) -> Option<String>, panic_probe: bool) -> (Value, i32) {
    let mut backends = vec!["webrtc-rs"];
    if cfg!(feature = "libwebrtc") {
        backends.push("libwebrtc");
    }
    let refused = |error: &str| (json!({ "calling": "check", "ok": false, "backends": backends, "panic": "not probed", "error": error }), 2);
    let backend = match media::Backend::of(env("CALLING_MEDIA").as_deref()) {
        Ok(b) if backends.contains(&b.name()) => b,
        Ok(_) => return refused("libwebrtc backend not built"),
        Err(e) => return refused(&e),
    };
    let codecs = codec::OpusCodec::new().is_ok() && codec::Codec::of("G722").is_some();
    let factory = media::native_factory_ok();
    let panic = if panic_probe && cfg!(feature = "libwebrtc") { media::unwind_probe() } else { "not probed" };
    let ok = codecs && factory;
    (json!({ "calling": "check", "ok": ok, "backend": backend.name(), "backends": backends, "panic": panic }), if ok { 0 } else { 1 })
}

/// `check_with` for the environment of this process.
pub fn check(panic_probe: bool) -> (Value, i32) {
    check_with(&|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned()), panic_probe)
}

/// One call from the account of `discovery` to `peer` (Microsoft's test-call service by default): the melody goes out,
/// what comes back is listened to for it. A line of JSON per step on stdout, the outcome at the end.
pub async fn echo(discovery: &Value, peer: Option<&str>, seconds: u64) -> R<Value> {
    let t0 = Instant::now();
    let step = |name: &str, extra: Value| {
        let mut v = json!({ "t": t0.elapsed().as_millis() as u64, "step": name });
        if let (Value::Object(m), Value::Object(x)) = (&mut v, extra) {
            m.extend(x);
        }
        println!("{v}");
    };
    let account = Account::of(discovery, "TeamsRelay")?;
    let http = signaling::http();
    let r = relay(&http, &account).await?;
    step("relay", json!({ "turn": r.fqdn, "allocating": r.udp_host }));
    let (e, mut requests, _links) = Endpoint::start(account).await?;
    step("registered", json!({ "surl": url::Url::parse(&e.trouter.surl()).ok().and_then(|u| u.host_str().map(String::from)) }));
    let (speaker, mut heard) = mpsc::unbounded_channel::<Vec<i16>>();
    let outcome = async {
        let backend = media::Backend::from_env().map_err(Fail::Other)?;
        let media = media::Media::new(backend, media::relay_servers(&r), speaker).await?;
        let offer = media.offer().await?;
        step("offer", json!({ "bytes": offer.len() }));
        let links = CallLinks::new(&e);
        let conv = Conversation::create(&e, &links, &[json!({ "id": peer.unwrap_or(ECHO_BOT), "participantId": uuid() })], &offer).await?;
        step("created", json!({ "links": conv.links.len() }));
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut accepted: Option<Instant> = None;
        let mut early = EarlyAnswers::default();
        let mut ended = None;
        let mut muted_at = None;
        let mut sample = 0u64;
        while Instant::now() < deadline && ended.is_none() {
            let Ok(Some(req)) = tokio::time::timeout(Duration::from_millis(500), requests.recv()).await else {
                // 10 s after the answer: muted for 4 s, as the Node host tested it
                if accepted.is_some_and(|at| at.elapsed() > Duration::from_secs(10)) && muted_at.is_none() {
                    conv.set_muted(&e, true).await?;
                    media.muted.store(true, Ordering::Relaxed);
                    muted_at = Some(Instant::now());
                    step("muted", json!({}));
                }
                if let Some(at) = muted_at
                    && at.elapsed() > Duration::from_secs(4)
                    && media.muted.load(Ordering::Relaxed)
                {
                    conv.set_muted(&e, false).await?;
                    media.muted.store(false, Ordering::Relaxed);
                    step("unmuted", json!({}));
                }
                continue;
            };
            let ev = event_of(&req);
            let body = if matches!(ev, Event::Accepted { .. }) { CallLinks::acknowledgement(&e).to_string() } else { String::new() };
            e.trouter.answer(&req, 200, &body);
            step("callback", json!({ "name": req.name() }));
            match ev {
                Event::MediaAnswer { endpoint, answer, ack } => {
                    early.add(&endpoint, &answer);
                    let status = conv.acknowledge_media(&e, &ack).await?;
                    step("media-answer", json!({ "endpoint": endpoint, "acknowledged": status }));
                }
                Event::Accepted { by, endpoint, answer } => {
                    let answer = early.of_acceptance(&endpoint, &answer);
                    media.answer(&answer).await?;
                    accepted = Some(Instant::now());
                    step("accepted", json!({ "by": by, "endpoint": endpoint, "codec": media.sending() }));
                    media.start_sending(Box::new(move || {
                        let mut f = vec![0i16; FRAME_20];
                        melody_frame(sample, &mut f);
                        sample += FRAME_20 as u64;
                        f
                    }));
                }
                Event::Ended(why) => ended = Some(why),
                _ => {}
            }
        }
        let local_hangup = ended.is_none();
        if local_hangup {
            conv.leave(&e).await?;
            step("left", json!({}));
        }
        let state = format!("{:?}", media.state());
        let codec = media.sending();
        let pair = media.selected_pair().await;
        media.close().await;
        let c = &media.counters;
        Ok::<Value, Fail>(json!({
            "accepted": accepted.is_some(), "ended": ended, "localHangup": local_hangup, "state": state, "codec": codec, "pair": pair,
            "sent": c.sent.load(Ordering::Relaxed), "received": c.received.load(Ordering::Relaxed), "undecoded": c.undecoded.load(Ordering::Relaxed),
        }))
    }
    .await;
    e.stop().await;
    let mut pcm = vec![];
    while let Ok(f) = heard.try_recv() {
        pcm.extend(f);
    }
    let values: Vec<f64> = pcm.iter().map(|&v| f64::from(v)).collect();
    let notes = dominant_notes(&values, f64::from(RATE));
    let mut out = outcome?;
    out["heardSeconds"] = json!(pcm.len() as f64 / f64::from(RATE));
    out["melodyHeard"] = json!(melody_heard(&notes, 4));
    out["notesHeard"] = json!(notes.iter().filter(|n| **n != 0.0).count());
    step("done", out.clone());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::media::DEFAULT_BACKEND;
    use super::*;

    fn check_in(media: Option<&str>, probe: bool) -> (Value, i32) {
        let media = media.map(String::from);
        check_with(&move |k| (k == "CALLING_MEDIA").then(|| media.clone()).flatten(), probe)
    }

    #[test]
    fn check_resolves_the_backend_from_the_environment_it_is_given() {
        let (v, code) = check_in(None, false);
        assert_eq!((v["backend"].as_str(), code, v["ok"].as_bool(), v["panic"].as_str()), (Some(DEFAULT_BACKEND.name()), 0, Some(true), Some("not probed")));
        let (v, code) = check_in(Some("webrtc-rs"), false);
        assert_eq!((v["backend"].as_str(), code), (Some("webrtc-rs"), 0));
        let (v, code) = check_in(Some("libwebrtc"), false);
        if cfg!(feature = "libwebrtc") {
            assert_eq!((v["backend"].as_str(), code), (Some("libwebrtc"), 0));
        } else {
            assert_eq!((v["ok"].as_bool(), code, v["error"].as_str()), (Some(false), 2, Some("libwebrtc backend not built")));
        }
    }

    #[test]
    fn an_invalid_setting_fails_the_check_with_exit_2() {
        let (v, code) = check_in(Some("gstreamer"), false);
        assert_eq!((v["ok"].as_bool(), code), (Some(false), 2));
        assert!(v["error"].as_str().unwrap().contains("webrtc-rs, libwebrtc"));
        assert!(v["backends"].as_array().unwrap().iter().any(|b| b == "webrtc-rs"));
    }
}
