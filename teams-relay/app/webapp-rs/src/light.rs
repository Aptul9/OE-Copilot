//! Light accounts (src/lib/light.ts): direct Microsoft sessions renew over HTTP in the light agent; refused sessions,
//! MCAS, and sign-ins asked by the owner get a bounded browser run with the existing profile, one account at a time.

use crate::appdb::{self, REFRESH_ASKED, REFRESH_HALTED, Slot};
use crate::checks::{SIGN_IN_WAIT, SIGNED_OUT, busy, health, light_sign_in};
use crate::control;
use crate::slots::{exclusive, slot_up};
use crate::state::LightSignIn;
use crate::web::{Res, now_ms};
use std::time::Duration;

pub const REFRESH_WAIT: i64 = 360;
pub const MIN_LIFE: f64 = 600.0;
const AFTER_OK: i64 = 600;
const AFTER_FAILED: i64 = 1800;
pub const BROWSER_WAIT: i64 = 90;
/// Automatic runs in a row without a sign-in, after which the slot waits for its owner
pub const MAX_FAILED_RUNS: i64 = 3;
/// A sign-in lost this soon after it was captured: the next ones would go the same way
pub const SHORT_SIGN_IN: f64 = 1200.0;

fn now() -> i64 {
    now_ms().div_euclid(1000)
}

fn report(n: i64, e: &crate::web::Error) {
    eprintln!("sign-in run of account {n}: {}", crate::slots::detail(e));
}

pub fn refresh_due(s: &Slot, sign: Option<&LightSignIn>, now: i64) -> bool {
    if s.light == 0 || s.stopped != 0 || s.relay != 0 || s.refreshing != 0 {
        return false;
    }
    if s.refresh_result == REFRESH_ASKED {
        return true;
    }
    if s.refresh_result == REFRESH_HALTED && sign.map_or(0.0, |x| x.at) <= s.refreshed as f64 {
        return false;
    }
    if !s.shared_account.is_empty() || sign.is_some_and(|x| x.broker == Some(true)) {
        return false;
    }
    if sign.is_some_and(|x| x.session == Some(true) && x.browser != Some(true) && !x.refused) {
        return false;
    }
    if s.refresh_result == "login" && sign.map_or(0.0, |x| x.at) <= s.refreshed as f64 {
        return false;
    }
    if s.refreshed != 0 && now - s.refreshed < if s.refresh_result == "ok" { AFTER_OK } else { AFTER_FAILED } {
        return false;
    }
    let Some(sign) = sign.filter(|x| x.at != 0.0 && !x.refused) else { return true };
    sign.expires_on - (now as f64) < 60.0
}

/// Why a due automatic run must not start: the last ones found no sign-in, or the last sign-in ended within
/// SHORT_SIGN_IN of its capture. A sign-in the owner asks for always runs.
pub fn halt_reason(s: &Slot, sign: Option<&LightSignIn>, now: i64) -> Option<String> {
    if s.refresh_result == REFRESH_ASKED {
        return None;
    }
    let at = sign.map_or(0.0, |x| x.at);
    if s.refresh_failures >= MAX_FAILED_RUNS && at <= s.refreshed as f64 {
        return Some(format!("{} sign-in runs in a row ended without a sign-in", s.refresh_failures));
    }
    if at != 0.0 && (now as f64) - at < SHORT_SIGN_IN {
        return Some(format!("signed out within {} min of the last sign-in", (SHORT_SIGN_IN / 60.0) as i64));
    }
    None
}

/// The owner asked for the sign-in of another light account: an automatic run gives it the browser.
pub fn asked_elsewhere(n: i64, slots: &[Slot]) -> bool {
    slots.iter().any(|s| s.slot != n && s.light != 0 && s.stopped == 0 && s.refresh_result == REFRESH_ASKED)
}

fn usable(sign: Option<&LightSignIn>, now: i64) -> bool {
    sign.is_some_and(|s| s.at != 0.0 && !s.refused && ((s.session == Some(true) && s.browser != Some(true)) || s.expires_on - now as f64 >= MIN_LIFE))
}

