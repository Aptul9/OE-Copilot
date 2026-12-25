//! Mail that goes at a time the user approved. The mail waits as a draft in its own mailbox; this server keeps only
//! which draft, when, and what it said, in one file that survives restarts, and sends it with the same receipt as any
//! mail. Gmail's API has no scheduled send, so both providers go this way.
//!
//! A draft that no longer says what was approved is not sent. A draft deleted or sent by hand is over. A failure is
//! tried again every minute for an hour, then the mail stays in Drafts and the mailbox gets a note about it.

use crate::approval::{self, Draft, iso_ms, now_s};
use crate::communication::{Account, Args, Communication};
use crate::js::{Obj, set};
use crate::{Error, Result};
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// A time without an offset, and every time shown, is in this zone.
const ZONE: &str = "Europe/Rome";
const TICK: Duration = Duration::from_secs(5);
const RETRY_S: i64 = 60;
/// How late a mail may still go: a restart or a short outage. Later it could say something no longer true.
const LATE_S: i64 = 3600;
const MAX_AHEAD_S: i64 = 366 * 86400;
/// How long a finished mail stays in the list, and how long the note about a failed one is tried.
const KEEP_S: i64 = 7 * 86400;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Waiting,
    Sending,
    Sent,
    Unconfirmed,
    Failed,
    /// the draft was deleted, or sent by hand
    Gone,
}

const NAMES: [(Status, &str); 6] = [
    (Status::Waiting, "scheduled"),
    (Status::Sending, "sending"),
    (Status::Sent, "sent"),
    (Status::Unconfirmed, "unconfirmed"),
    (Status::Failed, "not_sent"),
    (Status::Gone, "draft_gone"),
];

#[derive(Clone)]
struct Item {
    account: String,
    draft: String,
    at: i64,
    subject: String,
    to: Vec<Value>,
    words: String,
    status: Status,
    /// a send was started: a draft gone after it most likely left
    tried: bool,
    next: i64,
    error: Option<String>,
    sent_at: Option<String>,
    /// the note about the failure went
    told: bool,
}

impl Item {
    fn json(&self) -> Value {
        json!({
            "account": self.account, "draft": self.draft, "at": self.at, "subject": self.subject, "to": self.to, "words": self.words,
            "status": self.status_name(), "tried": self.tried, "next": self.next, "error": self.error, "sent_at": self.sent_at, "told": self.told,
        })
    }

    fn from(v: &Value) -> Option<Item> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let name = text("status")?;
        let status = NAMES.iter().find(|n| n.1 == name)?.0;
        Some(Item {
            account: text("account")?,
            draft: text("draft")?,
            at: v.get("at")?.as_i64()?,
            subject: text("subject")?,
            to: v.get("to")?.as_array()?.clone(),
            words: text("words")?,
            // stopped while sending: the draft tells whether it left
            status: if status == Status::Sending { Status::Waiting } else { status },
            tried: v.get("tried")?.as_bool()?,
            next: v.get("next")?.as_i64()?,
            error: text("error"),
            sent_at: text("sent_at"),
            told: v.get("told")?.as_bool()?,
        })
    }

    fn status_name(&self) -> &'static str {
        NAMES.iter().find(|n| n.0 == self.status).map_or("", |n| n.1)
    }

    fn is(&self, account: &str, draft: &str) -> bool {
        self.account == account && self.draft == draft
    }
}

/// The scheduled mails, in memory and in their file. No file: nothing can be scheduled.
#[derive(Default)]
pub struct Schedule {
    file: Option<PathBuf>,
    list: Mutex<Vec<Item>>,
}

