//! The user's yes before a mail leaves an account, and the receipt after any message.
//!
//! A call that would send a mail answers `input_required` with a form (MCP 2026-07-28, elicitation): the client shows it to the
//! user and repeats the call with the answer. The mail is first saved as a draft, the form shows that draft as the mailbox
//! holds it, and the yes sends that same draft: what was read is what goes. A client that cannot show a form sends
//! nothing. `requestState` carries, signed, what the yes is for: the tool, its arguments, the draft and its content. It
//! works once. In the form the user can also let the same OpenCode session send without asking, for an hour or for a
//! time typed on a second page. With `send_at` the yes schedules that draft (schedule.rs). Chat messages go without a form.
//!
//! The receipt is the server's own check of the sent message, so the caller has no reason to read it back.

use crate::communication::{Account, Args, Communication, tool_result};
use crate::identity::{resource, resource_id};
use crate::js::{Obj, set, string, stringify, truthy, truthy_opt};
use crate::schedule;
use crate::{Error, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// How long a form may wait for its answer: as long as OpenCode lets a tool call run.
const TTL_S: i64 = 12 * 3600;
/// The form's name in inputRequests and inputResponses.
const FORM: &str = "approval";
/// How long "do not ask again" lasts, and the longest time the user can type.
const FREE_S: i64 = 3600;
const FREE_MAX_S: i64 = 7 * 86400;
/// How long after its time a scheduled mail may still get its yes.
const ANSWER_LATE_S: i64 = 300;
/// Waits before each look in Sent: Outlook files a sent message there a moment after it takes it.
const LOOKS_MS: [u64; 6] = [300, 700, 1500, 2500, 4000, 6000];
const DONE: &str = "Sent and checked by the server. Do not read it back.";
const LOOK_ONCE: &str = "Accepted, but not seen in Sent yet. Look there once before anything else, and never send it again without looking.";

/// The approvals already used, and the sessions the user lets send without asking, until they expire. A restart forgets
/// both: it asks again.
#[derive(Default)]
pub struct Approvals {
    used: Mutex<HashMap<String, i64>>,
    free: Mutex<HashMap<String, i64>>,
    /// The chat_send calls behind the upload links given and not used (files.rs), by the key in the ticket
    uploads: Mutex<HashMap<String, (i64, Args)>>,
}

impl Approvals {
    pub(crate) fn hold_upload(&self, key: &str, expires: i64, call: Args) {
        let now = now_s();
        let mut uploads = self.uploads.lock().expect("approvals");
        uploads.retain(|_, (e, _)| *e >= now);
        uploads.insert(key.to_string(), (expires, call));
    }

    /// The call of an upload link, the first time only.
    pub(crate) fn take_upload(&self, key: &str) -> Option<Args> {
        self.uploads.lock().expect("approvals").remove(key).map(|(_, call)| call)
    }

    /// True the first time only.
    fn take(&self, nonce: &str, expires: i64) -> bool {
        let now = now_s();
        let mut used = self.used.lock().expect("approvals");
        used.retain(|_, e| *e > now);
        used.insert(nonce.to_string(), expires).is_none()
    }

    fn free(&self, session: &str, seconds: i64) {
        let now = now_s();
        let mut free = self.free.lock().expect("approvals");
        free.retain(|_, e| *e > now);
        free.insert(session.to_string(), now + seconds);
    }

    /// Until when this session sends without asking, None when it asks.
    fn free_until(&self, session: Option<&str>, now: i64) -> Option<i64> {
        self.free.lock().expect("approvals").get(session?).copied().filter(|e| *e > now)
    }
}

/// A draft as the mailbox holds it.
pub struct Draft {
    pub subject: String,
    pub to: Vec<Value>,
    pub cc: Vec<Value>,
    pub bcc: Vec<Value>,
    pub reply_to: Vec<Value>,
    /// What the author wrote, as text; `quoted` when an original message follows it
    pub text: String,
    pub quoted: bool,
    pub files: Vec<String>,
    /// The body as stored, for the digest
    pub raw: String,
    /// Message-ID, which finds the sent copy
    pub internet_id: String,
}

impl Draft {
    /// Changes when anything the user was shown, or the quote under it, changes.
    fn digest(&self) -> String {
        sha(&json!([self.subject, self.to, self.cc, self.bcc, self.reply_to, self.raw, self.files]))
    }

    /// The same for a draft that waits for days: what it says and to whom, not how the mailbox stores it.
    pub fn words(&self) -> String {
        let people = |l: &[Value]| {
            let mut l: Vec<String> = l.iter().map(|v| string(Some(v)).to_lowercase()).collect();
            l.sort();
            l
        };
        sha(&json!([self.subject.trim(), people(&self.to), people(&self.cc), people(&self.bcc), people(&self.reply_to), words(&self.text), self.files]))
    }
}

/// The message as it stands in Sent.
pub struct SentCopy {
    pub id: String,
    pub thread: String,
    pub at: Option<String>,
    pub subject: String,
    pub to: Vec<Value>,
    pub cc: Vec<Value>,
    pub bcc: Vec<Value>,
    pub text: String,
}

fn s<'a>(x: &'a Args, k: &str) -> Option<&'a str> {
    x.get(k).and_then(Value::as_str)
}

