//! The upload of a file to the `Microsoft Teams Chat Files` folder of the account's own OneDrive: a free name, one upload
//! session, ranges in order. Graph calls carry the access token; the upload URL is a secret of its own and every
//! request to it goes out without one. Nothing here logs, and an error holds only a status or a fixed word, never a URL.
//! Every request ends by the deadline, and an item that was completed is recorded for the caller before it is checked.

use super::{FR, FileFail, Reason};
use crate::agent::http::{Http, Response, json_or_empty, send_labeled};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const GRAPH: &str = "https://graph.microsoft.com/v1.0";

/// The folder Teams keeps the files of its chats in.
pub const CHAT_FILES: &str = "Microsoft Teams Chat Files";

/// A range of an upload: ten times 327,680 bytes.
pub const CHUNK: usize = 3_276_800;

/// Names tried for one file, the plain one included.
const PROBES: usize = 50;
const MAX_UNITS: usize = 255;
const MAX_EXT: usize = 64;
const CALL: Duration = Duration::from_secs(15);
const RANGE: Duration = Duration::from_secs(60);
const DELETE: Duration = Duration::from_secs(10);
const MAX_AFTER: Duration = Duration::from_secs(30);

/// The size of a range and the waits before each retry of a failed one; the number of retries is the length of the list.
#[derive(Clone, Debug)]
pub struct Pace {
    pub chunk: usize,
    pub backoff: Vec<Duration>,
}

impl Default for Pace {
    fn default() -> Self {
        Pace { chunk: CHUNK, backoff: vec![Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)] }
    }
}

/// The bytes of one upload, read a range at a time: a large file is never whole in memory.
pub trait Source {
    fn size(&self) -> usize;
    /// The bytes from `at` to `end`, both included.
    fn part(&self, at: usize, end: usize) -> std::io::Result<Vec<u8>>;
}

impl<T: AsRef<[u8]> + ?Sized> Source for T {
    fn size(&self) -> usize {
        self.as_ref().len()
    }

    fn part(&self, at: usize, end: usize) -> std::io::Result<Vec<u8>> {
        Ok(self.as_ref()[at..=end].to_vec())
    }
}

/// What uploads have made, owned by the caller outside the timed block: the confirmed items and the upload sessions
/// still open. A session is open from its creation until the last range answers, the session is confirmed gone or its
/// DELETE is answered, so a timeout or a dropped `upload` future leaves exactly the session that was in flight, which
/// `cancel_open` closes in the caller's own cleanup budget. Nothing runs in the background.
#[derive(Clone, Default)]
pub struct Progress(Rc<RefCell<Made>>, Option<Rc<Report>>);

/// The bytes of all the files of a send, and who is told how many of each hundred are up.
struct Report {
    total: usize,
    tell: Box<dyn Fn(u8)>,
}

#[derive(Default)]
struct Made {
    items: Vec<Uploaded>,
    open: Vec<String>,
}

/// Counts only: an upload URL is a secret.
impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let m = self.0.borrow();
        write!(f, "Progress {{ items: {}, open: {} }}", m.items.len(), m.open.len())
    }
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    /// As `new`, telling `tell` the share of `total` bytes Microsoft has accepted, 0 to 100.
    pub fn reporting(total: usize, tell: impl Fn(u8) + 'static) -> Self {
        Progress(Rc::default(), Some(Rc::new(Report { total, tell: Box::new(tell) })))
    }

    /// `n` bytes of the file going up now are accepted; the files made before it count whole.
    fn accepted(&self, n: usize) {
        if let Some(r) = &self.1 {
            let done = self.0.borrow().items.iter().map(|i| i.size).sum::<usize>().saturating_add(n);
            (r.tell)((done.min(r.total) as u128 * 100 / r.total.max(1) as u128) as u8);
        }
    }

    /// The items whose last range answered, in order, including one whose check failed.
    pub fn made(&self) -> Vec<Uploaded> {
        self.0.borrow().items.clone()
    }

    /// How many upload sessions are not closed.
    pub fn open(&self) -> usize {
        self.0.borrow().open.len()
    }

    fn begin(&self, url: &str) {
        self.0.borrow_mut().open.push(url.to_string());
    }

    /// The session is over without a request: confirmed gone, or consumed by the answer of its last range.
    fn settle(&self, url: &str, item: Option<Uploaded>) {
        let mut m = self.0.borrow_mut();
        m.open.retain(|u| u != url);
        m.items.extend(item);
    }

    /// DELETE on the upload URL, without a token; the session is closed when the answer is a success or a 404.
    async fn close(&self, http: &Http, url: &str, deadline: Instant) -> bool {
        let closed = matches!(call(http, Req::new("DELETE", url, "upload-cancel"), DELETE, deadline).await, Ok(r) if r.ok() || r.status == 404);
        if closed {
            self.settle(url, None);
        }
        closed
    }

    /// Cancels every session still open, each by its own DELETE of at most 10 s and all by `deadline`; the number
    /// left open is returned. The caller's cleanup phase budgets it together with the deletes of `made()`.
    pub async fn cancel_open(&self, http: &Http, deadline: Instant) -> usize {
        let urls = self.0.borrow().open.clone();
        for url in urls {
            self.close(http, &url, deadline).await;
        }
        self.open()
    }
}

/// An item as the last range of its upload answered; every field but `web_dav_url` is empty or zero when the answer
/// lacked it, which `upload` reports as a failure after recording the item.
#[derive(Clone, Debug, PartialEq)]
pub struct Uploaded {
    pub drive_id: String,
    pub item_id: String,
    pub name: String,
    pub web_url: String,
    pub web_dav_url: Option<String>,
    pub etag_guid: String,
    pub size: usize,
}

pub(crate) fn units(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest start of `s` of at most `max` UTF-16 units, cut between characters.
pub(crate) fn cut(s: &str, max: usize) -> &str {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        n += c.len_utf16();
        if n > max {
            return &s[..i];
        }
    }
    s
}

/// The stem and the extension (with its dot); a leading dot or a very long tail is no extension.
pub(crate) fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() && units(&name[i..]) <= MAX_EXT => name.split_at(i),
        _ => (name, ""),
    }
}