impl Schedule {
    /// A file that cannot be read or written turns scheduling off and is left as it is.
    pub fn open(path: &Path) -> std::result::Result<Schedule, String> {
        let list = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice::<Value>(&b)
                .ok()
                .and_then(|v| v.as_array().and_then(|l| l.iter().map(Item::from).collect::<Option<Vec<_>>>()))
                .ok_or("the file is not a list of scheduled mails")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.to_string()),
        };
        write(path, &list).map_err(|e| e.to_string())?;
        Ok(Schedule { file: Some(path.to_path_buf()), list: Mutex::new(list) })
    }

    pub fn ready(&self) -> Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        Err(Error::comm("SCHEDULE_UNAVAILABLE", "This server cannot schedule mail now: nothing was scheduled or sent"))
    }

    /// The change counts only once it is in the file.
    fn change<T>(&self, f: impl FnOnce(&mut Vec<Item>) -> T) -> Result<T> {
        self.ready()?;
        let mut list = self.list.lock().expect("schedule");
        let mut next = list.clone();
        let out = f(&mut next);
        let saved = self.file.as_deref().map(|p| write(p, &next));
        if let Some(Err(e)) = saved {
            return Err(Error::comm("SCHEDULE_UNAVAILABLE", format!("The schedule could not be saved: {e}")));
        }
        *list = next;
        Ok(out)
    }

    fn update(&self, i: &Item, f: impl FnOnce(&mut Item)) -> Result<bool> {
        self.change(|l| l.iter_mut().find(|x| x.is(&i.account, &i.draft)).map(f).is_some())
    }

    fn snapshot(&self) -> Vec<Item> {
        self.list.lock().expect("schedule").clone()
    }

    /// The draft waits for its time, or is going right now.
    pub fn holds(&self, account: &str, draft: &str) -> bool {
        self.list.lock().expect("schedule").iter().any(|i| i.is(account, draft) && matches!(i.status, Status::Waiting | Status::Sending))
    }

    /// The draft went or was deleted by another call.
    pub fn forget(&self, account: &str, draft: &str) {
        if self.holds(account, draft) {
            let _ = self.change(|l| l.retain(|i| !i.is(account, draft)));
        }
    }
}

