//! A file of a chat, downloaded by a light account: Graph is asked, with the account's own sign-in, for the item behind
//! the sharing link, then the address that item gives is read without a token, a range at a time, straight to disk.

use super::drive::{Pace, retry_after, wait_for};
use super::share::share_id;
use crate::agent::http::{Response, send_labeled};
use crate::agent::run::Light;
use crate::agent::token::GRAPH;
use crate::agent::web::media::{download_file, is_share_point_url};
use crate::agent::{Fail, text_of, warn};
use crate::uploads::{NO_ROOM, Part, free_space, has_room};
use serde_json::Value;
use std::io::Write;

const CHUNK: usize = 8 * 1024 * 1024;

pub fn pace() -> Pace {
    Pace { chunk: CHUNK, ..Pace::default() }
}

const API: &str = "https://graph.microsoft.com/v1.0";
pub const SHARED: &str = "A shared account cannot download files.";
pub const LINK: &str = "This link cannot be downloaded here: open it in Teams.";
pub const DENIED: &str = "Microsoft refused this account access to the file.";
pub const GONE: &str = "The file is no longer there.";
pub const FAILED: &str = "Microsoft did not give the file.";
const DISK: &str = "The server could not write the file.";
const SIGN_IN: &str = "The Teams sign-in of this account is not working now: try again in a few minutes.";

fn refused(status: u16) -> &'static str {
    match status {
        401 | 403 => DENIED,
        404 => GONE,
        _ => FAILED,
    }
}

/// One GET, tried again after no answer, a 429 or a 5xx.
async fn get(l: &Light, label: &'static str, url: &str, headers: Vec<(&'static str, String)>, pace: &Pace) -> Result<Response, &'static str> {
    let mut retry = 0;
    loop {
        let r = send_labeled(&l.http, label, "GET", url, headers.clone(), vec![], 60_000).await;
        if let Ok(r) = &r
            && r.status != 429
            && r.status < 500
        {
            return Ok(r.clone());
        }
        if retry >= pace.backoff.len() {
            return Err(FAILED);
        }
        tokio::time::sleep(wait_for(pace, retry, r.ok().as_ref().and_then(retry_after))).await;
        retry += 1;
    }
}

/// The size of the file behind a link and the address that gives its bytes.
async fn item(l: &Light, url: &str, pace: &Pace) -> Result<(u64, String), &'static str> {
    let token = l.token.access_token(GRAPH).await.map_err(|e| {
        if matches!(e, Fail::SignedOut(_)) {
            l.signed_out.set(true);
        }
        warn("cmd", &text_of(&e), &[("type", "download".into())]);
        SIGN_IN
    })?;
    let at = format!("{API}/shares/{}/driveItem", share_id(url));
    let r = get(l, "download-item", &at, vec![("Authorization", format!("Bearer {token}"))], pace).await?;
    if r.status != 200 {
        return Err(refused(r.status));
    }
    let v: Value = serde_json::from_slice(&r.body).map_err(|_| FAILED)?;
    if !v["file"].is_object() {
        return Err(LINK);
    }
    match (v["size"].as_u64(), v["@microsoft.graph.downloadUrl"].as_str().filter(|u| is_share_point_url(u))) {
        (Some(size), Some(from)) => Ok((size, from.to_string())),
        _ => Err(FAILED),
    }
}

/// Writes the file behind `url` to the files folder of the slot, under the name the browser agent gives it, and returns
/// that name. `report` is told how much of it is there, 0 to 100. A failure is a sentence the page shows.
pub async fn fetch(l: &Light, url: &str, name: &str, pace: &Pace, report: impl Fn(u8)) -> Result<String, &'static str> {
    if l.config.shared_broker.is_some() {
        return Err(SHARED);
    }
    if !is_share_point_url(url) {
        return Err(LINK);
    }
    let dir = &l.config.files_dir;
    let file = download_file(url, name);
    let target = dir.join(&file);
    if target.exists() {
        return Ok(file);
    }
    std::fs::create_dir_all(dir).map_err(|_| DISK)?;
    // one download runs at a time: a `.part` file still there is one a stopped process left
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "part") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let (size, mut from) = item(l, url, pace).await?;
    if !has_room(free_space(dir), size) {
        return Err(NO_ROOM);
    }
    let part = Part(dir.join(format!("{file}.part")));
    let mut out = std::fs::File::create(&part.0).map_err(|_| DISK)?;
    let (mut at, mut renewed) = (0u64, false);
    while at < size {
        let end = (at + pace.chunk as u64).min(size) - 1;
        let r = get(l, "download-range", &from, vec![("Range", format!("bytes={at}-{end}"))], pace).await?;
        // the address holds its own permission, which runs out: the item gives a new one
        if matches!(r.status, 401 | 403 | 404) && !renewed {
            let (now, next) = item(l, url, pace).await?;
            if now != size {
                return Err(FAILED);
            }
            (from, renewed) = (next, true);
            continue;
        }
        let ranged = r.status == 206 && r.header("content-range") == Some(format!("bytes {at}-{end}/{size}").as_str());
        if !(ranged || r.status == 200 && at == 0 && end + 1 == size) {
            return Err(refused(r.status));
        }
        if r.body.len() as u64 != end + 1 - at {
            return Err(FAILED);
        }
        out.write_all(&r.body).map_err(|_| DISK)?;
        (at, renewed) = (end + 1, false);
        report((at as u128 * 100 / size as u128) as u8);
    }
    std::fs::rename(&part.0, &target).map_err(|_| DISK)?;
    Ok(file)
}
