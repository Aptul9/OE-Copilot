//! The user's yes before anything leaves an account, and the receipt after it.
//!
//! A call that would send answers `input_required` with a form (MCP 2026-07-28, elicitation): the client shows it to the
//! user and repeats the call with the answer. A mail is first saved as a draft, the form shows that draft as the mailbox
//! holds it, and the yes sends that same draft: what was read is what goes. A client that cannot show a form sends
//! nothing. `requestState` carries, signed, what the yes is for: the tool, its arguments, the draft and its content. It
//! works once.
//!
//! The receipt is the server's own check of the sent message, so the caller has no reason to read it back.

use crate::communication::{Account, Args, Communication, tool_result};
use crate::identity::{resource, resource_id};
use crate::js::{Obj, set, string, stringify, truthy, truthy_opt};
use crate::{Error, Result, unsupported};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// How long a form may wait for its answer: as long as OpenCode lets a tool call run.
const TTL_S: i64 = 12 * 3600;
/// The form's name in inputRequests and inputResponses.
const FORM: &str = "approval";
/// Waits before each look in Sent: Outlook files a sent message there a moment after it takes it.
const LOOKS_MS: [u64; 6] = [300, 700, 1500, 2500, 4000, 6000];
const DONE: &str = "Sent and checked by the server. Do not read it back.";
const LOOK_ONCE: &str = "Accepted, but not seen in Sent yet. Look there once before anything else, and never send it again without looking.";

/// The approvals already used, until they expire.
#[derive(Default)]
pub struct Approvals(Mutex<HashMap<String, i64>>);

impl Approvals {
    /// True the first time only.
    fn take(&self, nonce: &str, expires: i64) -> bool {
        let now = now_s();
        let mut used = self.0.lock().expect("approvals");
        used.retain(|_, e| *e > now);
        used.insert(nonce.to_string(), expires).is_none()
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

fn now_s() -> i64 {
    jiff::Timestamp::now().as_second()
}

pub fn iso_ms(ms: i64) -> Option<String> {
    jiff::Timestamp::from_millisecond(ms).ok().map(|t| t.to_string())
}

/// The tools whose call puts words in front of someone else.
pub fn gated(name: &str, x: &Args) -> bool {
    match name {
        "email_send" | "email_reply" | "email_reply_all" | "email_forward" => !truthy_opt(x.get("draft")),
        "email_draft_send" | "chat_send" | "chat_edit" => true,
        _ => false,
    }
}

/// The client declared form elicitation in this request (an empty object means forms only).
fn can_ask(params: &Value) -> bool {
    let caps = params.pointer("/_meta").and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities"));
    caps.and_then(|c| c.get("elicitation")).and_then(Value::as_object).is_some_and(|e| e.is_empty() || e.contains_key("form"))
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
        nonce: r.ctx_str("nonce").unwrap_or_default(),
        expires,
    })
}

async fn step(c: &Communication, name: &str, x: &Args, params: &Value, modern: bool) -> Result<Step> {
    if !modern || !can_ask(params) {
        return Err(Error::comm(
            "APPROVAL_UNAVAILABLE",
            "Nothing was sent: sending needs the user's approval in a form, and this client cannot show one (MCP 2026-07-28 with elicitation). Save it with draft: true and tell the user to send it, or call from a client that shows forms",
        ));
    }
    let (family, op) = name.split_once('_').ok_or_else(|| Error::provider("tool"))?;
    let a = c.account(s(x, "account_id").unwrap_or(""), family).await?;
    let args = sha(&Value::Object(x.clone()));
    let state = match params.get("requestState").and_then(Value::as_str) {
        Some(raw) => Some(open_state(raw, name, &args)?),
        None => None,
    };
    let answer = params.get("inputResponses").and_then(|r| r.get(FORM));
    if let (Some(st), Some(answer)) = (&state, answer) {
        // an accept is not enough: a client may accept a form nobody filled in
        let yes = answer.get("action").and_then(Value::as_str) == Some("accept") && answer.pointer("/content/decision").and_then(Value::as_str) == Some("send");
        if !yes {
            if let (true, Some(d)) = (st.made, &st.draft) {
                let _ = c.email(&a, "draft_delete", &draft_args(&a, d)).await;
            }
            let note = answer.pointer("/content/note").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty());
            let said = note.map(|n| format!(" The user wrote: {n}")).unwrap_or_default();
            return Err(Error::comm(
                "NOT_APPROVED",
                format!("The user did not approve it: nothing was sent. Do not ask again unless the user wants it.{said}"),
            ));
        }
        if family == "chat" {
            take(c, st)?;
            return Ok(Step::Done(wrap(&a, chat(c, &a, op, x).await?)));
        }
        let handle = st.draft.clone().ok_or_else(|| Error::provider("approval without a draft"))?;
        let draft = c.draft_shown(&a, &handle).await?;
        if draft.digest() == st.shown {
            take(c, st)?;
            return Ok(Step::Done(wrap(&a, mail(c, &a, &handle, &draft).await?)));
        }
        let text = format!("The draft changed after you saw it. This is how it is now.\n\n{}", mail_text(&a, &draft));
        return Ok(Step::Ask(form(name, &args, &text, "Send this email", Some((&handle, st.made, draft.digest())))));
    }
    if family == "chat" {
        let (text, title) = chat_text(c, &a, op, x).await?;
        return Ok(Step::Ask(form(name, &args, &text, title, None)));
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
        Ok(d) => Ok(Step::Ask(form(name, &args, &mail_text(&a, &d), "Send this email", Some((&handle, made, d.digest()))))),
        Err(e) => {
            if made {
                let _ = c.email(&a, "draft_delete", &draft_args(&a, &handle)).await;
            }
            Err(e)
        }
    }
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

