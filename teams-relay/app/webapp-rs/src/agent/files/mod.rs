//! Files sent to a Teams chat from a light account: stored in the account's own OneDrive and referenced by the message.
//! The grant check (grant.rs) runs before anything is uploaded, and every refusal carries one of the reasons below.

pub mod download;
pub mod drive;
pub mod grant;
pub mod identity;
pub mod provider;
pub mod share;

use crate::agent::chatsvc::{FileRef, Posted};
use crate::agent::run::Light;
use crate::agent::store::PendingCommand;
use crate::agent::token::GRAPH;
use crate::agent::{Fail, text_of, warn};
use drive::{Progress, Source, Uploaded};
use provider::TeamsSignIn;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::{Duration, Instant};

/// Why a file was not sent. Only `Unknown` can have posted a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NoLight,
    SharedAccount,
    Mcas,
    NoGrant,
    Policy,
    NoDrive,
    Binding,
    Recipients,
    ShareDenied,
    Empty,
    Upload,
    Rejected,
    Unknown,
}

const ALL: [Reason; 13] = [
    Reason::NoLight,
    Reason::SharedAccount,
    Reason::Mcas,
    Reason::NoGrant,
    Reason::Policy,
    Reason::NoDrive,
    Reason::Binding,
    Reason::Recipients,
    Reason::ShareDenied,
    Reason::Empty,
    Reason::Upload,
    Reason::Rejected,
    Reason::Unknown,
];

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NoLight => "no-light",
            Reason::SharedAccount => "shared-account",
            Reason::Mcas => "mcas",
            Reason::NoGrant => "no-grant",
            Reason::Policy => "policy",
            Reason::NoDrive => "no-drive",
            Reason::Binding => "binding",
            Reason::Recipients => "recipients",
            Reason::ShareDenied => "share-denied",
            Reason::Empty => "empty",
            Reason::Upload => "upload",
            Reason::Rejected => "rejected",
            Reason::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Reason> {
        ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// What the refusal tells the sender, one line.
    pub fn sentence(self) -> &'static str {
        match self {
            Reason::NoLight => "The account has no light sign-in, so it cannot send files.",
            Reason::SharedAccount => "A shared account cannot send files.",
            Reason::Mcas => "The tenant controls the session with Defender for Cloud Apps, so files cannot be sent.",
            Reason::NoGrant => "Microsoft gave this account no access to its OneDrive.",
            Reason::Policy => "A policy of the tenant refuses file access for this account.",
            Reason::NoDrive => "The account has no OneDrive.",
            Reason::Binding => "The OneDrive belongs to a different Teams identity than this account.",
            Reason::Recipients => "The members of the chat could not be read or granted.",
            Reason::ShareDenied => "OneDrive refused to share the file with the chat.",
            Reason::Empty => "The file is empty.",
            Reason::Upload => "The file could not be uploaded to OneDrive.",
            Reason::Rejected => "Teams refused the message.",
            Reason::Unknown => "The message may or may not have been sent.",
        }
    }
}

/// A refusal: the reason and a detail that is an HTTP status or a fixed word, never a token or a URL.
#[derive(Clone, Debug, PartialEq)]
pub struct FileFail {
    pub reason: Reason,
    pub detail: String,
}

impl FileFail {
    pub fn new(reason: Reason, detail: impl Into<String>) -> Self {
        FileFail { reason, detail: detail.into() }
    }
}

pub type FR<T> = Result<T, FileFail>;

const FIXED_DETAILS: &[&str] = &[
    "",
    "account unknown",
    "scope",
    "session control",
    "shared broker",
    "tenant",
    "oid",
    "client",
    "drive gave no answer",
    "no drive id",
    "driveType",
    "drive owner",
    "empty",
    "input",
    "deadline",
    "network",
    "timeout",
    "not-folder",
    "folder",
    "names",
    "session",
    "range",
    "last-range",
    "item",
    "url",
    "account",
    "member",
    "self",
    "count",
    "members",
    "partial",
    "chat-list",
    "chat",
    "changed",
    "shape",
    "type",
    "link",
    "permission",
    "inherited",
    "identities",
    "identity",
    "duplicate",
    "extra",
    "missing",
];