fn unsafe_char(c: char) -> bool {
    c.is_control() || "\\/:*?\"<>|".contains(c) || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// A name OneDrive accepts: no reserved character, no trailing dot or space, at most 255 UTF-16 units with the
/// extension kept, `file` when nothing is left.
pub fn clean_name(name: &str) -> String {
    let replaced: String = name.chars().map(|c| if unsafe_char(c) { '_' } else { c }).collect();
    let trimmed = replaced.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    let (stem, ext) = split(trimmed);
    let stem = cut(stem, MAX_UNITS - units(ext)).trim_end_matches(['.', ' ']);
    let mut out = if stem.is_empty() { format!("file{ext}") } else { format!("{stem}{ext}") };
    out = out.replace("_vti_", "_vti-");
    if let Some(rest) = out.strip_prefix("~$") {
        out = format!("__{rest}");
    }
    let head = out.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(head.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (head.len() == 4 && (head.starts_with("COM") || head.starts_with("LPT")) && head.as_bytes()[3].is_ascii_digit());
    if device || out.eq_ignore_ascii_case(".lock") || out.eq_ignore_ascii_case("desktop.ini") {
        out = format!("_{out}");
    }
    let (stem, ext) = split(&out);
    format!("{}{ext}", cut(stem, MAX_UNITS - units(ext)))
}

/// `name` with a number before its extension, within the limit: `a.pdf`, 1 gives `a 1.pdf`; 0 is the name itself.
pub fn numbered(name: &str, n: usize) -> String {
    if n == 0 {
        return name.to_string();
    }
    let (stem, ext) = split(name);
    let tag = format!(" {n}");
    let stem = cut(stem, MAX_UNITS.saturating_sub(units(ext) + units(&tag))).trim_end_matches(['.', ' ']);
    format!("{}{tag}{ext}", if stem.is_empty() { "file" } else { stem })
}

/// The GUID of an eTag of a drive item: `"{G},3"`, quoted or not.
pub fn etag_guid(etag: &str) -> Option<String> {
    let inner = etag.trim().trim_start_matches("W/").trim_matches('"').strip_prefix('{')?.split_once('}')?.0;
    (!inner.is_empty() && inner.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then(|| inner.to_string())
}

/// The inclusive byte ranges of an upload, contiguous, all but the last `chunk` long.
pub fn ranges(total: usize, chunk: usize) -> Vec<(usize, usize)> {
    if total == 0 || chunk == 0 {
        return vec![];
    }
    (0..total).step_by(chunk).map(|a| (a, (a + chunk).min(total) - 1)).collect()
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn folder_url() -> String {
    format!("{GRAPH}/me/drive/root:/{}", enc(CHAT_FILES))
}

fn fail(detail: impl Into<String>) -> FileFail {
    FileFail::new(Reason::Upload, detail)
}

fn status(s: u16) -> FileFail {
    fail(format!("status {s}"))
}

/// A request that got no answer.
enum Miss {
    Deadline,
    Net,
}

fn miss(m: Miss) -> FileFail {
    fail(match m {
        Miss::Deadline => "deadline",
        Miss::Net => "network",
    })
}

fn left(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

/// A request; only one with a token carries `Authorization`. The label names it in logs and failures: its URL is an upload
/// URL or holds the name of a file.
#[derive(Clone)]
struct Req<'a> {
    method: &'static str,
    url: &'a str,
    label: &'static str,
    token: Option<&'a str>,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl<'a> Req<'a> {
    fn new(method: &'static str, url: &'a str, label: &'static str) -> Self {
        Req { method, url, label, token: None, headers: vec![], body: vec![] }
    }

    fn graph(self, token: &'a str) -> Self {
        Req { token: Some(token), ..self }
    }

    fn json(mut self, body: &Value) -> Self {
        self.headers.push(("Content-Type", "application/json".into()));
        Req { body: body.to_string().into_bytes(), ..self }
    }

    fn header(mut self, name: &'static str, value: String) -> Self {
        self.headers.push((name, value));
        self
    }

    fn body(self, body: Vec<u8>) -> Self {
        Req { body, ..self }
    }
}

/// One request that ends by `own` or the deadline, whichever is first, even if the transport never answers.
async fn call(http: &Http, req: Req<'_>, own: Duration, deadline: Instant) -> Result<Response, Miss> {
    let limit = own.min(left(deadline).ok_or(Miss::Deadline)?);
    let mut headers = req.headers;
    if let Some(t) = req.token {
        headers.push(("Authorization", format!("Bearer {t}")));
    }
    match tokio::time::timeout(limit, send_labeled(http, req.label, req.method, req.url, headers, req.body, limit.as_millis().max(1) as u64)).await {
        Ok(Ok(r)) => Ok(r),
        _ if left(deadline).is_none() => Err(Miss::Deadline),
        _ => Err(Miss::Net),
    }
}

/// The seconds a 429 or a 503 asks to wait, at most 30 s.
pub(super) fn retry_after(r: &Response) -> Option<Duration> {
    if !matches!(r.status, 429 | 503) {
        return None;
    }
    r.header("retry-after")?.trim().parse::<u64>().ok().map(|s| Duration::from_secs(s).min(MAX_AFTER))
}

/// Whether a failure is worth another try (no answer, a 429 or a 5xx), and the wait the server asked for.
fn retryable(r: &Result<Response, Miss>) -> Option<Option<Duration>> {
    match r {
        Err(Miss::Net) => Some(None),
        Ok(r) if r.status == 429 || (500..600).contains(&r.status) => Some(retry_after(r)),
        _ => None,
    }
}

/// The wait before retry number `retry`: the back-off entry, or the server's wait when that is longer.
pub(super) fn wait_for(pace: &Pace, retry: usize, after: Option<Duration>) -> Duration {
    pace.backoff.get(retry).copied().unwrap_or_default().max(after.unwrap_or_default())
}

/// Sleeps before a retry; false when the deadline would pass first.
async fn pause(pace: &Pace, retry: usize, after: Option<Duration>, deadline: Instant) -> bool {
    let d = wait_for(pace, retry, after);
    match left(deadline) {
        Some(l) if d < l => {
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            true
        }
        _ => false,
    }
}

/// A call retried through the back-off list while it gets no answer, a 429 or a 5xx; the last answer is returned.
async fn retrying(http: &Http, pace: &Pace, deadline: Instant, req: Req<'_>) -> FR<Response> {
    let mut retry = 0;
    loop {
        let r = call(http, req.clone(), CALL, deadline).await;
        match retryable(&r) {
            Some(after) if retry < pace.backoff.len() => {
                if !pause(pace, retry, after, deadline).await {
                    return Err(fail("deadline"));
                }
                retry += 1;
            }
            _ => return r.map_err(miss),
        }
    }
}

enum Found {
    Folder,
    NotFolder,
    Missing,
}

async fn lookup(http: &Http, token: &str, pace: &Pace, deadline: Instant) -> FR<Found> {
    let url = format!("{}?$select=id,folder", folder_url());
    let r = retrying(http, pace, deadline, Req::new("GET", &url, "drive-folder").graph(token)).await?;
    match r.status {
        200 if json_or_empty(&r)["folder"].is_object() => Ok(Found::Folder),
        200 => Ok(Found::NotFolder),
        404 => Ok(Found::Missing),
        s => Err(status(s)),
    }
}

async fn ensure(http: &Http, token: &str, pace: &Pace, deadline: Instant) -> FR<()> {
    match lookup(http, token, pace, deadline).await? {
        Found::Folder => return Ok(()),
        Found::NotFolder => return Err(fail("not-folder")),
        Found::Missing => {}
    }
    let body = json!({"name": CHAT_FILES, "folder": {}, "@microsoft.graph.conflictBehavior": "fail"});
    let url = format!("{GRAPH}/me/drive/root/children");
    let r = retrying(http, pace, deadline, Req::new("POST", &url, "drive-folder").graph(token).json(&body)).await?;
    match r.status {
        200 | 201 => Ok(()),
        409 => match lookup(http, token, pace, deadline).await? {
            Found::Folder => Ok(()),
            _ => Err(fail("folder")),
        },
        s => Err(status(s)),
    }
}

/// The folder exists afterwards: an existing one is left as it is, a missing one is created once, a file of that name
/// is a refusal.
pub async fn ensure_folder(http: &Http, token: &str, deadline: Instant) -> FR<()> {
    ensure(http, token, &Pace::default(), deadline).await
}

/// The first number from `n` whose name is free, probing at most `PROBES` names for the whole upload.
async fn free_number(http: &Http, token: &str, base: &str, mut n: usize, probed: &mut usize, pace: &Pace, deadline: Instant) -> FR<usize> {
    while *probed < PROBES {
        let url = format!("{}/{}?$select=id", folder_url(), enc(&numbered(base, n)));
        let r = retrying(http, pace, deadline, Req::new("GET", &url, "drive-probe").graph(token)).await?;
        *probed += 1;
        match r.status {
            404 => return Ok(n),
            200 => n += 1,
            s => return Err(status(s)),
        }
    }
    Err(fail("names"))
}

/// An absolute `https` URL with a host and no credentials.
fn https(u: &str) -> bool {
    url::Url::parse(u).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some() && u.username().is_empty() && u.password().is_none())
}

/// Why the ranges of a session did not end in an item.
enum Stop {
    Taken,
    Expired,
    Lost,
    NoFolder,
    Fail(FileFail),
}

async fn open(http: &Http, token: &str, name: &str, pace: &Pace, deadline: Instant) -> Result<String, Stop> {
    let url = format!("{}/{}:/createUploadSession", folder_url(), enc(name));
    let body = json!({"item": {"@microsoft.graph.conflictBehavior": "fail"}});
    let r = retrying(http, pace, deadline, Req::new("POST", &url, "drive-session").graph(token).json(&body)).await.map_err(Stop::Fail)?;
    match r.status {
        200 => match json_or_empty(&r)["uploadUrl"].as_str() {
            Some(u) if https(u) => Ok(u.to_string()),
            _ => Err(Stop::Fail(fail("session"))),
        },
        409 => Err(Stop::Taken),
        404 => Err(Stop::NoFolder),
        s => Err(Stop::Fail(status(s))),
    }
}

/// The offset a session asks for next: the start of its first expected range.
fn next_start(r: &Response) -> Option<usize> {
    let v = json_or_empty(r);
    v["nextExpectedRanges"].get(0)?.as_str()?.split('-').next()?.parse().ok()
}

/// The ranges, in order, resumed from the session's status after a failure. Every request goes to the upload URL
/// without a token. A failure counts until a range beyond all earlier ones is accepted, so the loop ends: by the
/// retries, by the deadline, or by the last range. The bool is whether the answer came for the last range. Once a PUT of
/// the last range got no clear answer the session may be complete, and a 404 of that session from then on, on a status
/// check or a range, is `Lost` whatever happened in between.
async fn put_all<S: Source + ?Sized>(http: &Http, url: &str, data: &S, pace: &Pace, deadline: Instant, progress: &Progress) -> Result<(Response, bool), Stop> {
    let total = data.size();
    let retries = pace.backoff.len();
    let (mut at, mut best, mut fails) = (0usize, 0usize, 0usize);
    let (mut after, mut resync, mut maybe_done) = (None, false, false);
    loop {
        if fails > retries {
            return Err(Stop::Fail(fail("range")));
        }
        if fails > 0 && !pause(pace, fails - 1, after.take(), deadline).await {
            return Err(Stop::Fail(fail("deadline")));
        }
        if resync {
            match call(http, Req::new("GET", url, "upload-status"), CALL, deadline).await {
                Err(Miss::Deadline) => return Err(Stop::Fail(fail("deadline"))),
                Err(Miss::Net) => fails += 1,
                Ok(r) => match r.status {
                    200 => match next_start(&r) {
                        Some(o) if o < total && o % pace.chunk == 0 => {
                            at = o;
                            resync = false;
                        }
                        _ => fails += 1,
                    },
                    404 if maybe_done => return Err(Stop::Lost),
                    404 => return Err(Stop::Expired),
                    429 | 500..=599 => {
                        after = retry_after(&r);
                        fails += 1;
                    }
                    s => return Err(Stop::Fail(status(s))),
                },
            }
            if resync {
                continue;
            }
        }
        let end = (at + pace.chunk).min(total) - 1;
        let last = end + 1 == total;
        let part = data.part(at, end).map_err(|_| Stop::Fail(fail("input")))?;
        let req = Req::new("PUT", url, "upload-range")
            .header("Content-Range", format!("bytes {at}-{end}/{total}"))
            .header("Content-Type", "application/octet-stream".into())
            .body(part);
        match call(http, req, RANGE, deadline).await {
            Err(Miss::Deadline) => return Err(Stop::Fail(fail("deadline"))),
            Err(Miss::Net) => {
                (fails, resync) = (fails + 1, true);
                maybe_done |= last;
            }
            Ok(r) => match r.status {
                200 | 201 => {
                    progress.accepted(end + 1);
                    return Ok((r, last));
                }
                202 => match next_start(&r) {
                    Some(o) if o == end + 1 && o < total => {
                        at = o;
                        if o > best {
                            (best, fails) = (o, 0);
                            progress.accepted(o);
                        }
                    }
                    _ => (fails, resync) = (fails + 1, true),
                },
                404 if maybe_done => return Err(Stop::Lost),
                404 => return Err(Stop::Expired),
                409 if maybe_done => return Err(Stop::Lost),
                409 => return Err(Stop::Taken),
                416 => {
                    (fails, resync) = (fails + 1, true);
                    maybe_done |= last;
                }
                429 | 500..=599 => {
                    (fails, resync, after) = (fails + 1, true, retry_after(&r));
                    maybe_done |= last;
                }
                s => return Err(Stop::Fail(status(s))),
            },
        }
    }
}

/// Records the item of a finished upload before checking it; the check wants every field and the size of the data.
fn finish(r: &Response, last: bool, size: usize, url: &str, progress: &Progress) -> FR<()> {
    let v = json_or_empty(r);
    let text = |p: &Value| p.as_str().unwrap_or("").to_string();
    let id = text(&v["id"]);
    if id.is_empty() {
        progress.settle(url, None);
        return Err(fail("item"));
    }
    let item = Uploaded {
        drive_id: text(&v["parentReference"]["driveId"]),
        item_id: id,
        name: text(&v["name"]),
        web_url: text(&v["webUrl"]),
        web_dav_url: v["webDavUrl"].as_str().map(str::to_string),
        etag_guid: v["eTag"].as_str().and_then(etag_guid).unwrap_or_default(),
        size: v["size"].as_u64().unwrap_or(0) as usize,
    };
    let whole = last && item.size == size && ![&item.drive_id, &item.name, &item.web_url, &item.etag_guid].iter().any(|s| s.is_empty());
    progress.settle(url, Some(item));
    if whole { Ok(()) } else { Err(fail("item")) }
}

/// Uploads `data` under the first free numbered form of `name`; an existing item is never replaced. The item is
/// recorded in `progress` as soon as the last range answers, before its fields are checked, and that answer closes the
/// session. A failed session is cancelled, and one that cannot be cancelled by the deadline stays open in `progress`.
pub async fn upload<S: Source + ?Sized>(http: &Http, token: &str, name: &str, data: &S, pace: &Pace, deadline: Instant, progress: &Progress) -> FR<()> {
    if data.size() == 0 {
        return Err(FileFail::new(Reason::Empty, "empty"));
    }
    let base = clean_name(name);
    let (mut n, mut probed, mut restarted, mut folder) = (0usize, 0usize, false, false);
    loop {
        n = free_number(http, token, &base, n, &mut probed, pace, deadline).await?;
        let url = match open(http, token, &numbered(&base, n), pace, deadline).await {
            Ok(u) => u,
            Err(Stop::Taken) => {
                n += 1;
                continue;
            }
            Err(Stop::NoFolder) if !folder => {
                folder = true;
                ensure(http, token, pace, deadline).await?;
                continue;
            }
            Err(Stop::NoFolder | Stop::Expired | Stop::Lost) => return Err(fail("folder")),
            Err(Stop::Fail(f)) => return Err(f),
        };
        progress.begin(&url);
        match put_all(http, &url, data, pace, deadline, progress).await {
            Ok((r, last)) => return finish(&r, last, data.size(), &url, progress),
            Err(Stop::Taken) => {
                progress.close(http, &url, deadline).await;
                n += 1;
            }
            Err(Stop::Expired) if !restarted => {
                progress.settle(&url, None);
                restarted = true;
            }
            Err(Stop::Expired | Stop::NoFolder) => {
                progress.settle(&url, None);
                return Err(fail("session"));
            }
            Err(Stop::Lost) => {
                progress.settle(&url, None);
                return Err(fail("last-range"));
            }
            Err(Stop::Fail(f)) => {
                progress.close(http, &url, deadline).await;
                return Err(f);
            }
        }
    }
}

/// Deletes one item of a drive; an item that is already gone counts as deleted. An empty drive id is the own drive.
pub async fn delete_item(http: &Http, token: &str, drive_id: &str, item_id: &str) -> bool {
    if item_id.is_empty() {
        return false;
    }
    let url = if drive_id.is_empty() {
        format!("{GRAPH}/me/drive/items/{}", enc(item_id))
    } else {
        format!("{GRAPH}/drives/{}/items/{}", enc(drive_id), enc(item_id))
    };
    matches!(call(http, Req::new("DELETE", &url, "drive-delete").graph(token), DELETE, Instant::now() + DELETE).await, Ok(r) if matches!(r.status, 204 | 404))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Net, Seen, response, run};
    use sha2::{Digest, Sha256};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const FILES: &str = "https://graph.microsoft.com/v1.0/me/drive/root:/Microsoft%20Teams%20Chat%20Files";
    const UP: &str = "https://upload.example.test/session/one";
    const TOKEN: &str = "tok-graph-test";

    /// A request the transport never answers.
    fn stall() -> futures_util::future::LocalBoxFuture<'static, Result<crate::agent::http::Response, String>> {
        Box::pin(std::future::pending())
    }

    fn pace() -> Pace {
        Pace { chunk: 327_680, backoff: vec![Duration::ZERO; 3] }
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn digest(b: &[u8]) -> Vec<u8> {
        Sha256::digest(b).to_vec()
    }

    fn item(name: &str, size: usize) -> String {
        json!({"id": "ITEM-1", "name": name, "eTag": "\"{AAAA},2\"", "webUrl": "https://files.example.test/item-1", "parentReference": {"driveId": "DRIVE-1"}, "size": size}).to_string()
    }

    fn next(from: usize) -> String {
        json!({"nextExpectedRanges": [format!("{from}-")]}).to_string()
    }

    /// The Graph side of a test: probes answer 200 for the encoded names in `taken` and 404 otherwise, sessions are
    /// created at `UP`, and the upload URL is answered by `up`, which also sees how many requests it had before.
    fn graph(net: &Net, taken: &[&str], up: impl Fn(&Seen, usize) -> Result<crate::agent::http::Response, String> + 'static) {
        let taken: Vec<String> = taken.iter().map(|t| format!("{FILES}/{t}?$select=id")).collect();
        let count = Cell::new(0);
        net.script(move |s| {
            if s.url.starts_with(UP) {
                let i = count.get();
                count.set(i + 1);
                up(s, i)
            } else if s.method == "GET" && s.url.starts_with(&format!("{FILES}/")) {
                Ok(response(if taken.contains(&s.url) { 200 } else { 404 }, &[], "{}"))
            } else if s.method == "POST" && s.url.ends_with(":/createUploadSession") {
                Ok(response(200, &[], &json!({"uploadUrl": UP}).to_string()))
            } else {
                Err(format!("unexpected {} {}", s.method, s.url))
            }
        });
    }

    /// An upload URL that takes every range, 202 until the last, which gives the item.
    fn accepting(name: &'static str, size: usize) -> impl Fn(&Seen, usize) -> Result<crate::agent::http::Response, String> {
        move |s, _| {
            let range = s.header("Content-Range").unwrap_or("").to_string();
            let end: usize = range.split(['-', '/']).nth(1).and_then(|e| e.parse().ok()).unwrap_or(0);
            if s.method == "PUT" && end + 1 == size { Ok(response(201, &[], &item(name, size))) } else { Ok(response(202, &[], &next(end + 1))) }
        }
    }

    fn up(net: &Net, name: &str, data: &[u8]) -> (FR<()>, Vec<Uploaded>) {
        let (r, p) = up_p(net, name, data);
        (r, p.made())
    }

    fn up_p(net: &Net, name: &str, data: &[u8]) -> (FR<()>, Progress) {
        let p = Progress::new();
        (run(upload(&net.http(), TOKEN, name, data, &pace(), far(), &p)), p)
    }

    /// Graph with one upload URL per session (`/s/1`, `/s/2`), answered by `up`; probes find every name free.
    fn sessions(net: &Net, up: impl Fn(&Seen) -> Result<crate::agent::http::Response, String> + 'static) {
        let n = Cell::new(0);
        net.script(move |s| {
            if s.url.starts_with("https://upload.example.test/s/") {
                up(s)
            } else if s.method == "GET" && s.url.starts_with(&format!("{FILES}/")) {
                Ok(response(404, &[], "{}"))
            } else if s.method == "POST" && s.url.ends_with(":/createUploadSession") {
                n.set(n.get() + 1);
                Ok(response(200, &[], &json!({"uploadUrl": format!("https://upload.example.test/s/{}", n.get())}).to_string()))
            } else {
                Err(format!("unexpected {} {}", s.method, s.url))
            }
        });
    }

    /// The answers of `net`, except that a PUT never answers while `hang` is set and a DELETE never answers while `slow_delete` is.
    fn gated(net: &Net, hang: &Rc<Cell<bool>>, slow_delete: &Rc<Cell<bool>>) -> Http {
        let (h, d, inner) = (hang.clone(), slow_delete.clone(), net.http());
        Rc::new(move |r| if (h.get() && r.method == "PUT") || (d.get() && r.method == "DELETE") { stall() } else { inner(r) })
    }

    fn deletes(net: &Net) -> Vec<String> {
        net.requests().into_iter().filter(|s| s.method == "DELETE").map(|s| s.url).collect()
    }

    fn fixed(net: &Net) -> Vec<(String, String)> {
        net.requests().into_iter().map(|s| (s.method, s.url)).collect()
    }

    #[test]
    fn the_share_of_the_bytes_accepted_is_reported_across_files_and_only_grows() {
        let net = Net::new();
        sessions(&net, |s| {
            let range = s.header("Content-Range").unwrap_or("").to_string();
            let end: usize = range.split(['-', '/']).nth(1).and_then(|e| e.parse().ok()).unwrap_or(0);
            let name = if s.url.ends_with("/1") { "one.bin" } else { "two.bin" };
            let size: usize = if s.url.ends_with("/1") { 400_000 } else { 600_000 };
            if s.method == "PUT" && end + 1 == size { Ok(response(201, &[], &item(name, size))) } else { Ok(response(202, &[], &next(end + 1))) }
        });
        let seen = Rc::new(RefCell::new(Vec::new()));
        let told = seen.clone();
        let p = Progress::reporting(1_000_000, move |n| told.borrow_mut().push(n));
        run(async {
            upload(&net.http(), TOKEN, "one.bin", &bytes(400_000), &pace(), far(), &p).await.expect("first");
            upload(&net.http(), TOKEN, "two.bin", &bytes(600_000), &pace(), far(), &p).await.expect("second");
        });
        assert_eq!(*seen.borrow(), [32, 40, 72, 100]);
    }

    #[test]
    fn clean_name_keeps_names_safe() {
        assert_eq!(clean_name("a/b:c?.pdf"), "a_b_c_.pdf");
        assert_eq!(clean_name("report. "), "report");
        assert_eq!(clean_name(""), "file");
        assert_eq!(clean_name(".. "), "file");
        assert_eq!(clean_name("a\u{0}b\tc\u{7f}.txt"), "a_b_c_.txt");
        assert_eq!(clean_name("x\u{202E}y.txt"), "x_y.txt");
        assert_eq!(clean_name("CON.txt"), "_CON.txt");
        assert_eq!(clean_name("~$a.docx"), "__a.docx");
        assert_eq!(clean_name(".bashrc"), ".bashrc");
        let long = format!("{}.pdf", "a".repeat(300));
        let c = clean_name(&long);
        assert_eq!(units(&c), 255);
        assert!(c.ends_with(".pdf"));
        let wide = format!("{}.pdf", "\u{1F600}".repeat(200));
        let c = clean_name(&wide);
        assert!(units(&c) <= 255 && units(&c) >= 253 && c.ends_with(".pdf"));
        assert!(c.chars().all(|ch| ch == '\u{1F600}' || ".pdf".contains(ch)));
        let no_ext = clean_name(&"b".repeat(400));
        assert_eq!(units(&no_ext), 255);
        let tail = format!("name.{}", "e".repeat(300));
        assert_eq!(units(&clean_name(&tail)), 255);
    }

    #[test]
    fn numbered_inserts_the_number_before_the_extension_within_the_limit() {
        assert_eq!(numbered("a.pdf", 1), "a 1.pdf");
        assert_eq!(numbered("README", 2), "README 2");
        assert_eq!(numbered("a.pdf", 0), "a.pdf");
        assert_eq!(numbered("a.tar.gz", 12), "a.tar 12.gz");
        let long = clean_name(&format!("{}.pdf", "\u{1F600}".repeat(200)));
        let n = numbered(&long, 10);
        assert!(units(&n) <= 255 && n.ends_with(" 10.pdf"));
        let full = clean_name(&format!("{}.pdf", "a".repeat(300)));
        assert_eq!(units(&numbered(&full, 49)), 255);
    }

    #[test]
    fn etag_guid_takes_the_guid_of_a_drive_item_etag() {
        assert_eq!(etag_guid("\"{4F2A9C1E-0B7D},3\""), Some("4F2A9C1E-0B7D".into()));
        assert_eq!(etag_guid("{4F2A9C1E-0B7D},3"), Some("4F2A9C1E-0B7D".into()));
        assert_eq!(etag_guid("W/\"{AAAA},2\""), Some("AAAA".into()));
        for bad in ["", "\"3\"", "\"{},3\"", "\"{zz},3\"", "\"{AAAA,3\""] {
            assert_eq!(etag_guid(bad), None, "{bad}");
        }
    }

    #[test]
    fn ranges_are_contiguous_and_inclusive() {
        let r = ranges(1_000_000, 327_680);
        assert_eq!(r, vec![(0, 327_679), (327_680, 655_359), (655_360, 983_039), (983_040, 999_999)]);
        assert_eq!(ranges(10, 327_680), vec![(0, 9)]);
        assert_eq!(ranges(655_360, 327_680).last(), Some(&(327_680, 655_359)));
        assert!(ranges(0, 10).is_empty() && ranges(10, 0).is_empty());
    }

    #[test]
    fn retry_after_is_honoured_up_to_thirty_seconds_through_the_back_off_list() {
        let r = |s: u16, v: &str| response(s, &[("Retry-After", v)], "");
        assert_eq!(retry_after(&r(429, "7")), Some(Duration::from_secs(7)));
        assert_eq!(retry_after(&r(503, "900")), Some(Duration::from_secs(30)));
        assert_eq!(retry_after(&r(500, "7")), None);
        assert_eq!(retry_after(&r(429, "Wed, 21 Oct 2026 07:28:00 GMT")), None);
        let p = Pace::default();
        assert_eq!(wait_for(&p, 0, None), Duration::from_secs(1));
        assert_eq!(wait_for(&p, 2, None), Duration::from_secs(4));
        assert_eq!(wait_for(&p, 0, Some(Duration::from_secs(7))), Duration::from_secs(7));
        assert_eq!(wait_for(&p, 2, Some(Duration::from_secs(1))), Duration::from_secs(4));
        assert_eq!(wait_for(&p, 9, None), Duration::ZERO);
    }

    #[test]
    fn next_start_reads_only_a_sane_first_range() {
        let n = |b: &str| next_start(&response(202, &[], b));
        assert_eq!(n(r#"{"nextExpectedRanges":["327680-"]}"#), Some(327_680));
        assert_eq!(n(r#"{"nextExpectedRanges":["0-99"]}"#), Some(0));
        for bad in
            ["", "{}", r#"{"nextExpectedRanges":[]}"#, r#"{"nextExpectedRanges":["x-"]}"#, r#"{"nextExpectedRanges":[5]}"#, r#"{"nextExpectedRanges":["-5"]}"#]
        {
            assert_eq!(n(bad), None, "{bad}");
        }
    }

    #[test]
    fn upload_numbers_a_taken_name_and_never_replaces() {
        let net = Net::new();
        graph(&net, &["name.pdf", "name%201.pdf"], accepting("name 2.pdf", 10));
        let (r, made) = up(&net, "name.pdf", &bytes(10));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(made.len(), 1);
        let seen = net.requests();
        let probes: Vec<&str> = seen.iter().filter(|s| s.method == "GET").map(|s| s.url.as_str()).collect();
        assert_eq!(probes, [format!("{FILES}/name.pdf?$select=id"), format!("{FILES}/name%201.pdf?$select=id"), format!("{FILES}/name%202.pdf?$select=id")]);
        let session = seen.iter().find(|s| s.method == "POST").expect("session");
        assert_eq!(session.url, format!("{FILES}/name%202.pdf:/createUploadSession"));
        assert_eq!(session.json(), json!({"item": {"@microsoft.graph.conflictBehavior": "fail"}}));
        assert_eq!(session.header("Authorization"), Some("Bearer tok-graph-test"));
        for s in &seen {
            let all = format!("{} {}", s.url, s.text()).to_lowercase();
            assert!(!all.contains("replace") && !all.contains("rename"), "{all}");
        }
    }

    #[test]
    fn upload_sends_ordered_ranges_without_authorization() {
        let net = Net::new();
        let data = bytes(1_000_000);
        graph(&net, &[], accepting("a.bin", 1_000_000));
        let (r, made) = up(&net, "a.bin", &data);
        assert!(r.is_ok(), "{r:?}");
        let seen = net.requests();
        let puts: Vec<&Seen> = seen.iter().filter(|s| s.method == "PUT").collect();
        assert_eq!(puts.len(), 4);
        let heads: Vec<&str> = puts.iter().map(|s| s.header("Content-Range").expect("range")).collect();
        assert_eq!(heads, ["bytes 0-327679/1000000", "bytes 327680-655359/1000000", "bytes 655360-983039/1000000", "bytes 983040-999999/1000000"]);
        for s in &puts {
            assert_eq!(s.url, UP);
            assert!(s.header("Authorization").is_none());
        }
        assert_eq!(digest(&puts.iter().flat_map(|s| s.body.clone()).collect::<Vec<u8>>()), digest(&data));
        assert_eq!(
            made,
            vec![Uploaded {
                drive_id: "DRIVE-1".into(),
                item_id: "ITEM-1".into(),
                name: "a.bin".into(),
                web_url: "https://files.example.test/item-1".into(),
                web_dav_url: None,
                etag_guid: "AAAA".into(),
                size: 1_000_000
            }]
        );
    }

    #[test]
    fn a_dropped_range_resumes_from_the_session_status() {
        let net = Net::new();
        let data = bytes(1_000_000);
        let ok = accepting("a.bin", 1_000_000);
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 1) => Err("connection reset".into()),
            ("GET", _) => Ok(response(200, &[], &next(327_680))),
            _ => ok(s, i),
        });
        let (r, made) = up(&net, "a.bin", &data);
        assert!(r.is_ok(), "{r:?}");
        let seen = net.requests();
        let ups: Vec<(String, Option<String>)> =
            seen.iter().filter(|s| s.url == UP).map(|s| (s.method.clone(), s.header("Content-Range").map(str::to_string))).collect();
        assert_eq!(ups.iter().filter(|(m, _)| m == "GET").count(), 1);
        assert_eq!(ups.iter().filter(|(_, c)| c.as_deref() == Some("bytes 327680-655359/1000000")).count(), 2);
        assert!(seen.iter().filter(|s| s.url == UP).all(|s| s.header("Authorization").is_none()));
        assert_eq!(made.len(), 1);
    }

    #[test]
    fn a_416_resumes_the_same_way() {
        let net = Net::new();
        let ok = accepting("a.bin", 700_000);
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 1) => Ok(response(416, &[], "{}")),
            ("GET", _) => Ok(response(200, &[], &next(327_680))),
            _ => ok(s, i),
        });
        let (r, _) = up(&net, "a.bin", &bytes(700_000));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(net.requests().iter().filter(|s| s.method == "GET" && s.url == UP).count(), 1);
    }

    #[test]
    fn four_failures_in_a_row_give_upload_and_cancel_the_session() {
        let net = Net::new();
        graph(&net, &[], |s, _| if s.method == "GET" { Ok(response(200, &[], &next(0))) } else { Err(format!("reset {UP}")) });
        let (r, made) = up(&net, "a.bin", &bytes(1_000_000));
        let f = r.expect_err("fails");
        assert_eq!((f.reason, f.detail.as_str()), (Reason::Upload, "range"));
        assert!(made.is_empty());
        let seen = net.requests();
        assert_eq!(seen.iter().filter(|s| s.method == "PUT").count(), 4);
        let last = seen.last().expect("request");
        assert_eq!((last.method.as_str(), last.url.as_str()), ("DELETE", UP));
        assert!(last.header("Authorization").is_none());
        assert!(!f.detail.contains("upload.example"));
    }

    #[test]
    fn a_404_on_a_range_starts_the_upload_again_once() {
        let net = Net::new();
        let ok = accepting("a.bin", 10);
        graph(&net, &[], move |s, i| if i == 0 { Ok(response(404, &[], "{}")) } else { ok(s, i) });
        let (r, made) = up(&net, "a.bin", &bytes(10));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(made.len(), 1);
        let seen = net.requests();
        assert_eq!(seen.iter().filter(|s| s.method == "POST").count(), 2);
        assert!(seen.iter().all(|s| s.method != "DELETE"));

        let net = Net::new();
        graph(&net, &[], |_, _| Ok(response(404, &[], "{}")));
        let (r, made) = up(&net, "a.bin", &bytes(10));
        assert_eq!(r.expect_err("second 404").detail, "session");
        assert!(made.is_empty());
        assert_eq!(net.requests().iter().filter(|s| s.method == "POST").count(), 2);
    }

    #[test]
    fn a_session_that_expired_in_a_status_check_restarts_but_a_lost_last_range_does_not() {
        let net = Net::new();
        let ok = accepting("a.bin", 700_000);
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 1) => Err("reset".into()),
            ("GET", _) => Ok(response(404, &[], "{}")),
            _ => ok(s, i),
        });
        let (r, p) = up_p(&net, "a.bin", &bytes(700_000));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!((net.requests().iter().filter(|s| s.method == "POST").count(), p.open()), (2, 0));

        let net = Net::new();
        graph(&net, &[], |s, _| if s.method == "GET" { Ok(response(404, &[], "{}")) } else { Err("reset".into()) });
        let (r, p) = up_p(&net, "a.bin", &bytes(10));
        assert_eq!(r.expect_err("ambiguous").detail, "last-range");
        assert!(p.made().is_empty() && p.open() == 0);
        assert_eq!(net.requests().iter().filter(|s| s.method == "POST").count(), 1);
        assert!(deletes(&net).is_empty());
    }

    /// 700,000 bytes in three ranges, the last (`i` = 2 at the first pass) failing with `last`; `then` answers from the
    /// request after it, and each test counts the sessions it opened.
    fn lost_final(
        last: Result<crate::agent::http::Response, String>,
        then: impl Fn(&Seen, usize) -> Result<crate::agent::http::Response, String> + 'static,
    ) -> (FR<()>, Net, Progress) {
        let net = Net::new();
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 0) => Ok(response(202, &[], &next(327_680))),
            ("PUT", 1) => Ok(response(202, &[], &next(655_360))),
            ("PUT", 2) => last.clone(),
            _ => then(s, i),
        });
        let (r, p) = up_p(&net, "a.bin", &bytes(700_000));
        (r, net, p)
    }

    fn sessions_opened(net: &Net) -> usize {
        net.requests().iter().filter(|s| s.method == "POST").count()
    }

    #[test]
    fn a_404_after_a_lost_final_range_never_opens_a_second_session() {
        let status_404 = |s: &Seen, i: usize| match (s.method.as_str(), i) {
            ("GET", 3) => Ok(response(200, &[], &next(655_360))),
            _ => Ok(response(404, &[], "{}")),
        };
        let rewound_then = |after: fn(&Seen, usize) -> Result<crate::agent::http::Response, String>| {
            move |s: &Seen, i: usize| match (s.method.as_str(), i) {
                ("GET", 3) => Ok(response(200, &[], &next(327_680))),
                _ => after(s, i),
            }
        };
        let cases: Vec<(&str, FR<()>, Net, Progress)> = vec![
            {
                let (r, n, p) = lost_final(Err("reset".into()), status_404);
                ("same offset then the range gets a 404", r, n, p)
            },
            {
                let (r, n, p) = lost_final(Ok(response(503, &[], "{}")), status_404);
                ("5xx then the range gets a 404", r, n, p)
            },
            {
                let (r, n, p) =
                    lost_final(Err("reset".into()), rewound_then(|s, _| if s.method == "GET" { Ok(response(404, &[], "{}")) } else { Err("reset".into()) }));
                ("rewind, a nonfinal failure, then the status check gets a 404", r, n, p)
            },
            {
                let (r, n, p) = lost_final(Err("reset".into()), rewound_then(|_, _| Ok(response(404, &[], "{}"))));
                ("rewind then a nonfinal range gets a 404", r, n, p)
            },
            {
                let (r, n, p) = lost_final(Ok(response(416, &[], "{}")), rewound_then(|_, _| Ok(response(404, &[], "{}"))));
                ("416 on the final range, rewind, then a 404", r, n, p)
            },
        ];
        for (what, r, net, p) in cases {
            assert_eq!(r.expect_err(what).detail, "last-range", "{what}");
            assert_eq!(sessions_opened(&net), 1, "{what}");
            assert!(deletes(&net).is_empty() && p.open() == 0 && p.made().is_empty(), "{what}");
        }
    }

    #[test]
    fn a_409_after_a_lost_final_range_is_a_lost_final_never_a_taken_name() {
        let (r, net, p) = lost_final(Err("reset".into()), |s, i| match (s.method.as_str(), i) {
            ("GET", 3) => Ok(response(200, &[], &next(655_360))),
            ("PUT", 4) => Ok(response(409, &[], r#"{"error":{"code":"nameAlreadyExists"}}"#)),
            _ => Ok(response(404, &[], "{}")),
        });
        assert_eq!(r.expect_err("lost").detail, "last-range");
        assert_eq!(sessions_opened(&net), 1, "no second session");
        assert!(deletes(&net).is_empty() && p.open() == 0 && p.made().is_empty());
        assert!(!fixed(&net).iter().any(|(_, u)| u.contains("a%201.bin")), "no other name was tried");
    }

    #[test]
    fn a_first_direct_404_or_an_expiry_before_the_final_range_still_restarts_once() {
        let ok = accepting("a.bin", 700_000);
        let net = Net::new();
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 1) => Ok(response(404, &[], "{}")),
            _ => ok(s, i),
        });
        let (r, p) = up_p(&net, "a.bin", &bytes(700_000));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!((sessions_opened(&net), p.open(), p.made().len()), (2, 0, 1));

        let ok = accepting("a.bin", 700_000);
        let net = Net::new();
        graph(&net, &[], move |s, i| match (s.method.as_str(), i) {
            ("PUT", 1) => Err("reset".into()),
            ("GET", _) => Ok(response(404, &[], "{}")),
            _ => ok(s, i),
        });
        let (r, p) = up_p(&net, "a.bin", &bytes(700_000));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!((sessions_opened(&net), p.open(), p.made().len()), (2, 0, 1));
    }

    #[test]
    fn bad_next_expected_ranges_end_the_upload() {
        for answer in [
            r#"{"nextExpectedRanges":["0-"]}"#,
            r#"{"nextExpectedRanges":["x-"]}"#,
            r#"{"nextExpectedRanges":["999999999-"]}"#,
            "{}",
            r#"{"nextExpectedRanges":["100-"]}"#,
        ] {
            let net = Net::new();
            graph(&net, &[], move |s, _| Ok(response(if s.method == "PUT" { 202 } else { 200 }, &[], answer)));
            let (r, made) = up(&net, "a.bin", &bytes(1_000_000));
            assert_eq!(r.expect_err(answer).reason, Reason::Upload, "{answer}");
            assert!(made.is_empty());
            assert!(net.requests().len() < 30, "{answer}: {}", net.requests().len());
            assert_eq!(net.requests().last().map(|s| s.method.clone()), Some("DELETE".into()));
        }
    }

    #[test]
    fn a_409_on_the_last_range_takes_the_next_name() {
        let net = Net::new();
        let ok = accepting("a 1.pdf", 10);
        graph(&net, &[], move |s, i| if i == 0 { Ok(response(409, &[], r#"{"error":{"code":"nameAlreadyExists"}}"#)) } else { ok(s, i) });
        let (r, made) = up(&net, "a.pdf", &bytes(10));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(made.len(), 1);
        let seen = fixed(&net);
        let del = seen.iter().position(|(m, u)| m == "DELETE" && u == UP).expect("cancel");
        let next_session = seen.iter().position(|(m, u)| m == "POST" && u == &format!("{FILES}/a%201.pdf:/createUploadSession")).expect("a 1.pdf session");
        assert!(del < next_session);
        assert!(seen.contains(&("GET".into(), format!("{FILES}/a%201.pdf?$select=id"))));
    }

    #[test]
    fn fifty_taken_names_end_the_probing() {
        let net = Net::new();
        net.answer(|s| if s.method == "GET" { (200, "{}".into()) } else { (500, "{}".into()) });
        let (r, _) = up(&net, "a.pdf", &bytes(10));
        assert_eq!(r.expect_err("names").detail, "names");
        assert_eq!(net.requests().len(), 50);
    }

    #[test]
    fn a_failed_upload_cancels_its_session_and_leaks_nothing() {
        let net = Net::new();
        graph(&net, &[], |_, _| Ok(response(403, &[], &format!(r#"{{"error":"{UP}"}}"#))));
        let (r, made) = up(&net, "a.bin", &bytes(10));
        let f = r.expect_err("403");
        assert_eq!((f.reason, f.detail.as_str()), (Reason::Upload, "status 403"));
        assert!(made.is_empty());
        assert_eq!(net.requests().last().map(|s| (s.method.clone(), s.url.clone())), Some(("DELETE".into(), UP.into())));
        assert!(!format!("{f:?}").contains("upload.example"));
    }

    #[test]
    fn an_empty_file_is_refused_before_any_request() {
        let net = Net::new();
        let (r, _) = up(&net, "a.bin", &[]);
        assert_eq!(r.expect_err("empty").reason, Reason::Empty);
        assert!(net.requests().is_empty());
    }

    #[test]
    fn an_item_that_fails_its_check_is_still_recorded_for_cleanup() {
        for body in [
            json!({"id": "ITEM-1", "name": "a.bin", "webUrl": "https://f.example.test/1", "parentReference": {"driveId": "DRIVE-1"}, "size": 10, "eTag": "\"3\""}),
            json!({"id": "ITEM-1", "name": "a.bin", "eTag": "\"{AAAA},2\"", "webUrl": "https://f.example.test/1", "parentReference": {"driveId": "DRIVE-1"}, "size": 11}),
            json!({"id": "ITEM-1"}),
        ] {
            let net = Net::new();
            let b = body.to_string();
            graph(&net, &[], move |_, _| Ok(response(201, &[], &b)));
            let (r, made) = up(&net, "a.bin", &bytes(10));
            assert_eq!(r.expect_err("invalid").detail, "item");
            assert_eq!(made.len(), 1, "{body}");
            assert_eq!(made[0].item_id, "ITEM-1");
        }
        let net = Net::new();
        graph(&net, &[], |_, _| Ok(response(201, &[], "{}")));
        let (r, made) = up(&net, "a.bin", &bytes(10));
        assert!(r.is_err() && made.is_empty());
    }

    #[test]
    fn a_missing_folder_is_created_once_then_used() {
        let net = Net::new();
        let looks = Rc::new(Cell::new(0));
        let l = looks.clone();
        net.answer(move |s| match (s.method.as_str(), s.url.as_str()) {
            ("GET", u) if u == format!("{FILES}?$select=id,folder") => {
                l.set(l.get() + 1);
                (404, "{}".into())
            }
            ("POST", "https://graph.microsoft.com/v1.0/me/drive/root/children") => (201, "{}".into()),
            _ => (500, "{}".into()),
        });
        run(ensure_folder(&net.http(), TOKEN, far())).expect("created");
        let seen = net.requests();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].json(), json!({"name": "Microsoft Teams Chat Files", "folder": {}, "@microsoft.graph.conflictBehavior": "fail"}));
        assert_eq!(seen[1].header("Authorization"), Some("Bearer tok-graph-test"));
        assert_eq!(looks.get(), 1);

        let net = Net::new();
        let first = Cell::new(true);
        net.answer(move |s| match s.method.as_str() {
            "GET" if first.replace(false) => (404, "{}".into()),
            "GET" => (200, r#"{"id":"F","folder":{"childCount":3}}"#.into()),
            _ => (409, "{}".into()),
        });
        run(ensure_folder(&net.http(), TOKEN, far())).expect("reread");
        assert_eq!(fixed(&net).iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>(), ["GET", "POST", "GET"]);
    }

    #[test]
    fn an_existing_folder_is_not_touched() {
        let net = Net::new();
        net.answer(|_| (200, r#"{"id":"F","folder":{"childCount":3}}"#.into()));
        run(ensure_folder(&net.http(), TOKEN, far())).expect("exists");
        assert_eq!(fixed(&net).iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>(), ["GET"]);
    }

    #[test]
    fn a_file_with_the_folder_name_is_an_upload_refusal() {
        let net = Net::new();
        net.answer(|_| (200, r#"{"id":"F","file":{}}"#.into()));
        let f = run(ensure_folder(&net.http(), TOKEN, far())).expect_err("a file");
        assert_eq!(f.reason, Reason::Upload);
        assert_eq!(net.requests().len(), 1);
    }

    #[test]
    fn a_folder_missing_at_the_session_is_created_once_and_the_session_retried() {
        let net = Net::new();
        let state = Rc::new(RefCell::new(0));
        let st = state.clone();
        net.script(move |s| {
            let mut n = st.borrow_mut();
            match (s.method.as_str(), s.url.as_str()) {
                ("GET", u) if u == format!("{FILES}?$select=id,folder") => Ok(response(404, &[], "{}")),
                ("GET", u) if u.starts_with(FILES) => Ok(response(404, &[], "{}")),
                ("POST", "https://graph.microsoft.com/v1.0/me/drive/root/children") => Ok(response(201, &[], "{}")),
                ("POST", _) if *n == 0 => {
                    *n = 1;
                    Ok(response(404, &[], "{}"))
                }
                ("POST", _) => Ok(response(200, &[], &json!({"uploadUrl": UP}).to_string())),
                _ => Ok(response(201, &[], &item("a.bin", 10))),
            }
        });
        let (r, made) = up(&net, "a.bin", &bytes(10));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(made.len(), 1);
        assert_eq!(net.requests().iter().filter(|s| s.url.ends_with("/root/children")).count(), 1);
    }

    #[test]
    fn the_deadline_ends_a_hung_request_and_the_item_made_so_far_stays_in_made() {
        let net = Net::new();
        graph(&net, &[], accepting("one.bin", 10));
        let hang = Rc::new(Cell::new(false));
        let (h, inner) = (hang.clone(), net.http());
        let http: Http = Rc::new(move |r| if h.get() && r.url.ends_with(":/createUploadSession") { stall() } else { inner(r) });
        let made = Progress::new();
        run(async {
            upload(&http, TOKEN, "one.bin", &bytes(10), &pace(), far(), &made).await.expect("first");
            hang.set(true);
            let t = Instant::now();
            let f = upload(&http, TOKEN, "two.bin", &bytes(10), &pace(), Instant::now() + Duration::from_millis(50), &made).await.expect_err("hung");
            assert_eq!(f.reason, Reason::Upload);
            assert!(t.elapsed() < Duration::from_secs(5));
        });
        assert_eq!((made.made().len(), made.made()[0].name.as_str(), made.open()), (1, "one.bin", 0));
    }

    #[test]
    fn a_stalled_range_ends_by_the_deadline() {
        let net = Net::new();
        graph(&net, &[], accepting("a.bin", 10));
        let inner = net.http();
        let http: Http = Rc::new(move |r| if r.method == "PUT" { stall() } else { inner(r) });
        let made = Progress::new();
        let t = Instant::now();
        let f = run(upload(&http, TOKEN, "a.bin", &bytes(10), &pace(), Instant::now() + Duration::from_millis(50), &made)).expect_err("stalled");
        assert_eq!((f.reason, f.detail.as_str()), (Reason::Upload, "deadline"));
        assert!(t.elapsed() < Duration::from_secs(5) && made.made().is_empty());
        assert_eq!(made.open(), 1);
    }

    /// The first upload is finished; the second has its first range pending when the deadline ends it, or when its
    /// future is dropped.
    fn cut_off(deadline: Option<Duration>) -> (Net, Http, Progress, Rc<Cell<bool>>) {
        let net = Net::new();
        let ok = accepting("x.bin", 10);
        sessions(&net, move |s| if s.method == "DELETE" { Ok(response(204, &[], "")) } else { ok(s, 0) });
        let (hang, slow_delete) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let http = gated(&net, &hang, &slow_delete);
        let p = Progress::new();
        run(async {
            upload(&http, TOKEN, "one.bin", &bytes(10), &pace(), far(), &p).await.expect("first");
            hang.set(true);
            match deadline {
                Some(d) => {
                    let f = upload(&http, TOKEN, "two.bin", &bytes(10), &pace(), Instant::now() + d, &p).await.expect_err("deadline");
                    assert_eq!(f.detail, "deadline");
                }
                None => {
                    let (data, pc) = (bytes(10), pace());
                    let second = upload(&http, TOKEN, "two.bin", &data, &pc, far(), &p);
                    assert!(tokio::time::timeout(Duration::from_millis(50), second).await.is_err());
                }
            }
        });
        hang.set(false);
        (net, http, p, slow_delete)
    }

    #[test]
    fn an_outer_cancellation_leaves_the_open_session_and_the_earlier_item() {
        let (net, http, p, _) = cut_off(None);
        assert_eq!((p.open(), p.made().len(), p.made()[0].name.as_str()), (1, 1, "x.bin"));
        assert!(deletes(&net).is_empty());
        assert_eq!(run(p.cancel_open(&http, far())), 0);
        assert_eq!(deletes(&net), ["https://upload.example.test/s/2"]);
        let del = net.requests().into_iter().find(|s| s.method == "DELETE").expect("delete");
        assert!(del.header("Authorization").is_none());
        assert_eq!((p.open(), p.made().len()), (0, 1));
        let before = net.requests().len();
        assert_eq!(run(p.cancel_open(&http, far())), 0);
        assert_eq!(net.requests().len(), before);
    }

    #[test]
    fn a_deadline_during_the_first_range_leaves_the_session_for_the_cleanup_budget() {
        let (net, http, p, _) = cut_off(Some(Duration::from_millis(50)));
        assert_eq!((p.open(), p.made().len()), (1, 1));
        assert!(deletes(&net).is_empty());
        assert_eq!(run(p.cancel_open(&http, Instant::now() + Duration::from_secs(20))), 0);
        assert_eq!(deletes(&net), ["https://upload.example.test/s/2"]);
        assert_eq!(p.made()[0].name, "x.bin");
    }

    #[test]
    fn a_completed_upload_cannot_be_cancelled() {
        let net = Net::new();
        graph(&net, &[], accepting("a.bin", 10));
        let (r, p) = up_p(&net, "a.bin", &bytes(10));
        assert!(r.is_ok());
        assert_eq!(p.open(), 0);
        let before = net.requests().len();
        assert_eq!(run(p.cancel_open(&net.http(), far())), 0);
        assert_eq!(net.requests().len(), before);
        assert_eq!(p.made().len(), 1);
    }

    #[test]
    fn a_stalled_or_refused_cancellation_is_bounded_and_keeps_the_session_open() {
        let (net, http, p, slow_delete) = cut_off(None);
        slow_delete.set(true);
        let t = Instant::now();
        assert_eq!(run(p.cancel_open(&http, Instant::now() + Duration::from_millis(50))), 1);
        assert!(t.elapsed() < Duration::from_secs(5));
        slow_delete.set(false);
        let refusing = Net::new();
        refusing.answer(|_| (500, String::new()));
        assert_eq!(run(p.cancel_open(&refusing.http(), far())), 1);
        assert_eq!(run(p.cancel_open(&http, far())), 0);
        assert_eq!(deletes(&net), ["https://upload.example.test/s/2"]);
    }

    #[test]
    fn a_missing_or_unsafe_upload_url_is_refused_and_never_requested() {
        for url in ["http://upload.example.test/s/1", "ftp://upload.example.test/s", "https://", "https://user:pw@upload.example.test/s", "/s/1", ""] {
            let net = Net::new();
            net.script(move |s| match s.method.as_str() {
                "GET" => Ok(response(404, &[], "{}")),
                "POST" => Ok(response(200, &[], &json!({"uploadUrl": url}).to_string())),
                _ => Err("unexpected".into()),
            });
            let (r, p) = up_p(&net, "a.bin", &bytes(10));
            assert_eq!(r.expect_err(url).detail, "session", "{url}");
            assert_eq!(p.open(), 0);
            assert!(net.requests().iter().all(|s| s.method != "PUT" && s.method != "DELETE"));
        }
    }

    #[test]
    fn the_progress_debug_output_holds_counts_only() {
        let (_, _, p, _) = cut_off(None);
        assert_eq!(format!("{p:?}"), "Progress { items: 1, open: 1 }");
    }

    #[test]
    fn delete_item_calls_the_drive_item_and_treats_404_as_gone() {
        for (status, gone) in [(204u16, true), (404, true), (500, false), (403, false)] {
            let net = Net::new();
            net.answer(move |_| (status, String::new()));
            assert_eq!(run(delete_item(&net.http(), TOKEN, "DRIVE-1", "ITEM!1")), gone, "{status}");
            let s = &net.requests()[0];
            assert_eq!((s.method.as_str(), s.url.as_str()), ("DELETE", "https://graph.microsoft.com/v1.0/drives/DRIVE-1/items/ITEM%211"));
            assert_eq!(s.header("Authorization"), Some("Bearer tok-graph-test"));
        }
        let net = Net::new();
        net.answer(|_| (204, String::new()));
        assert!(run(delete_item(&net.http(), TOKEN, "", "ITEM-1")));
        assert_eq!(net.requests()[0].url, "https://graph.microsoft.com/v1.0/me/drive/items/ITEM-1");
        assert!(!run(delete_item(&net.http(), TOKEN, "DRIVE-1", "")));
        let net = Net::new();
        net.fail("reset");
        assert!(!run(delete_item(&net.http(), TOKEN, "D", "I")));
    }
}