/// The browser of the account until a sign-in it captured holds MIN_LIFE (ok), Teams signed out (login), or nothing
/// in REFRESH_WAIT (failed); the light agent runs again after it.
pub async fn run_refresh(n: i64) -> Option<&'static str> {
    let begun = now();
    let started: Res<Result<bool, &'static str>> = exclusive(async {
        let Some(s) = appdb::slot_row(n)? else { return Ok(Ok(false)) };
        if s.stopped != 0 || s.light == 0 || busy(n) {
            return Ok(Ok(false));
        }
        if !s.shared_account.is_empty() || light_sign_in(n).is_some_and(|x| x.broker == Some(true)) {
            appdb::end_refresh(n, begun, None)?;
            return Ok(Ok(false));
        }
        appdb::begin_refresh(n, begun)?;
        if let Err(e) = slot_up(n).await {
            report(n, &e);
            if let Err(e) = control::light(n).await {
                report(n, &e);
            }
            appdb::end_refresh(n, now(), Some("failed"))?;
            return Ok(Err("failed"));
        }
        Ok(Ok(true))
    })
    .await;
    match started {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return None,
        Ok(Err(r)) => return Some(r),
        Err(e) => {
            report(n, &e);
            return None;
        }
    }
    let current = || appdb::slot_row(n).ok().flatten().is_some_and(|s| s.stopped == 0 && s.light != 0);
    let asked = || appdb::slot_row(n).ok().flatten().is_some_and(|s| s.refresh_result == REFRESH_ASKED);
    let mut result: Option<&'static str> = Some("failed");
    let mut signed_out_since = 0;
    let mut owner_seen = begun;
    loop {
        if !current() {
            result = None;
            break;
        }
        let sign = light_sign_in(n);
        if usable(sign.as_ref(), now()) && sign.as_ref().map_or(0.0, |x| x.at) >= begun as f64 {
            result = Some("ok");
            break;
        }
        let h = health(n);
        if h.as_ref().is_some_and(|h| h.ts >= begun as f64 && h.teams == "login") {
            if signed_out_since == 0 {
                signed_out_since = now();
            }
        } else {
            signed_out_since = 0;
        }
        if h.as_ref().is_some_and(|h| h.ts >= begun as f64 && h.in_use) {
            owner_seen = now();
        }
        let wait_sign_in = asked();
        if !wait_sign_in && appdb::list_slots().is_ok_and(|v| asked_elsewhere(n, &v)) {
            result = None;
            break;
        }
        if !wait_sign_in && signed_out_since != 0 && now() - signed_out_since >= SIGNED_OUT {
            result = Some("login");
            break;
        }
        if if wait_sign_in { now() - owner_seen >= SIGN_IN_WAIT } else { now() - begun >= REFRESH_WAIT } {
            if wait_sign_in && signed_out_since != 0 {
                result = Some("login");
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(2000)).await;
    }
    loop {
        let ended = exclusive(async {
            let s = appdb::slot_row(n).ok().flatten();
            if s.as_ref().is_some_and(|s| s.stopped == 0 && s.light != 0) {
                if busy(n) {
                    return false;
                }
                if let Err(e) = control::light(n).await {
                    report(n, &e);
                }
            }
            if s.is_some()
                && let Err(e) = appdb::end_refresh(n, now(), result)
            {
                report(n, &e);
            }
            true
        })
        .await;
        if ended {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2000)).await;
    }
    result
}

/// The browser of a light account, started on demand for its owner on the remote desktop: false when it did not
/// start in BROWSER_WAIT seconds.
pub async fn browser_on_demand(n: i64) -> Res<bool> {
    let Some(s) = appdb::slot_row(n)? else { return Ok(true) };
    if s.light == 0 || s.stopped != 0 {
        return Ok(true);
    }
    if s.refreshing == 0 {
        appdb::ask_refresh(n)?;
    }
    let until = now() + BROWSER_WAIT;
    while now() < until {
        match appdb::slot_row(n)? {
            Some(r) if r.light != 0 && r.stopped == 0 && r.refreshing == 0 => {}
            _ => return Ok(true),
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    Ok(false)
}

pub async fn run_due_refreshes() {
    let now = now();
    let Ok(mut slots) = appdb::list_slots() else { return };
    slots.sort_by_key(|s| s.refresh_result != REFRESH_ASKED);
    for s in slots {
        let sign = light_sign_in(s.slot);
        if !refresh_due(&s, sign.as_ref(), now) {
            continue;
        }
        if let Some(why) = halt_reason(&s, sign.as_ref(), now) {
            eprintln!("sign-in runs of account {} stopped: {why}; the next one waits for its owner", s.slot);
            if let Err(e) = appdb::halt_refresh(s.slot, now) {
                report(s.slot, &e);
            }
            continue;
        }
        run_refresh(s.slot).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(result: &str, failures: i64) -> Slot {
        Slot {
            slot: 11,
            owner_id: "u".into(),
            added: 0,
            stopped: 0,
            started: 0,
            check_every: 0,
            check_due: 0,
            checked: 0,
            check_result: String::new(),
            checking: 0,
            relay: 0,
            browser_off: 0,
            light: 1,
            refreshing: 0,
            refreshed: 0,
            refresh_result: result.into(),
            calls: 1,
            notify_mobile: 1,
            notify_desktop: 1,
            shared_account: String::new(),
            shared_region: String::new(),
            refresh_failures: failures,
        }
    }

    fn signed(at: f64) -> LightSignIn {
        LightSignIn { at, refused: true, ..LightSignIn::default() }
    }

    #[test]
    fn runs_stop_after_a_short_sign_in_or_too_many_failures_until_the_owner_asks() {
        let now = 1_000_000;
        assert_eq!(halt_reason(&slot("ok", 0), Some(&signed((now - 1199) as f64)), now).as_deref(), Some("signed out within 20 min of the last sign-in"));
        assert_eq!(halt_reason(&slot("ok", 0), Some(&signed((now - 1200) as f64)), now), None);
        assert_eq!(halt_reason(&slot("failed", 2), None, now), None);
        assert_eq!(halt_reason(&slot("failed", 3), None, now).as_deref(), Some("3 sign-in runs in a row ended without a sign-in"));
        assert_eq!(halt_reason(&slot(REFRESH_ASKED, 3), Some(&signed((now - 60) as f64)), now), None);
        assert!(!refresh_due(&slot(REFRESH_HALTED, 3), None, now));
        assert!(refresh_due(&slot(REFRESH_ASKED, 3), None, now));
        // the owner signed in by hand after the halt: renewals of that sign-in go on
        let mut halted = slot(REFRESH_HALTED, 3);
        halted.refreshed = now - 90_000;
        let later = signed((now - 86_400) as f64);
        assert!(refresh_due(&halted, Some(&later), now));
        assert_eq!(halt_reason(&halted, Some(&later), now), None);
    }

    #[test]
    fn an_automatic_run_gives_the_browser_to_a_sign_in_the_owner_asked_for() {
        let mut npo = slot(REFRESH_ASKED, 0);
        npo.slot = 1;
        let serco = slot("failed", 1);
        assert!(asked_elsewhere(11, &[npo.clone(), serco.clone()]));
        assert!(!asked_elsewhere(1, &[npo.clone(), serco.clone()]));
        npo.stopped = 1;
        assert!(!asked_elsewhere(11, &[npo, serco]));
    }
}