fn digits(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
}

fn known_detail(d: &str) -> bool {
    FIXED_DETAILS.contains(&d) || d.strip_prefix("status ").is_some_and(|n| digits(n, 3)) || d.strip_prefix("HTTP ").is_some_and(|n| digits(n, 3))
}

impl FileFail {
    /// The result of a failed command: the reason and a detail that is a status or a fixed word of the design, or nothing.
    /// Any other text is dropped, so no name, address or message of a service reaches the result.
    pub fn result(&self) -> Value {
        json!({ "reason": self.reason.as_str(), "detail": if known_detail(&self.detail) { self.detail.as_str() } else { "" } })
    }
}

/// The bytes of a file to send.
pub enum Data {
    Memory(Vec<u8>),
    /// an upload already deleted by its name, and its size: the open file keeps the bytes until it is dropped
    Disk(std::fs::File, usize),
}

impl From<Vec<u8>> for Data {
    fn from(v: Vec<u8>) -> Self {
        Data::Memory(v)
    }
}

/// Fills `buf` from `at` on, without the position of the file.
#[cfg(unix)]
fn read_at(file: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, at)
}

#[cfg(windows)]
fn read_at(file: &std::fs::File, mut buf: &mut [u8], mut at: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        at += n as u64;
    }
    Ok(())
}

impl drive::Source for Data {
    fn size(&self) -> usize {
        match self {
            Data::Memory(v) => v.len(),
            Data::Disk(_, size) => *size,
        }
    }

    fn part(&self, at: usize, end: usize) -> std::io::Result<Vec<u8>> {
        match self {
            Data::Memory(v) => v.part(at, end),
            Data::Disk(file, _) => {
                let mut buf = vec![0; end + 1 - at];
                read_at(file, &mut buf, at as u64)?;
                Ok(buf)
            }
        }
    }
}

/// A file of a command: the name it shows and its bytes.
pub struct Item {
    pub name: String,
    pub data: Data,
}

/// The files of one message and its caption.
pub struct Request {
    pub items: Vec<Item>,
    pub caption: String,
}

/// The time each part of a send has: the whole phase before the message (check, folder, members, uploads, links), the
/// message itself, and the cleanup after a failure, each one absolute from the moment it starts.
#[derive(Clone, Debug)]
pub struct Limits {
    pub phase: Duration,
    pub post: Duration,
    pub cleanup: Duration,
    pub pace: drive::Pace,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { phase: Duration::from_secs(80), post: Duration::from_secs(15), cleanup: Duration::from_secs(20), pace: drive::Pace::default() }
    }
}

/// The slowest upload a send still waits for, in bytes a second: its files add their time to `Limits::phase`.
pub const SLOWEST: u64 = 1_000_000;

fn phase_of(limits: &Limits, bytes: usize) -> Duration {
    limits.phase + Duration::from_secs(bytes as u64 / SLOWEST)
}

const MAX_FILES: usize = 5;
const MAX_NAME_UNITS: usize = 255;