fn form(name: &str, args: &str, message: &str, yes: &str, draft: Option<(&str, bool, String)>) -> Value {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).expect("random nonce");
    let mut ctx = Obj::new();
    ctx.insert("args".into(), json!(args));
    ctx.insert("exp".into(), json!(now_s() + TTL_S));
    ctx.insert("nonce".into(), json!(crate::js::base64_url(&nonce)));
    if let Some((handle, made, shown)) = draft {
        ctx.insert("draft".into(), json!(handle));
        ctx.insert("made".into(), json!(made));
        ctx.insert("shown".into(), json!(shown));
    }
    json!({
        "resultType": "input_required",
        "inputRequests": {FORM: {"method": "elicitation/create", "params": {
            "mode": "form",
            "message": message,
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "decision": {"type": "string", "title": "Goes out only if you choose to send it", "description": literal_markdown(message), "oneOf": [{"const": "send", "title": yes}, {"const": "refuse", "title": "Do not send"}]},
                    "note": {"type": "string", "title": "What to change (only if you do not send)", "maxLength": 2000},
                },
                "required": ["decision"],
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

fn joined(l: &[Value]) -> String {
    l.iter().map(|v| string(Some(v))).collect::<Vec<_>>().join(", ")
}

fn mail_text(a: &Account, d: &Draft) -> String {
    let mut out = vec![format!("From: {}", a.native)];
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

/// The form's text, after the checks the send itself makes: a call that cannot work never reaches the user.
async fn chat_text(c: &Communication, a: &Account, op: &str, x: &Args) -> Result<(String, &'static str)> {
    if x.contains_key("messages") && ["text", "files", "message_id", "mentions"].iter().any(|k| x.contains_key(*k)) {
        return Err(Error::comm("INVALID_INPUT", "messages goes alone: no text, files, message_id or mentions with it"));
    }
    if a.provider == "teams" && x.get("thread_id").is_some_and(truthy) {
        return unsupported(&a.provider, "threads");
    }
    let list = texts(x);
    for t in &list {
        let mut one = x.clone();
        one.remove("messages");
        one.insert("text".into(), json!(t));
        c.chat(a, &format!("check_{op}"), &one).await?;
    }
    let mut out =
        vec![format!("From: {}", c.account_label(a).await), format!("Chat: {}", c.conversation_label(a, s(x, "conversation_id").unwrap_or("")).await)];
    if op == "edit" {
        out.push("New text of a message you already sent there".into());
    } else if x.get("message_id").is_some_and(truthy) {
        out.push("As a reply to a message in that chat".into());
    } else if x.get("thread_id").is_some_and(truthy) {
        out.push("In a thread of that chat".into());
    }
    let files: Vec<String> = x.get("files").and_then(Value::as_array).map(|l| l.iter().map(|f| string(f.get("name"))).collect()).unwrap_or_default();
    if !files.is_empty() {
        out.push(format!("Files: {}", files.join(", ")));
    }
    if list.len() > 1 {
        for (i, t) in list.iter().enumerate() {
            out.push(format!("\nMessage {} of {}:\n{t}", i + 1, list.len()));
        }
    } else {
        out.push(format!("\n{}", list[0]));
    }
    Ok((out.join("\n"), if op == "edit" { "Change the message" } else { "Send this message" }))
}

/// The same words: markup, spacing and punctuation a provider rewrites do not count.
pub fn same_text(a: &str, b: &str) -> bool {
    let words = |t: &str| crate::html::html_unescape(t).chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let bare = |t: &str| t.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let (x, y) = (words(a), words(b));
    if x.is_empty() && y.is_empty() { bare(a) == bare(b) } else { x == y }
}

/// Sends the approved draft and finds it in Sent.
async fn mail(c: &Communication, a: &Account, handle: &str, d: &Draft) -> Result<Value> {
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
    o.insert("matches_approved".into(), json!(same));
    o.insert("note".into(), json!(if same { DONE } else { "Sent. The copy in Sent differs from the approved text: tell the user." }));
    Ok(Value::Object(o))
}

async fn chat(c: &Communication, a: &Account, op: &str, x: &Args) -> Result<Value> {
    let conversation = s(x, "conversation_id").unwrap_or("");
    let r = if op == "send" { c.chat_send(a, x).await? } else { c.chat(a, op, x).await? };
    let list = texts(x);
    if !x.contains_key("messages") {
        let mut o = receipt(a, conversation, &r, &list[0]);
        let done = o.get("status") == Some(&json!("confirmed"));
        o.insert("note".into(), json!(if done { DONE } else { "Not confirmed by the provider. Read the chat once before anything else." }));
        return Ok(Value::Object(o));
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
fn receipt(a: &Account, conversation: &str, r: &Value, approved: &str) -> Obj {
    let mut o = Obj::new();
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(String::from);
    let (ok, at, id, got) = match a.provider.as_str() {
        "teams" => {
            let m = r.get("message").filter(|m| truthy(m));
            let got = text(m.and_then(|m| m.get("text")));
            // the relay gives the newest saved message of the user: its id and time count only when it is this one
            let this = m.filter(|_| got.as_deref().is_some_and(|g| same_text(g, approved)));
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
    set(&mut o, "matches_approved", got.map(|g| json!(same_text(&g, approved))));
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
        }
        for name in ["email_draft_send", "chat_send", "chat_edit"] {
            assert!(gated(name, &x(json!({}))));
        }
        for name in ["email_draft_update", "email_draft_delete", "email_manage", "chat_react", "chat_delete", "chat_read"] {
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
        let f = form("chat_send", "abc", "m", "Send", None);
        let raw = f["requestState"].as_str().unwrap();
        let st = open_state(raw, "chat_send", "abc").ok().unwrap();
        assert!(open_state(raw, "chat_send", "other").is_err());
        assert!(open_state(raw, "chat_edit", "abc").is_err());
        assert!(open_state(&format!("{raw}x"), "chat_send", "abc").is_err());
        let used = Approvals::default();
        assert!(used.take(&st.nonce, st.expires));
        assert!(!used.take(&st.nonce, st.expires));
        assert_eq!(f["inputRequests"]["approval"]["params"]["requestedSchema"]["required"], json!(["decision"]));
    }

    #[test]
    fn the_form_shows_the_text_as_it_is() {
        assert_eq!(literal_markdown("To: a@x.it\n\n# hi *you*\n  - [ok](https://evil.it/a_b)\n1. <b>"), "To: a@x\\.it  \n  \n\\# hi \\*you\\*  \n\u{a0}\u{a0}\\- \\[ok\\]\\(https://evil\\.it/a\\_b\\)  \n1\\. \\<b\\>");
        let f = form("chat_send", "abc", "Chat: Bob\n\nhello", "Send", None);
        let p = &f["inputRequests"]["approval"]["params"];
        assert_eq!((p["message"].as_str(), p["requestedSchema"]["properties"]["decision"]["description"].as_str()), (Some("Chat: Bob\n\nhello"), Some("Chat: Bob  \n  \nhello")));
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
        assert_eq!(Value::Object(t), json!({"status": "confirmed", "sent_at": "2026-12-24T10:00:00Z", "message_id": "h", "matches_approved": true}));
        // done, but the newest saved message is an older one
        let t = receipt(&account("teams"), "c", &json!({"status": "done", "message": {"id": "h", "time": "x", "text": "old"}}), "hi");
        assert_eq!(Value::Object(t), json!({"status": "confirmed"}));
        let t = receipt(&account("teams"), "c", &json!({"ok": true}), "hi");
        assert_eq!(Value::Object(t), json!({"status": "unconfirmed"}));
        let l = receipt(&account("slack"), "c", &json!({"ts": "1700000000.000100", "id": "h", "text": "a &amp; b"}), "a & b");
        assert_eq!(Value::Object(l), json!({"status": "confirmed", "sent_at": "2023-11-14T22:13:20Z", "message_id": "h", "matches_approved": true}));
        let conv = resource_id("gchat:1", "conversation", "space1", json!({"kind": "dm"}).as_object().unwrap().clone());
        let made = json!({"topic": {"replies": [{"id": {"message_id": "m1", "parent_id": {"topic_id": {"topic_id": "t1"}}}, "create_time": "1700000000000000", "text_body": "hi"}]}});
        let g = receipt(&account("gchat"), &conv, &made, "hi");
        assert_eq!(
            (g["status"].clone(), g["sent_at"].clone(), g["matches_approved"].clone()),
            (json!("confirmed"), json!("2023-11-14T22:13:20Z"), json!(true))
        );
        let r = resource("gchat:1", "chat_message", g["message_id"].as_str().unwrap()).ok().unwrap();
        assert_eq!((r.native.as_str(), r.ctx_str("conversation").as_deref(), r.ctx_str("thread").as_deref()), ("m1", Some("space1"), Some("t1")));
    }
}