fn write(path: &Path, list: &[Item]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(Value::Array(list.iter().map(Item::json).collect()).to_string().as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn zone() -> TimeZone {
    TimeZone::get(ZONE).expect("time zones are in the binary")
}

/// `2026-12-26T12:23`, in Italian time, or with an offset (`+01:00`, `Z`).
fn parse(text: &str) -> Option<i64> {
    let text = text.trim();
    // a date alone would be midnight, a zone in brackets would be dropped
    if !text.contains(['T', ' ']) || !text.contains(':') || text.contains('[') {
        return None;
    }
    if let Ok(t) = text.parse::<jiff::Timestamp>() {
        return Some(t.as_second());
    }
    let local: jiff::civil::DateTime = text.parse().ok()?;
    local.to_zoned(zone()).ok().map(|z| z.timestamp().as_second())
}

/// The time a call asks for, None when it sends now.
pub fn asked(x: &Args) -> Result<Option<i64>> {
    let Some(raw) = x.get("send_at").and_then(Value::as_str) else { return Ok(None) };
    if x.get("draft") == Some(&Value::Bool(true)) {
        return Err(Error::comm("INVALID_INPUT", "send_at schedules the mail and draft: true only saves it: give one of the two"));
    }
    parse(raw)
        .map(Some)
        .ok_or_else(|| Error::comm("INVALID_INPUT", "send_at must be a date and time such as 2026-12-26T12:23 (Italian time) or 2026-12-26T12:23+01:00"))
}

pub fn check_ahead(at: i64) -> Result<()> {
    let now = now_s();
    if at <= now {
        return Err(Error::comm("INVALID_INPUT", format!("send_at is in the past: it is now {}. Nothing was scheduled", shown(now))));
    }
    if at > now + MAX_AHEAD_S {
        return Err(Error::comm("INVALID_INPUT", "send_at is more than a year away. Nothing was scheduled"));
    }
    Ok(())
}

/// `Saturday 26 December 2026, 12:23 (Italian time)`
pub fn shown(at: i64) -> String {
    let Ok(t) = jiff::Timestamp::from_second(at) else { return String::new() };
    format!("{} (Italian time)", t.to_zoned(zone()).strftime("%A %-d %B %Y, %H:%M"))
}

/// The approved draft waits for its time; one already waiting takes the new time.
pub fn add(c: &Communication, a: &Account, draft: &str, d: &Draft, at: i64) -> Result<Value> {
    let item = Item {
        account: a.account_id.clone(),
        draft: draft.to_string(),
        at,
        subject: d.subject.clone(),
        to: d.to.iter().chain(&d.cc).chain(&d.bcc).cloned().collect(),
        words: d.words(),
        status: Status::Waiting,
        tried: false,
        next: at,
        error: None,
        sent_at: None,
        told: false,
    };
    c.schedule.change(|l| {
        l.retain(|i| !i.is(&a.account_id, draft));
        l.push(item);
    })?;
    Ok(json!({
        "status": "scheduled", "send_at": iso_ms(at * 1000), "when": shown(at), "draft_id": draft,
        "subject": d.subject, "to": d.to, "cc": d.cc, "bcc": d.bcc, "files": d.files,
        "note": "It waits in Drafts and the server sends it at that time. Do not wait for it or check it. Editing that draft stops it, deleting it cancels it.",
    }))
}

/// email_scheduled_list: what waits, and what happened to the ones of the last week.
pub fn list(c: &Communication, a: &Account) -> Result<Value> {
    c.schedule.ready()?;
    let mut l: Vec<Item> = c.schedule.snapshot().into_iter().filter(|i| i.account == a.account_id).collect();
    l.sort_by_key(|i| i.at);
    let items: Vec<Value> = l
        .iter()
        .map(|i| {
            let mut o = Obj::new();
            o.insert("status".into(), json!(i.status_name()));
            set(&mut o, "send_at", iso_ms(i.at * 1000).map(Value::String));
            o.insert("when".into(), json!(shown(i.at)));
            o.insert("subject".into(), json!(i.subject));
            o.insert("to".into(), json!(i.to));
            o.insert("draft_id".into(), json!(i.draft));
            set(&mut o, "sent_at", i.sent_at.clone().map(Value::String));
            set(&mut o, "error", i.error.clone().map(Value::String));
            Value::Object(o)
        })
        .collect();
    Ok(json!({"items": items}))
}

/// email_scheduled_cancel: it will not go; the draft stays.
pub fn cancel(c: &Communication, a: &Account, draft: &str) -> Result<Value> {
    let was = c.schedule.change(|l| {
        let was = l.iter().find(|i| i.is(&a.account_id, draft)).map(|i| i.status);
        l.retain(|i| !(i.is(&a.account_id, draft) && i.status == Status::Waiting));
        was
    })?;
    match was {
        Some(Status::Waiting) => Ok(json!({"status": "cancelled", "draft_id": draft, "note": "It will not be sent. The draft stays in Drafts."})),
        Some(Status::Sending) => Err(Error::comm("TOO_LATE", "This mail is being sent right now")),
        _ => Err(Error::comm("NOT_SCHEDULED", "This draft is not scheduled: see email_scheduled_list")),
    }
}

/// Sends what is due, for as long as the server runs.
pub async fn run(c: &Communication) {
    loop {
        tokio::time::sleep(TICK).await;
        tick(c, now_s()).await;
    }
}

pub async fn tick(c: &Communication, now: i64) {
    let s = &c.schedule;
    let all = s.snapshot();
    if all.iter().any(|i| old(i, now)) {
        let _ = s.change(|l| l.retain(|i| !old(i, now)));
    }
    let mut due: Vec<Item> = all.into_iter().filter(|i| i.next <= now).collect();
    due.sort_by_key(|i| i.at);
    for i in due {
        if i.status == Status::Waiting {
            go(c, &i, now).await;
        } else if i.status == Status::Failed && !i.told && !old(&i, now) {
            tell(c, &i, now).await;
        }
    }
}

fn old(i: &Item, now: i64) -> bool {
    !matches!(i.status, Status::Waiting | Status::Sending) && now > i.at + KEEP_S
}

fn gone(e: &Error) -> bool {
    matches!(e, Error::Comm { code: "NOT_FOUND", .. }) || e.to_string().contains(" 404")
}

async fn go(c: &Communication, i: &Item, now: i64) {
    let s = &c.schedule;
    let end = |status: Status, error: Option<&str>| {
        let _ = s.update(i, |x| {
            x.status = status;
            x.error = error.map(String::from);
        });
    };
    let again = |e: &Error| {
        let _ = s.update(i, |x| {
            x.status = Status::Waiting;
            x.next = now + RETRY_S;
            x.error = Some(e.to_string());
        });
    };
    if now > i.at + LATE_S {
        return end(Status::Failed, Some(&i.error.clone().unwrap_or_else(|| "the server was not running at that time".into())));
    }
    let look = async {
        let a = c.account(&i.account, "email").await?;
        let d = c.draft_shown(&a, &i.draft).await?;
        Ok((a, d))
    };
    let (a, d) = match look.await {
        Ok(v) => v,
        Err(e) if gone(&e) && i.tried => return end(Status::Unconfirmed, Some("the draft left Drafts while it was being sent: look in Sent")),
        Err(e) if gone(&e) => return end(Status::Gone, None),
        Err(e) => return again(&e),
    };
    if d.words() != i.words {
        return end(Status::Failed, Some("the draft was changed after it was scheduled"));
    }
    // cancelled or moved to another time while the draft was read, or not saved: it does not go
    let mine = s.change(|l| {
        let x = l.iter_mut().find(|x| x.is(&i.account, &i.draft) && x.status == Status::Waiting && x.at == i.at)?;
        x.status = Status::Sending;
        x.tried = true;
        Some(())
    });
    if !matches!(mine, Ok(Some(()))) {
        return;
    }
    match approval::mail(c, &a, &i.draft, &d, None).await {
        Ok(r) => {
            let _ = s.update(i, |x| {
                x.status = if r.get("status") == Some(&json!("confirmed")) { Status::Sent } else { Status::Unconfirmed };
                x.sent_at = r.get("sent_at").and_then(Value::as_str).map(String::from);
                x.error = None;
            });
        }
        Err(e) => again(&e),
    }
}

/// A note in the mailbox itself: no chat is there to say it.
async fn tell(c: &Communication, i: &Item, now: i64) {
    let note = async {
        let a = c.account(&i.account, "email").await?;
        let text = format!(
            "This scheduled email was not sent.\n\nSubject: {}\nTo: {}\nScheduled for: {}\nReason: {}\n\nIt is still in Drafts.",
            i.subject,
            approval::joined(&i.to),
            shown(i.at),
            i.error.as_deref().unwrap_or("unknown")
        );
        let x = json!({"to": [a.native], "subject": format!("Not sent: {}", i.subject), "text": text});
        c.email(&a, "send", x.as_object().expect("object")).await
    };
    let told = note.await.is_ok();
    let _ = c.schedule.update(i, |x| {
        x.told = told;
        x.next = now + RETRY_S;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let at = |t: &str| parse(t).map(|s| jiff::Timestamp::from_second(s).unwrap().to_string());
        // winter and summer time in Italy
        assert_eq!(at("2026-12-26T12:23").as_deref(), Some("2026-12-26T11:23:00Z"));
        assert_eq!(at("2027-07-01 09:00").as_deref(), Some("2027-07-01T07:00:00Z"));
        assert_eq!(at("2026-12-26T12:23+00:00").as_deref(), Some("2026-12-26T12:23:00Z"));
        assert_eq!(at("2026-12-26T12:23:00Z").as_deref(), Some("2026-12-26T12:23:00Z"));
        for t in ["", "tomorrow", "12:23", "2026-12-26", "2026-13-26T12:23", "26/12/2026 12:23", "2026-12-26T12:23[America/New_York]"] {
            assert_eq!(parse(t), None, "{t}");
        }
        assert_eq!(shown(parse("2026-12-26T12:23").unwrap()), "Saturday 26 December 2026, 12:23 (Italian time)");
        assert!(check_ahead(now_s() - 1).is_err() && check_ahead(now_s() + 60).is_ok() && check_ahead(now_s() + MAX_AHEAD_S + 60).is_err());
    }

    #[test]
    fn a_broken_file_is_left_alone() {
        let p = std::env::temp_dir().join(format!("cmcp-schedule-{}.json", std::process::id()));
        std::fs::write(&p, "[{").unwrap();
        assert!(Schedule::open(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[{");
        std::fs::remove_file(&p).unwrap();
        assert!(Schedule::open(&p).is_ok());
        std::fs::remove_file(&p).unwrap();
        assert!(Schedule::open(Path::new("/nowhere/x.json")).is_err());
        assert!(Schedule::default().ready().is_err());
    }
}