fn sha(v: &Value) -> String {
    Sha256::digest(stringify(v).as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn now_s() -> i64 {
    jiff::Timestamp::now().as_second()
}

pub fn iso_ms(ms: i64) -> Option<String> {
    jiff::Timestamp::from_millisecond(ms).ok().map(|t| t.to_string())
}

/// The tools whose call sends a mail.
pub fn gated(name: &str, x: &Args) -> bool {
    match name {
        "email_send" | "email_reply" | "email_reply_all" | "email_forward" => !truthy_opt(x.get("draft")) || x.contains_key("send_at"),
        "email_draft_send" => true,
        _ => false,
    }
}

/// `30m`, `8h`, `1d`: a whole number and one unit, up to 7 days. None for anything else.
fn duration(text: &str) -> Option<i64> {
    let text = text.trim();
    let (n, unit) = [("m", 60), ("h", 3600), ("d", 86400)].into_iter().find_map(|(u, s)| Some((text.strip_suffix(u)?, s)))?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse::<i64>().ok()?.checked_mul(unit).filter(|s| (1..=FREE_MAX_S).contains(s))
}

/// The client declared form elicitation in this request (an empty object means forms only).
fn can_ask(params: &Value) -> bool {
    let caps = params.pointer("/_meta").and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities"));
    caps.and_then(|c| c.get("elicitation")).and_then(Value::as_object).is_some_and(|e| e.is_empty() || e.contains_key("form"))
}

/// The OpenCode session behind the call. It is the client's word: enough to tell one chat from another, no proof.
fn session(params: &Value) -> Option<&str> {
    params.get("_meta").and_then(|m| m.get("ai.opencode/sessionID")).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// A gated tools/call: the form, or once it is answered the receipt or the refusal.
pub async fn call(c: &Communication, name: &str, x: &Args, params: &Value, modern: bool) -> Value {
    match step(c, name, x, params, modern).await {
        Ok(Step::Ask(form)) => form,
        Ok(Step::Done(data)) => tool_result(Ok(data)),
        Err(e) => tool_result(Err(e)),
    }
}

enum Step {
    Ask(Value),
    Done(Value),
}

/// What an answered form was for, out of its signed requestState.
struct State {
    draft: Option<String>,
    /// the draft was saved by this call, so a no deletes it
    made: bool,
    shown: String,
    /// the page that asks for how long, after the one that shows the mail
    time: bool,
    nonce: String,
    expires: i64,
}

fn open_state(raw: &str, name: &str, args: &str) -> Result<State> {
    let bad = || Error::comm("APPROVAL_INVALID", "This approval does not belong to this call: nothing was sent. Make the call again");
    let r = resource("", FORM, raw).map_err(|_| bad())?;
    if r.native != name || r.ctx_str("args").as_deref() != Some(args) {
        return Err(bad());
    }
    let expires = r.ctx("exp").and_then(Value::as_i64).unwrap_or(0);
    if expires <= now_s() {
        return Err(Error::comm("APPROVAL_EXPIRED", "The approval form expired: nothing was sent. Make the call again"));
    }
    Ok(State {
        draft: r.ctx("draft").and_then(Value::as_str).map(String::from),
        made: truthy_opt(r.ctx("made")),
        shown: r.ctx_str("shown").unwrap_or_default(),
        time: truthy_opt(r.ctx("time")),
        nonce: r.ctx_str("nonce").unwrap_or_default(),
        expires,
    })
}

async fn step(c: &Communication, name: &str, x: &Args, params: &Value, modern: bool) -> Result<Step> {
    if !modern || !can_ask(params) {
        return Err(Error::comm(
            "APPROVAL_UNAVAILABLE",
            "Nothing was sent: a mail needs the user's approval in a form, and this client cannot show one (MCP 2026-07-28 with elicitation). Save it with draft: true and tell the user to send it, or call from a client that shows forms",
        ));
    }
    let op = name.strip_prefix("email_").ok_or_else(|| Error::provider("tool"))?;
    let a = c.account(s(x, "account_id").unwrap_or(""), "email").await?;
    let session = session(params);
    let at = schedule::asked(x)?;
    if at.is_some() {
        c.schedule.ready()?;
    }
    let args = sha(&Value::Object(x.clone()));
    let state = match params.get("requestState").and_then(Value::as_str) {
        Some(raw) => Some(open_state(raw, name, &args)?),
        None => None,
    };
    let answer = params.get("inputResponses").and_then(|r| r.get(FORM));
    if let (Some(st), Some(answer)) = (&state, answer) {
        // an accept is not enough: a client may accept a form nobody filled in
        let accepted = answer.get("action").and_then(Value::as_str) == Some("accept");
        let field = |k: &str| answer.get("content").and_then(|c| c.get(k)).and_then(Value::as_str).filter(|_| accepted);
        // each page answers its own question only
        let (decision, time) = if st.time { (None, field("time")) } else { (field("decision"), None) };
        if !matches!(decision, Some("send" | "send_hour")) && !(decision == Some("send_time") && session.is_some()) && time.is_none() {
            if let (true, Some(d)) = (st.made, &st.draft) {
                let _ = c.email(&a, "draft_delete", &draft_args(&a, d)).await;
            }
            return Err(Error::comm("NOT_APPROVED", "The user did not approve it: nothing was sent. Do not ask again unless the user wants it"));
        }
        let handle = st.draft.clone().ok_or_else(|| Error::provider("approval without a draft"))?;
        let draft = c.draft_shown(&a, &handle).await?;
        if let Some(t) = at.filter(|t| *t + ANSWER_LATE_S < now_s()) {
            if st.made {
                let _ = c.email(&a, "draft_delete", &draft_args(&a, &handle)).await;
            }
            return Err(Error::comm(
                "SCHEDULE_PASSED",
                format!("The answer came after {}: nothing was sent. Ask the user for a new time, or whether to send it now", schedule::shown(t)),
            ));
        }
        if draft.digest() == st.shown {
            take(c, st)?;
            let seconds = match (decision, time) {
                (Some("send_hour"), _) => Some(FREE_S),
                (Some("send_time"), _) => return Ok(Step::Ask(time_form(name, &args, &draft, None, at, (&handle, st.made)))),
                (_, Some(t)) => match duration(t) {
                    None => return Ok(Step::Ask(time_form(name, &args, &draft, Some(t), at, (&handle, st.made)))),
                    seconds => seconds,
                },
                _ => None,
            };
            if let (Some(seconds), Some(id)) = (seconds, session) {
                c.approvals.free(id, seconds);
            }
            return Ok(Step::Done(wrap(&a, deliver(c, &a, &handle, &draft, session, at).await?)));
        }
        let text = format!("The draft changed after you saw it. This is how it is now.\n\n{}", mail_text(&a, &draft, at));
        return Ok(Step::Ask(form(name, &args, &text, session.is_some(), at.is_some(), (&handle, st.made, draft.digest()))));
    }
    if let Some(t) = at {
        schedule::check_ahead(t)?;
    }
    let (handle, made) = match state.and_then(|st| st.draft.map(|d| (d, st.made))) {
        Some(d) => d,
        None if op == "draft_send" => (s(x, "draft_id").unwrap_or("").to_string(), false),
        None => {
            let mut saved = x.clone();
            saved.insert("draft".into(), json!(true));
            let r = c.email(&a, op, &saved).await?;
            (r.get("draft_id").and_then(Value::as_str).map(String::from).ok_or_else(|| Error::provider("no draft id"))?, true)
        }
    };
    let shown = c.draft_shown(&a, &handle).await.and_then(|d| {
        if d.to.is_empty() && d.cc.is_empty() && d.bcc.is_empty() { Err(Error::comm("INVALID_INPUT", "Draft has no recipients")) } else { Ok(d) }
    });
    match shown {
        Ok(d) if c.approvals.free_until(session, now_s()).is_some() => Ok(Step::Done(wrap(&a, deliver(c, &a, &handle, &d, session, at).await?))),
        Ok(d) => Ok(Step::Ask(form(name, &args, &mail_text(&a, &d, at), session.is_some(), at.is_some(), (&handle, made, d.digest())))),
        Err(e) => {
            if made {
                let _ = c.email(&a, "draft_delete", &draft_args(&a, &handle)).await;
            }
            Err(e)
        }
    }
}

/// The approved draft goes now, or waits for its time.
async fn deliver(c: &Communication, a: &Account, handle: &str, d: &Draft, session: Option<&str>, at: Option<i64>) -> Result<Value> {
    let Some(at) = at else {
        let r = mail(c, a, handle, d, session).await?;
        c.schedule.forget(&a.account_id, handle);
        return Ok(r);
    };
    let mut r = schedule::add(c, a, handle, d, at)?;
    if let (Some(until), Some(o)) = (c.approvals.free_until(session, now_s()), r.as_object_mut()) {
        set(o, "no_form_until", iso_ms(until * 1000).map(Value::String));
    }
    Ok(r)
}

fn take(c: &Communication, st: &State) -> Result<()> {
    if c.approvals.take(&st.nonce, st.expires) {
        return Ok(());
    }
    Err(Error::comm("APPROVAL_USED", "This approval was already used once: nothing was sent again. A new message needs a new call"))
}

fn draft_args(a: &Account, handle: &str) -> Args {
    let mut o = Obj::new();
    o.insert("account_id".into(), json!(a.account_id));
    o.insert("draft_id".into(), json!(handle));
    o
}

fn wrap(a: &Account, data: Value) -> Value {
    json!({"account_id": a.account_id, "provider": a.provider, "data": data})
}

/// One field only: OpenChamber gives each field its own page and does not go past an empty one, optional or not.
/// Sending without asking is offered only to a client that says which session it is.
fn form(name: &str, args: &str, message: &str, free: bool, later: bool, draft: (&str, bool, String)) -> Value {
    let verb = if later { "Schedule" } else { "Send" };
    let mut choices = vec![json!({"const": "send", "title": format!("{verb} this email")})];
    if free {
        choices.push(json!({"const": "send_hour", "title": format!("{verb}, and do not ask again in this chat for 1 hour")}));
        choices.push(json!({"const": "send_time", "title": format!("{verb}, and do not ask again for a time I choose (next page)")}));
    }
    choices.push(json!({"const": "refuse", "title": if later { "Do not schedule" } else { "Do not send" }}));
    let field = json!({"type": "string", "title": if later { "Goes out at that time only if you choose to schedule it" } else { "Goes out only if you choose to send it" }, "description": literal_markdown(message), "oneOf": choices});
    page(name, args, message, ("decision", field), draft)
}

/// The page after "a time I choose". The mail has not gone yet: it goes with a valid time.
fn time_form(name: &str, args: &str, d: &Draft, wrong: Option<&str>, at: Option<i64>, (handle, made): (&str, bool)) -> Value {
    let mut out = vec![];
    if let Some(w) = wrong {
        out.push(format!("\"{}\" is not a valid time. Nothing was sent yet.\n", w.trim().chars().take(40).collect::<String>()));
    }
    out.push("Type a number and a unit, nothing else: 30m, 8h, 1d. At most 7d.".into());
    out.push(match at {
        Some(t) => format!("When you submit, the email is scheduled for {}. Cancel schedules nothing.", schedule::shown(t)),
        None => "The email goes when you submit. Cancel sends nothing.".into(),
    });
    out.push(format!("\nTo: {}\nSubject: {}", joined(&d.to), d.subject));
    let message = out.join("\n");
    let field =
        json!({"type": "string", "title": "For how long should this chat send without asking?", "description": literal_markdown(&message), "minLength": 1});
    page(name, args, &message, ("time", field), (handle, made, d.digest()))
}

fn page(name: &str, args: &str, message: &str, (key, field): (&str, Value), (handle, made, shown): (&str, bool, String)) -> Value {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).expect("random nonce");
    let mut ctx = Obj::new();
    ctx.insert("args".into(), json!(args));
    ctx.insert("exp".into(), json!(now_s() + TTL_S));
    ctx.insert("nonce".into(), json!(crate::js::base64_url(&nonce)));
    ctx.insert("draft".into(), json!(handle));
    ctx.insert("made".into(), json!(made));
    ctx.insert("shown".into(), json!(shown));
    ctx.insert("time".into(), json!(key == "time"));
    json!({
        "resultType": "input_required",
        "inputRequests": {FORM: {"method": "elicitation/create", "params": {
            "mode": "form",
            "message": message,
            "requestedSchema": {
                "type": "object",
                "properties": {key: field},
                "required": [key],
            },
        }}},
        "requestState": resource_id("", FORM, name, ctx),
    })
}

/// A text as Markdown that reads as the text itself: nothing in it formats, hides a link's address or joins two lines.
/// OpenChamber does not draw the form's message, only its fields, and their descriptions as Markdown.
fn literal_markdown(text: &str) -> String {
    let line = |l: &str| {
        let body = l.trim_start_matches([' ', '\t']);
        let mut out: String = l[..l.len() - body.len()].chars().map(|_| '\u{a0}').collect();
        for c in body.trim_end().chars() {
            if c.is_ascii_punctuation() && !",:;/@?!'\"%".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    text.lines().map(line).collect::<Vec<_>>().join("  \n")
}

pub fn joined(l: &[Value]) -> String {
    l.iter().map(|v| string(Some(v))).collect::<Vec<_>>().join(", ")
}

fn mail_text(a: &Account, d: &Draft, at: Option<i64>) -> String {
    let mut out: Vec<String> = at.map(|t| format!("Goes out: {}", schedule::shown(t))).into_iter().collect();
    out.push(format!("From: {}", a.native));
    for (label, l) in [("To", &d.to), ("Cc", &d.cc), ("Bcc", &d.bcc), ("Replies go to", &d.reply_to)] {
        if !l.is_empty() {
            out.push(format!("{label}: {}", joined(l)));
        }
    }
    out.push(format!("Subject: {}", if d.subject.is_empty() { "(none)" } else { &d.subject }));
    if !d.files.is_empty() {
        out.push(format!("Attachments: {}", d.files.join(", ")));
    }
    out.push(String::new());
    out.push(d.text.trim().to_string());
    if d.quoted {
        out.push("\n(The original message is quoted below this text.)".into());
    }
    out.join("\n")
}

/// The texts of a chat_send or chat_edit, in order.
fn texts(x: &Args) -> Vec<String> {
    match x.get("messages").and_then(Value::as_array) {
        Some(l) => l.iter().map(|v| string(Some(v))).collect(),
        None => vec![s(x, "text").unwrap_or("").to_string()],
    }
}

fn words(t: &str) -> String {
    crate::html::html_unescape(t).chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The same words: markup, spacing and punctuation a provider rewrites do not count.
pub fn same_text(a: &str, b: &str) -> bool {
    let bare = |t: &str| t.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let (x, y) = (words(a), words(b));
    if x.is_empty() && y.is_empty() { bare(a) == bare(b) } else { x == y }
}

/// Sends the approved draft and finds it in Sent.
pub async fn mail(c: &Communication, a: &Account, handle: &str, d: &Draft, session: Option<&str>) -> Result<Value> {
    let sent = c.email(a, "draft_send", &draft_args(a, handle)).await;
    let gmail_id = sent.as_ref().ok().and_then(|r| r.get("message_id")).and_then(Value::as_str).map(String::from);
    let mut copy = None;
    for wait in LOOKS_MS {
        tokio::time::sleep(Duration::from_millis(if cfg!(feature = "test-hosts") { 1 } else { wait })).await;
        if let Ok(Some(found)) = c.sent_copy(a, d, gmail_id.as_deref()).await {
            copy = Some(found);
            break;
        }
    }
    let files = json!(d.files);
    let Some(m) = copy else {
        // no answer from the provider and nothing in Sent: the failure as it came
        sent?;
        return Ok(json!({"status": "unconfirmed", "subject": d.subject, "to": d.to, "cc": d.cc, "bcc": d.bcc, "files": files, "note": LOOK_ONCE}));
    };
    let same = m.subject.trim() == d.subject.trim() && same_text(&m.text, &d.text);
    let mut o = Obj::new();
    o.insert("status".into(), json!("confirmed"));
    set(&mut o, "sent_at", m.at.map(Value::String));
    o.insert("message_id".into(), json!(crate::identity::handle(&a.account_id, "email", &m.id)));
    if !m.thread.is_empty() {
        o.insert("thread_id".into(), json!(crate::identity::handle(&a.account_id, "email_thread", &m.thread)));
    }
    o.insert("subject".into(), json!(m.subject));
    o.insert("to".into(), json!(m.to));
    o.insert("cc".into(), json!(m.cc));
    o.insert("bcc".into(), json!(m.bcc));
    o.insert("files".into(), files);
    o.insert("text_matches".into(), json!(same));
    set(&mut o, "no_form_until", c.approvals.free_until(session, now_s()).and_then(|t| iso_ms(t * 1000)).map(Value::String));
    o.insert("note".into(), json!(if same { DONE } else { "Sent. The copy in Sent differs from the draft: tell the user." }));
    Ok(Value::Object(o))
}

/// chat_send and chat_edit: no form, the receipt in place of the provider's answer.
pub async fn chat_call(c: &Communication, name: &str, x: &Args) -> Value {
    let run = async {
        let a = c.account(s(x, "account_id").unwrap_or(""), "chat").await?;
        Ok(wrap(&a, chat(c, &a, name.trim_start_matches("chat_"), x).await?))
    };
    tool_result(run.await)
}

/// The PUT of an upload link: the file of the `chat_send` behind it, answered as chat_send answers.
pub async fn upload_call(c: &Communication, x: &Args, body: reqwest::Body) -> Result<Value> {
    let a = c.account(s(x, "account_id").unwrap_or(""), "chat").await?;
    let r = c.chat_upload(&a, x, body).await?;
    Ok(wrap(&a, one(&a, s(x, "conversation_id").unwrap_or(""), &r, &texts(x)[0])))
}

/// The receipt of a call that sends one message.
fn one(a: &Account, conversation: &str, r: &Value, asked: &str) -> Value {
    let mut o = receipt(a, conversation, r, asked);
    let done = o.get("status") == Some(&json!("confirmed"));
    o.insert("note".into(), json!(if done { DONE } else { "Not confirmed by the provider. Read the chat once before anything else." }));
    Value::Object(o)
}

async fn chat(c: &Communication, a: &Account, op: &str, x: &Args) -> Result<Value> {
    if op == "send" && x.contains_key("upload") {
        return crate::files::upload_link(c, a, x);
    }
    let conversation = s(x, "conversation_id").unwrap_or("");
    let r = if op == "send" { c.chat_send(a, x).await? } else { c.chat(a, op, x).await? };
    let list = texts(x);
    if !x.contains_key("messages") {
        return Ok(one(a, conversation, &r, &list[0]));
    }
    let sent = r.get("sent").and_then(Value::as_array).cloned().unwrap_or_default();
    let messages: Vec<Obj> = sent.iter().zip(&list).map(|(v, t)| receipt(a, conversation, v, t)).collect();
    let all = messages.len() == list.len() && messages.iter().all(|m| m.get("status") == Some(&json!("confirmed")));
    let mut o = Obj::new();
    o.insert("status".into(), json!(if all { "confirmed" } else { "partial" }));
    o.insert("messages".into(), json!(messages));
    set(&mut o, "failed", r.get("failed").cloned());
    set(&mut o, "not_sent", r.get("not_sent").cloned());
    o.insert("note".into(), json!(if all { DONE } else { "Some messages are not confirmed. Read the chat once before sending the rest." }));
    Ok(Value::Object(o))
}

/// One chat message out of the provider's own answer: Teams gives the message it shows, Slack its ts, Google Chat the
/// created message.
fn receipt(a: &Account, conversation: &str, r: &Value, asked: &str) -> Obj {
    let mut o = Obj::new();
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(String::from);
    let (ok, at, id, got) = match a.provider.as_str() {
        "teams" => {
            let m = r.get("message").filter(|m| truthy(m));
            let got = text(m.and_then(|m| m.get("text")));
            // the relay gives the newest saved message of the user: its id and time count only when it is this one
            let this = m.filter(|_| got.as_deref().is_some_and(|g| same_text(g, asked)));
            (
                r.get("status").and_then(Value::as_str) == Some("done"),
                text(this.and_then(|m| m.get("time"))),
                text(this.and_then(|m| m.get("id"))),
                this.and(got),
            )
        }
        "slack" => {
            let ts = text(r.get("ts"));
            let at = ts.as_deref().and_then(|t| t.parse::<f64>().ok()).and_then(|t| iso_ms((t * 1000.0) as i64));
            (ts.is_some() || truthy_opt(r.get("file_id")), at, text(r.get("id")), text(r.get("text")))
        }
        _ => {
            let m = r.pointer("/topic/replies/0").or_else(|| r.get("message")).filter(|m| truthy(m));
            let native = m.and_then(|m| m.pointer("/id/message_id")).filter(|v| truthy(v)).map(|v| string(Some(v)));
            let time = |k: &str| m.and_then(|m| m.get(k)).map(|v| string(Some(v))).and_then(|v| v.parse::<i64>().ok()).filter(|t| *t > 0);
            let at = time("create_time").and_then(|t| iso_ms(t / 1000));
            let id = native.clone().and_then(|n| {
                let conv = resource(&a.account_id, "conversation", conversation).ok()?;
                let thread = m.and_then(|m| m.pointer("/id/parent_id/topic_id/topic_id")).cloned().unwrap_or(json!(n));
                let mut ctx = Obj::new();
                ctx.insert("conversation".into(), json!(conv.native));
                ctx.insert("kind".into(), conv.ctx("kind").cloned().unwrap_or(json!("space")));
                ctx.insert("thread".into(), thread);
                Some(resource_id(&a.account_id, "chat_message", &n, ctx))
            });
            (native.is_some(), at, id, text(m.and_then(|m| m.get("text_body"))))
        }
    };
    o.insert("status".into(), json!(if ok { "confirmed" } else { "unconfirmed" }));
    set(&mut o, "sent_at", at.map(Value::String));
    set(&mut o, "message_id", id.map(Value::String));
    set(&mut o, "permalink", r.get("permalink").cloned());
    set(&mut o, "text_matches", got.map(|g| json!(same_text(&g, asked))));
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(provider: &str) -> Account {
        Account { account_id: format!("{provider}:1"), provider: provider.into(), native: "1".into() }
    }

    #[test]
    fn what_is_gated() {
        let x = |v: Value| v.as_object().unwrap().clone();
        for name in ["email_send", "email_reply", "email_reply_all", "email_forward"] {
            assert!(gated(name, &x(json!({"draft": false}))));
            assert!(!gated(name, &x(json!({"draft": true}))));
            assert!(gated(name, &x(json!({"draft": true, "send_at": "x"}))));
        }
        assert!(gated("email_draft_send", &x(json!({}))));
        for name in ["email_draft_update", "email_draft_delete", "email_manage", "chat_send", "chat_edit", "chat_react", "chat_delete"] {
            assert!(!gated(name, &x(json!({}))));
        }
    }

    #[test]
    fn who_can_show_a_form() {
        let p = |caps: Value| json!({"_meta": {"io.modelcontextprotocol/clientCapabilities": caps}});
        assert!(can_ask(&p(json!({"elicitation": {}}))));
        assert!(can_ask(&p(json!({"elicitation": {"form": {}, "url": {}}}))));
        assert!(!can_ask(&p(json!({"elicitation": {"url": {}}}))));
        assert!(!can_ask(&p(json!({}))));
        assert!(!can_ask(&json!({})));
    }

    #[test]
    fn a_state_is_for_one_call_once() {
        let f = form("email_send", "abc", "m", true, false, ("d", true, "x".into()));
        let raw = f["requestState"].as_str().unwrap();
        let st = open_state(raw, "email_send", "abc").ok().unwrap();
        assert_eq!((st.draft.as_deref(), st.made, st.shown.as_str()), (Some("d"), true, "x"));
        assert!(open_state(raw, "email_send", "other").is_err());
        assert!(open_state(raw, "email_reply", "abc").is_err());
        assert!(open_state(&format!("{raw}x"), "email_send", "abc").is_err());
        let used = Approvals::default();
        assert!(used.take(&st.nonce, st.expires));
        assert!(!used.take(&st.nonce, st.expires));
        assert_eq!(f["inputRequests"]["approval"]["params"]["requestedSchema"]["required"], json!(["decision"]));
    }

    #[test]
    fn an_hour_for_one_session() {
        let a = Approvals::default();
        let now = now_s();
        assert_eq!(a.free_until(Some("s1"), now), None);
        a.free("s1", FREE_S);
        assert!(a.free_until(Some("s1"), now).is_some());
        assert_eq!(a.free_until(Some("s2"), now), None);
        assert_eq!(a.free_until(None, now), None);
        assert_eq!(a.free_until(Some("s1"), now + FREE_S + 1), None);
        // offered only when the client names its session
        let choices = |hour| {
            form("email_send", "a", "m", hour, false, ("d", true, "x".into()))["inputRequests"]["approval"]["params"]["requestedSchema"]["properties"]["decision"]["oneOf"].as_array().unwrap().len()
        };
        assert_eq!((choices(true), choices(false)), (4, 2));
    }

    #[test]
    fn times_the_user_types() {
        for (t, s) in [("30m", 1800), ("4h", 14400), ("8h", 28800), (" 1d ", 86400), ("7d", 604800), ("168h", 604800)] {
            assert_eq!(duration(t), Some(s), "{t}");
        }
        for t in ["", "h", "8", "8 h", "8H", "8hours", "8h please", "-1h", "+1h", "1.5h", "0h", "8d", "169h", "1w", "1d4h", "99999999999999999999d", "è"] {
            assert_eq!(duration(t), None, "{t}");
        }
    }

    #[test]
    fn the_form_shows_the_text_as_it_is() {
        assert_eq!(
            literal_markdown("To: a@x.it\n\n# hi *you*\n  - [ok](https://evil.it/a_b)\n1. <b>"),
            "To: a@x\\.it  \n  \n\\# hi \\*you\\*  \n\u{a0}\u{a0}\\- \\[ok\\]\\(https://evil\\.it/a\\_b\\)  \n1\\. \\<b\\>"
        );
        let f = form("email_send", "abc", "To: Bob\n\nhello", false, false, ("d", true, "x".into()));
        let p = &f["inputRequests"]["approval"]["params"];
        assert_eq!(
            (p["message"].as_str(), p["requestedSchema"]["properties"]["decision"]["description"].as_str()),
            (Some("To: Bob\n\nhello"), Some("To: Bob  \n  \nhello"))
        );
    }

    #[test]
    fn texts_compared_by_their_words() {
        assert!(same_text("ciao, è *fatto*\nvedi https://x.it/a?b=1&c=2", "ciao, è fatto vedi <https://x.it/a?b=1&amp;c=2>"));
        assert!(!same_text("yes", "no"));
        assert!(same_text("👍", " 👍"));
        assert!(!same_text("👍", "👎"));
    }

    #[test]
    fn receipts_by_provider() {
        let t = receipt(&account("teams"), "c", &json!({"status": "done", "message": {"id": "h", "time": "2026-12-24T10:00:00Z", "text": "hi"}}), "hi");
        assert_eq!(Value::Object(t), json!({"status": "confirmed", "sent_at": "2026-12-24T10:00:00Z", "message_id": "h", "text_matches": true}));
        // done, but the newest saved message is an older one
        let t = receipt(&account("teams"), "c", &json!({"status": "done", "message": {"id": "h", "time": "x", "text": "old"}}), "hi");
        assert_eq!(Value::Object(t), json!({"status": "confirmed"}));
        let t = receipt(&account("teams"), "c", &json!({"ok": true}), "hi");
        assert_eq!(Value::Object(t), json!({"status": "unconfirmed"}));
        let l = receipt(&account("slack"), "c", &json!({"ts": "1700000000.000100", "id": "h", "text": "a &amp; b"}), "a & b");
        assert_eq!(Value::Object(l), json!({"status": "confirmed", "sent_at": "2023-11-14T22:13:20Z", "message_id": "h", "text_matches": true}));
        let conv = resource_id("gchat:1", "conversation", "space1", json!({"kind": "dm"}).as_object().unwrap().clone());
        let made = json!({"topic": {"replies": [{"id": {"message_id": "m1", "parent_id": {"topic_id": {"topic_id": "t1"}}}, "create_time": "1700000000000000", "text_body": "hi"}]}});
        let g = receipt(&account("gchat"), &conv, &made, "hi");
        assert_eq!((g["status"].clone(), g["sent_at"].clone(), g["text_matches"].clone()), (json!("confirmed"), json!("2023-11-14T22:13:20Z"), json!(true)));
        let r = resource("gchat:1", "chat_message", g["message_id"].as_str().unwrap()).ok().unwrap();
        assert_eq!((r.native.as_str(), r.ctx_str("conversation").as_deref(), r.ctx_str("thread").as_deref()), ("m1", Some("space1"), Some("t1")));
    }
}