/// The name of an upload the web app leaves in the folder of the account: 16 hex characters and `.bin`.
pub fn is_upload(file: &str) -> bool {
    file.len() == 20 && file.ends_with(".bin") && file.as_bytes()[..16].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A name that is only a name: something in it, at most 255 UTF-16 units, no path and no control character.
pub fn is_name(name: &str) -> bool {
    let units: usize = name.chars().map(char::len_utf16).sum();
    !matches!(name.trim(), "" | "." | "..") && units <= MAX_NAME_UNITS && !name.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

/// A file a command names: the upload and the name it shows.
#[derive(Debug, PartialEq)]
pub struct Staged {
    pub file: String,
    pub name: String,
}

/// The arguments of a `sendfile`.
#[derive(Debug, PartialEq)]
pub struct Command {
    pub files: Vec<Staged>,
    pub caption: String,
}

/// `{"files":[{"file","name"}],"text"}` as the web app writes it; anything else is refused whole: one to five files, each
/// upload named once, a safe name for each, a text that is a string when it is there.
pub fn parse_command(arg2: &str) -> Option<Command> {
    let a = crate::state::object(Some(arg2))?;
    let list = a.get("files")?.as_array().filter(|l| (1..=MAX_FILES).contains(&l.len()))?;
    let caption = match a.get("text") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return None,
    };
    let mut files: Vec<Staged> = vec![];
    for f in list {
        let (file, name) = (f.get("file")?.as_str()?, f.get("name")?.as_str()?);
        if !is_upload(file) || !is_name(name) || files.iter().any(|s| s.file == file) {
            return None;
        }
        files.push(Staged { file: file.into(), name: name.into() });
    }
    Some(Command { files, caption })
}

/// The uploads a command names that are its own: whatever the rest of the arguments say.
pub fn uploads_of(arg2: &str) -> Vec<String> {
    let Some(a) = crate::state::object(Some(arg2)) else { return vec![] };
    let mut out: Vec<String> = vec![];
    for f in a.get("files").and_then(Value::as_array).into_iter().flatten() {
        if let Some(file) = f.get("file").and_then(Value::as_str).filter(|f| is_upload(f))
            && !out.iter().any(|o| o == file)
        {
            out.push(file.into());
        }
    }
    out
}

/// Deletes the uploads a command names that are its own.
pub fn drop_uploads(dir: &Path, arg2: &str) {
    for file in uploads_of(arg2) {
        let _ = std::fs::remove_file(dir.join(file));
    }
}

/// Marks the uploads of a `sendfile` that waits its turn as just written, so no prune of old uploads takes them.
pub fn keep_uploads(dir: &Path, arg2: &str) {
    for file in uploads_of(arg2) {
        if let Ok(f) = std::fs::File::options().append(true).open(dir.join(file)) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

/// Deletes the uploads of the `sendfile` commands that waited too long and ended without running.
pub fn drop_expired_uploads(dir: &Path, expired: &[PendingCommand]) {
    for c in expired.iter().filter(|c| c.kind == "sendfile") {
        drop_uploads(dir, &c.arg2);
    }
}

/// The references of the uploaded items, each with the link made for it (none for the chat with oneself). An item whose
/// address is blank is refused here, before anything is posted.
pub fn references(items: &[Uploaded], links: &[Option<String>]) -> FR<Vec<FileRef>> {
    if items.is_empty() || items.len() != links.len() {
        return Err(FileFail::new(Reason::Upload, "item"));
    }
    items
        .iter()
        .zip(links)
        .map(|(item, link)| {
            let r = FileRef::of(item, link.as_deref());
            let blank = r.content_url.trim().is_empty() || link.as_deref().is_some_and(|l| l.trim().is_empty());
            if blank { Err(FileFail::new(Reason::Upload, "url")) } else { Ok(r) }
        })
        .collect()
}

/// Where the phase before the message is, for the reason a deadline ends it with.
#[derive(Clone, Copy)]
enum Stage {
    Upload,
    Share,
}

/// The identity a send runs under: the pair of the account and the generation of the sign-in it was identified under, as
/// they were when the send started. Both are unknown (`None`) while the account is not identified for the sign-in now.
#[derive(Clone, Debug, PartialEq)]
struct Bound {
    pair: Option<(String, String)>,
    at: Option<f64>,
}

fn bound_of(l: &Light) -> Bound {
    Bound { pair: identity::pair_of(l), at: l.me_at.get() }
}

/// The account is still the one the send started with: another sign-in, even of the same person, ends the send.
fn ensure_bound(l: &Light, bound: &Bound) -> FR<()> {
    if bound_of(l) == *bound { Ok(()) } else { Err(FileFail::new(Reason::Binding, "changed")) }
}

/// The grant of the account: its own Teams sign-in for the identity the send is bound to, through the gate of the design.
async fn authorize(l: &Light, bound: &Bound) -> FR<grant::Grant> {
    if l.config.shared_broker.is_some() {
        return Err(FileFail::new(Reason::SharedAccount, "shared broker"));
    }
    let (tenant, oid) = bound.pair.clone().unzip();
    let client = l.token.stored().map(|s| s.client_id).unwrap_or_default();
    let who = grant::Account { tenant: tenant.as_deref().unwrap_or_default(), client: &client, oid: oid.as_deref() };
    grant::check(&TeamsSignIn(&l.token), &l.http, &l.sign_in(), &who).await
}

/// Deletes what this command made, all by one absolute end: its items, then the upload sessions still open. A delete that
/// did not finish is counted, never the reason of the command.
async fn clean(l: &Light, progress: &Progress, token: Option<String>, limit: Duration) {
    let end = Instant::now() + limit;
    let at = tokio::time::Instant::from_std(end);
    let mut kept = 0usize;
    if let Some(token) = token {
        for item in progress.made() {
            if !matches!(tokio::time::timeout_at(at, drive::delete_item(&l.http, &token, &item.drive_id, &item.item_id)).await, Ok(true)) {
                kept += 1;
            }
        }
    }
    let open = tokio::time::timeout_at(at, progress.cancel_open(&l.http, end)).await.unwrap_or_else(|_| progress.open());
    if kept > 0 || open > 0 {
        warn("files", "cleanup did not finish", &[("items", kept.into()), ("sessions", open.into())]);
    }
}

/// Sends the files to the conversation as one message. Before the message everything runs under one deadline of
/// `limits.phase` and the time of the files at 1 MB/s: the grant, the folder, the members, each upload, each link and the second read of the members, which
/// must give the same people as the first. The items and sessions made so far live outside that phase, so a failure or the
/// deadline leaves them to a cleanup of its own, and so does a refused message. A message that may have been posted
/// (`Unknown`) leaves every item where it is: the files may be the ones the message shows. The whole send is bound to the
/// identity it started with: the account is checked again before each upload, each link and the message, and another
/// sign-in in between ends it with `binding`, as does an account that is not identified for the sign-in now. The token of
/// the chat is taken just before the message, within the time of the message.
pub async fn send(l: &Light, conv: &str, req: Request, limits: &Limits) -> FR<()> {
    send_reporting(l, conv, req, limits, |_| {}).await
}

/// `send`, telling `tell` how much of the files is up, 0 to 100.
pub async fn send_reporting(l: &Light, conv: &str, req: Request, limits: &Limits, tell: impl Fn(u8) + 'static) -> FR<()> {
    let bytes = req.items.iter().map(|i| i.data.size()).sum();
    let progress = Progress::reporting(bytes, tell);
    let token: RefCell<Option<String>> = RefCell::new(None);
    let stage = Cell::new(Stage::Upload);
    let bound = bound_of(l);
    let deadline = Instant::now() + phase_of(limits, bytes);
    // the token of the start may run out during a long upload: each step takes the one of now
    let now_token = async |first: &str| {
        let t = l.token.access_token(GRAPH).await.unwrap_or_else(|_| first.to_string());
        *token.borrow_mut() = Some(t.clone());
        t
    };
    let phase = async {
        let grant = authorize(l, &bound).await?;
        *token.borrow_mut() = Some(grant.token.clone());
        drive::ensure_folder(&l.http, &grant.token, deadline).await?;
        let me = bound.pair.as_ref().map(|p| p.1.clone()).unwrap_or_default();
        stage.set(Stage::Share);
        let before = share::current_recipients(&l.api, conv, &me).await?;
        stage.set(Stage::Upload);
        for item in &req.items {
            let graph = now_token(&grant.token).await;
            ensure_bound(l, &bound)?;
            drive::upload(&l.http, &graph, &item.name, &item.data, &limits.pace, deadline, &progress).await?;
        }
        let made = progress.made();
        if made.len() != req.items.len() {
            return Err(FileFail::new(Reason::Upload, "item"));
        }
        stage.set(Stage::Share);
        // the chat with oneself has no one to share with: no link, the message names the item
        let mut links: Vec<Option<String>> = vec![];
        for item in &made {
            let graph = now_token(&grant.token).await;
            ensure_bound(l, &bound)?;
            links.push(if before.is_empty() { None } else { Some(share::link_for(&l.http, &graph, item, &before, deadline).await?) });
        }
        if share::current_recipients(&l.api, conv, &me).await? != before {
            return Err(FileFail::new(Reason::Recipients, "changed"));
        }
        ensure_bound(l, &bound)?;
        references(&made, &links)
    };
    let refs = match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), phase).await {
        Ok(Ok(refs)) => refs,
        Ok(Err(e)) => {
            clean(l, &progress, token.take(), limits.cleanup).await;
            return Err(e);
        }
        Err(_) => {
            let reason = match stage.get() {
                Stage::Upload => Reason::Upload,
                Stage::Share => Reason::ShareDenied,
            };
            clean(l, &progress, token.take(), limits.cleanup).await;
            return Err(FileFail::new(reason, "deadline"));
        }
    };
    let post_end = tokio::time::Instant::now() + limits.post;
    let auth = match tokio::time::timeout_at(post_end, l.auth()).await {
        Ok(Ok(auth)) => Ok(auth),
        Ok(Err(e)) => {
            if matches!(e, Fail::SignedOut(_)) {
                l.signed_out.set(true);
            }
            warn("cmd", &text_of(&e), &[("type", "sendfile".into())]);
            Err(FileFail::new(Reason::Upload, ""))
        }
        Err(_) => Err(FileFail::new(Reason::Upload, "timeout")),
    }
    .and_then(|auth| ensure_bound(l, &bound).map(|_| auth));
    let auth = match auth {
        Ok(auth) => auth,
        Err(e) => {
            clean(l, &progress, token.take(), limits.cleanup).await;
            return Err(e);
        }
    };
    let post = tokio::time::timeout_at(post_end, l.chatsvc.send_files(&l.http, &auth, conv, &refs, &req.caption)).await;
    match post.unwrap_or_else(|_| Posted::Unknown("timeout".into())) {
        Posted::Sent(_) => Ok(()),
        Posted::Rejected(status) => {
            clean(l, &progress, token.take(), limits.cleanup).await;
            Err(FileFail::new(Reason::Rejected, format!("status {status}")))
        }
        Posted::Unknown(why) => Err(FileFail::new(Reason::Unknown, why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_round_trips_and_has_one_plain_sentence() {
        assert_eq!(
            ALL.map(Reason::as_str).join(","),
            "no-light,shared-account,mcas,no-grant,policy,no-drive,binding,recipients,share-denied,empty,upload,rejected,unknown"
        );
        for r in ALL {
            assert_eq!(Reason::parse(r.as_str()), Some(r));
            let s = r.sentence();
            assert!(s.ends_with('.') && !s.contains('\n') && !s.contains(['\u{2014}', '\u{2013}']));
        }
        assert_eq!(Reason::parse("other"), None);
    }

    #[test]
    fn no_grant_says_onedrive_is_closed_and_binding_names_another_identity() {
        let grant = Reason::NoGrant.sentence();
        assert!(grant.contains("no access to its OneDrive") && !grant.contains("consent"));
        let binding = Reason::Binding.sentence();
        assert!(binding.contains("different Teams identity") && !binding.contains("token"));
        for r in ALL {
            assert_eq!(r.sentence().matches(". ").count(), 0, "{}", r.as_str());
        }
    }

    #[test]
    fn limits_default_to_the_deadlines_of_the_design() {
        let l = Limits::default();
        assert_eq!((l.phase, l.post, l.cleanup), (Duration::from_secs(80), Duration::from_secs(15), Duration::from_secs(20)));
        assert_eq!(l.pace.chunk, drive::CHUNK);
    }

    #[test]
    fn the_deadline_of_a_send_grows_by_a_second_for_each_megabyte() {
        let l = Limits::default();
        assert_eq!(phase_of(&l, 999_999), Duration::from_secs(80));
        assert_eq!(phase_of(&l, 10_000_000), Duration::from_secs(90));
        assert_eq!(phase_of(&l, 3_600_000_000), Duration::from_secs(3680));
    }

    #[test]
    fn a_file_on_disk_is_read_range_by_range() {
        let path = crate::agent::testing::temp_dir().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let data = Data::Disk(std::fs::File::open(&path).unwrap(), 10);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(data.size(), 10);
        assert_eq!(data.part(3, 5).unwrap(), b"345");
        assert_eq!(data.part(8, 9).unwrap(), b"89");
        assert!(data.part(9, 10).is_err(), "shorter than it was is an error, never padded");
    }

    fn uploaded(web: &str, dav: Option<&str>) -> drive::Uploaded {
        drive::Uploaded {
            drive_id: "d".into(),
            item_id: "i".into(),
            name: "a.pdf".into(),
            web_url: web.into(),
            web_dav_url: dav.map(String::from),
            etag_guid: "g".into(),
            size: 1,
        }
    }

    #[test]
    fn a_reference_without_an_address_is_refused_before_any_post() {
        let good = uploaded("https://x.example.test/a", None);
        assert_eq!(references(std::slice::from_ref(&good), &[None]).map(|r| r.len()), Ok(1));
        assert_eq!(
            references(std::slice::from_ref(&good), &[Some("https://x.example.test/link".into())]).map(|r| r[0].content_url.clone()),
            Ok("https://x.example.test/link".into())
        );
        assert_eq!(references(&[good.clone(), good.clone()], &[None]), Err(FileFail::new(Reason::Upload, "item")));
        assert_eq!(references(&[], &[]), Err(FileFail::new(Reason::Upload, "item")));
        for blank in ["", "  ", "\t\n"] {
            let bad = uploaded(blank, None);
            assert_eq!(references(std::slice::from_ref(&bad), &[None]), Err(FileFail::new(Reason::Upload, "url")), "{blank:?}");
            assert_eq!(references(std::slice::from_ref(&good), &[Some(blank.into())]), Err(FileFail::new(Reason::Upload, "url")), "{blank:?}");
            if !blank.is_empty() {
                assert_eq!(references(&[uploaded("https://x.example.test/a", Some(blank))], &[None]), Err(FileFail::new(Reason::Upload, "url")), "{blank:?}");
            }
        }
    }

    #[test]
    fn a_command_is_read_strictly() {
        let staged = |file: &str, name: &str| Staged { file: file.into(), name: name.into() };
        let one = r#"{"files":[{"file":"0123456789abcdef.bin","name":"a b.pdf"}],"text":"hi"}"#;
        assert_eq!(parse_command(one), Some(Command { files: vec![staged("0123456789abcdef.bin", "a b.pdf")], caption: "hi".into() }));
        let two = r#"{"files":[{"file":"0123456789abcdef.bin","name":"é.pdf"},{"file":"fedcba9876543210.bin","name":"b"}]}"#;
        assert_eq!(parse_command(two).map(|c| (c.files.len(), c.caption)), Some((2, String::new())));
        let file = |i: usize| json!({ "file": format!("{i:016x}.bin"), "name": format!("f{i}") });
        let many = |n: usize| json!({ "files": (0..n).map(file).collect::<Vec<_>>() }).to_string();
        assert!(parse_command(&many(5)).is_some());
        let long = "x".repeat(256);
        let mut bad = vec![
            "{".to_string(),
            "[]".into(),
            "null".into(),
            r#"{"files":[]}"#.into(),
            r#"{"files":"a.pdf"}"#.into(),
            r#"{"files":[{"file":"0123456789abcdef.bin"}]}"#.into(),
            r#"{"files":[{"file":"0123456789abcdef.bin","name":7}]}"#.into(),
            r#"{"files":[{"file":"0123456789abcdef.bin","name":"a"}],"text":5}"#.into(),
            r#"{"files":[{"file":"../0123456789abcdef.bin","name":"a"}]}"#.into(),
            r#"{"files":[{"file":"0123456789abcdef.png","name":"a"}]}"#.into(),
            r#"{"files":[{"file":"0123456789ABCDEF.bin","name":"a"}]}"#.into(),
            r#"{"files":[{"file":"0123456789abcdef.bin","name":"a"},{"file":"0123456789abcdef.bin","name":"b"}]}"#.into(),
            many(6),
        ];
        for name in ["", " ", "  \t", "..", ".", "../x", "a/b", "a\\b", "a\u{0}b", "a\nb", long.as_str()] {
            bad.push(json!({ "files": [{ "file": "0123456789abcdef.bin", "name": name }] }).to_string());
        }
        for arg2 in bad {
            assert_eq!(parse_command(&arg2), None, "{arg2}");
        }
    }

    #[test]
    fn the_uploads_a_command_names_are_the_ones_it_owns() {
        let dir = crate::agent::testing::temp_dir();
        for f in ["0123456789abcdef.bin", "fedcba9876543210.bin", "other.bin"] {
            std::fs::write(dir.join(f), "x").expect("file");
        }
        let arg2 = json!({ "files": [{ "file": "0123456789abcdef.bin" }, { "file": "../x.bin" }, { "file": "0123456789abcdef.bin" }, { "file": 7 }, { "file": "other.bin" }], "text": 1 }).to_string();
        assert_eq!(uploads_of(&arg2), ["0123456789abcdef.bin"]);
        drop_uploads(&dir, &arg2);
        let mut left: Vec<String> = std::fs::read_dir(&dir).expect("dir").filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(left, ["fedcba9876543210.bin", "other.bin"]);
        assert!(uploads_of("{").is_empty() && uploads_of("[]").is_empty());
    }

    #[test]
    fn a_result_holds_the_reason_and_a_detail_that_is_a_fixed_word_or_nothing() {
        let r = |d: &str| FileFail::new(Reason::Upload, d).result();
        for fixed in [
            "account unknown",
            "deadline",
            "scope",
            "last-range",
            "changed",
            "self",
            "member",
            "empty",
            "input",
            "timeout",
            "network",
            "status 403",
            "status 0",
            "HTTP 404",
        ] {
            assert_eq!(r(fixed), json!({ "reason": "upload", "detail": fixed }), "{fixed}");
        }
        let long = "x".repeat(41);
        for text in [
            "secret-name.pdf",
            "contoso-my.sharepoint.com",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "simsec-client-secret",
            "status ",
            "status 403 extra",
            "status 1000",
            "HTTP ",
            "HTTP 404 Not Found",
            "HTTP 1234",
            "AADSTS53003",
            "https://x.example.test/a?b=c",
            "a\nb",
            "a=b",
            "x@example.test",
            long.as_str(),
        ] {
            assert_eq!(r(text), json!({ "reason": "upload", "detail": "" }), "{text}");
        }
        assert_eq!(FileFail::new(Reason::Unknown, "").result(), json!({ "reason": "unknown", "detail": "" }));
    }
}
