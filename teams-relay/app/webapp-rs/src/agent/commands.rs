//! The commands of the web app run by a light account (src/agent/light/commands.ts): through chatsvc, without a page.
//! Call controls (answer, hangup, mute) have their own lane, so a chat-list read or a message never holds one up.

use super::calls::{JoinDispatchError, NativeCalls};
use super::chatsvc::Part;
use super::files::{self, FileFail, Limits, Reason};
use super::hold::{self, SignIn};
use super::media::image_key;
use super::run::{FileTask, Light, in_app, mark_viewing};
use super::store::{PendingCommand, SavedMessage};
use super::{Fail, R, info, js_trim, now_ms, now_s, text_of, warn};
use crate::calling::meeting::{MeetingNote, Target, is_live, live_target, parse_link};
use crate::push::notify::keep_slot;
use crate::state::{cmd_progress_key, cmd_result_key, key, meeting_key, members_key};
use serde_json::{Map, Value, json};
use std::rc::Rc;

/// Seconds a command may wait for the agent: older ones end as failed without touching Teams.
pub const COMMAND_MAX_AGE: i64 = 120;
/// Seconds after its tap a relay no longer places a call (src/agent/commands/call.ts): its computer may have slept.
const CALL_MAX_AGE: i64 = 25;

/// The commands a light account cannot run: they need the Teams page.
pub(crate) const LIGHT_UNSUPPORTED: [&str; 6] = ["call", "answer", "hangup", "mute", "join", "joinlink"];
const CALL_LANE: [&str; 5] = ["answer", "hangup", "mute", "join", "joinlink"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Lane {
    All,
    Calls,
    Other,
}

/// arg2 of a command as JSON: an object, else the empty arguments (parseArgs).
fn args(arg2: &str) -> Map<String, Value> {
    crate::state::object(Some(arg2)).unwrap_or_default()
}

/// A text field of the arguments: of the wrong type it reads as empty.
fn text(a: &Map<String, Value>, k: &str) -> String {
    a.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// The parts of a message with people tagged; one part of another shape gives none.
fn parts(a: &Map<String, Value>) -> Vec<Part> {
    let Some(list) = a.get("parts").and_then(Value::as_array) else { return vec![] };
    let mut out = vec![];
    for p in list {
        match (p.get("text").and_then(Value::as_str), p.get("mention").and_then(Value::as_str)) {
            (Some(t), _) => out.push(Part::Text(t.into())),
            (None, Some(m)) => out.push(Part::Mention(m.into())),
            _ => return vec![],
        }
    }
    out
}

/// The messages of a chat through chatsvc, the images saved before kept for the same messages; an image not saved yet
/// is fetched with the chatsvc token.
pub async fn save_chat(l: &Rc<Light>, chat: &str) -> R<bool> {
    let Some(id) = l.list.borrow().ids.get(chat).cloned() else { return Ok(false) };
    let auth = l.auth().await?;
    let read_by = |mids: &[String]| l.store.read_by_cache(mids);
    let Some(messages) = l.chatsvc.fetch_chat_messages(&l.http, &auth, &id, &read_by).await else { return Ok(false) };
    let prev: Vec<Map<String, Value>> = l.store.messages(chat);
    let before_of = |mid: &str| prev.iter().find(|m| m.get("mid").and_then(Value::as_str) == Some(mid));
    let mut kept: Vec<SavedMessage> = vec![];
    for m in messages {
        let Some(extra) = m.extra.clone() else {
            kept.push(m);
            continue;
        };
        let before = before_of(&m.mid);
        let mut extra = extra;
        if let Some(Value::Array(images)) = extra.get("images").cloned()
            && !images.is_empty()
        {
            let mut resolved = vec![];
            for (i, im) in images.iter().enumerate() {
                let saved = before
                    .and_then(|b| b.get("images"))
                    .and_then(|x| x.get(i))
                    .and_then(|x| x.get("f"))
                    .and_then(Value::as_str)
                    .filter(|f| !f.is_empty())
                    .map(String::from);
                let url = im.get("url").and_then(Value::as_str).unwrap_or("");
                let f = match saved {
                    Some(f) => Some(f),
                    None if !url.is_empty() => l.media.image(&image_key(chat, &m.mid, i), url, &auth.token).await,
                    None => None,
                };
                resolved.push(match f {
                    Some(f) => json!({ "f": f, "w": im.get("w").cloned().unwrap_or(json!(0)), "h": im.get("h").cloned().unwrap_or(json!(0)) }),
                    None => im.clone(),
                });
            }
            extra.insert("images".into(), Value::Array(resolved));
        }
        if let Some(av) = before.and_then(|b| b.get("av")).filter(|v| crate::js::truthy(v)) {
            extra.insert("av".into(), av.clone());
        }
        let seen = before.and_then(|b| b.get("status")).and_then(Value::as_str).filter(|s| s.to_lowercase().contains("seen"));
        match seen {
            Some(s) => {
                extra.insert("status".into(), json!(s));
            }
            None => {
                if let Some(s) = m.extra.as_ref().and_then(|e| e.get("status")) {
                    extra.insert("status".into(), s.clone());
                }
            }
        }
        kept.push(SavedMessage { extra: Some(extra), ..m });
    }
    l.store.save_chat_messages(chat, &kept).map_err(|e| Fail::Other(e.to_string()))?;
    Ok(true)
}

/// The chat read: in the app at once, on Teams at its last message, with the items of the Activity feed it has.
pub async fn mark_read(l: &Rc<Light>, chat: &str) {
    let id = l.list.borrow().ids.get(chat).cloned();
    l.store.mark_chat_read(chat);
    let Some(id) = id else {
        warn("light", "mark read: no conversation id", &[("chat", chat.into())]);
        return;
    };
    let items = l.unread_feed.borrow_mut().remove(&id).unwrap_or_default();
    for (activity, _) in &items {
        l.store.mark_activity_read(activity);
    }
    match l.auth().await {
        Ok(auth) => {
            let last = l.store.messages(chat).last().and_then(|m| m.get("mid").and_then(Value::as_str).map(String::from));
            l.chatsvc.mark_read(&l.http, &auth, &id, last.as_deref()).await;
            for (_, mid) in &items {
                l.chatsvc.mark_message_read(&l.http, &auth, "48:notifications", mid).await;
            }
        }
        Err(e) => warn("light", &format!("mark read: {}", text_of(&e)), &[("chat", chat.into())]),
    }
}

/// The messages of the first chats of the list that have none saved, two at a time, as the browser agent of a relay
/// does (prefetchChats): its API answers with them before anyone opened the chat. `tried`: the chats asked already.
pub async fn prefetch_chats(l: &Rc<Light>, tried: &mut std::collections::HashSet<String>) {
    let new = |c: &super::store::ChatEntry| !tried.contains(&c.name) && l.store.messages(&c.name).is_empty();
    let chats: Vec<String> = l.store.chats().into_iter().take(20).filter(new).take(2).map(|c| c.name).collect();
    for chat in chats {
        // a chat not in the list read yet is asked again
        if l.list.borrow().ids.contains_key(&chat) {
            let _ = save_chat(l, &chat).await;
            tried.insert(chat);
        }
    }
}

/// After an action on a message: the chat stays the one in use, its messages saved again, the list read soon.
async fn after(l: &Rc<Light>, chat: &str, ok: bool, since: i64) -> &'static str {
    mark_viewing(&l.store, chat, since);
    l.store.set_state(key::ACTIVE_CHAT, chat);
    let _ = save_chat(l, chat).await;
    l.due_list.set(l.due_list.get().min(now_ms() + 1500));
    if ok { "done" } else { "failed" }
}

fn open_failed(l: &Light, id: i64, reason: &str) -> &'static str {
    l.store.set_state(&cmd_result_key(id), &crate::js::stringify(&json!({ "reason": reason })));
    "failed"
}

/// A command of a relay that failed, with why; the slots of the server keep no reason.
fn failed_for(l: &Light, id: i64, reason: &str) -> &'static str {
    if l.config.relay { open_failed(l, id, reason) } else { "failed" }
}

/// The people a message tags are all in the chat. A relay sends nothing otherwise, as its browser agent does; a slot of
/// the server sends the name as text.
fn taggable(l: &Light, parts: &[Part], people: &[(String, String)]) -> bool {
    !l.config.relay || parts.iter().all(|p| !matches!(p, Part::Mention(n) if !people.iter().any(|x| x.0 == *n)))
}

/// The conversation of the chat and the token for chatsvc, or None.
async fn target(l: &Rc<Light>, chat: &str) -> R<Option<(String, super::api::TeamsAuth)>> {
    let Some(id) = l.list.borrow().ids.get(chat).cloned() else { return Ok(None) };
    Ok(Some((id, l.auth().await?)))
}

/// The other people of the chat, named: name and mri.
pub async fn people_of(l: &Rc<Light>, chat: &str) -> R<Option<Vec<(String, String)>>> {
    let Some(id) = l.list.borrow().ids.get(chat).cloned() else { return Ok(None) };
    let mris = l.list.borrow().members.get(&id).cloned().unwrap_or_default();
    let missing: Vec<String> = mris.iter().filter(|m| !l.people.borrow().contains_key(*m)).cloned().collect();
    if !missing.is_empty() {
        let found = l.api.people(&missing).await?;
        l.people.borrow_mut().extend(found);
    }
    let people = l.people.borrow();
    Ok(Some(mris.iter().filter_map(|m| people.get(m).map(|p| (p.display_name.clone(), m.clone()))).collect()))
}

/// The target of a join as the worker reads it (`join::target_of`): sent in memory, never stored.
fn target_json(t: &Target) -> Value {
    let mut o = Map::new();
    match t {
        Target::Code { code, passcode } => {
            o.insert("code".into(), json!(code));
            if let Some(p) = passcode {
                o.insert("passcode".into(), json!(p));
            }
        }
        Target::Ids { thread, tenant, organizer, data } => {
            o.insert("thread".into(), json!(thread));
            o.insert("tenant".into(), json!(tenant));
            o.insert("organizer".into(), json!(organizer));
            if let Some(d) = data {
                o.insert("data".into(), d.clone());
            }
        }
    }
    Value::Object(o)
}

/// The owner and the epoch of the slot row a command was queued under.
fn queued_under(a: &Map<String, Value>) -> (String, Option<i64>) {
    (text(a, "owner"), a.get("epoch").and_then(Value::as_i64))
}

/// The binding of the current child is the one the command was queued under and the one the held work was made under.
fn bound(calls: &NativeCalls, (owner, epoch): &(String, Option<i64>), stamp: &SignIn) -> bool {
    calls.join_binding().is_some_and(|b| b.owner == *owner && Some(b.epoch) == *epoch && b.stamp == *stamp)
}

/// Why a handle that is not held is refused: `expired` when this host has native calls, else there is nothing to join
/// with.
fn gone(l: &Light, calls: Option<&Rc<NativeCalls>>, id: i64) -> &'static str {
    open_failed(l, id, if calls.is_some() { "expired" } else { "unsupported" })
}

/// The worker joins, or the reason it did not. Nothing is awaited between the binding that was compared and the send.
async fn dispatch(l: &Light, calls: &NativeCalls, stamp: &SignIn, args: Map<String, Value>, no_target: &str, id: i64) -> &'static str {
    match calls.join_with_binding(stamp, args).await {
        Ok(()) => "done",
        Err(JoinDispatchError::Rebound) => open_failed(l, id, "rebound"),
        Err(JoinDispatchError::Worker(e)) => match e.as_str() {
            "call already active" => open_failed(l, id, "busy"),
            "bad target" => open_failed(l, id, no_target),
            _ => "failed",
        },
    }
}

/// The binding of a held observation no longer holds: the observation goes, `call_join` follows the sample and the
/// command is refused.
fn rebound(l: &Light, calls: &NativeCalls, chat: &str, id: i64) -> &'static str {
    hold::forget_observation(l.config.slot, chat);
    calls.refresh_join();
    open_failed(l, id, "rebound")
}

/// Entry A: the observed thread is read again and joined, only if it is the thread the chat list still names.
async fn join_chat(l: &Rc<Light>, calls: Option<Rc<NativeCalls>>, chat: &str, a: &Map<String, Value>, id: i64) -> R<&'static str> {
    let slot = l.config.slot;
    let under = queued_under(a);
    let obs = text(a, "obs");
    let held = hold::observation(slot, &obs).filter(|o| o.chat == chat);
    let (Some(calls), Some(held)) = (calls.clone(), held) else { return Ok(gone(l, calls.as_ref(), id)) };
    if !bound(&calls, &under, &held.stamp) {
        return Ok(rebound(l, &calls, chat, id));
    }
    if l.list.borrow().ids.get(chat) != Some(&held.thread) {
        return Ok(open_failed(l, id, "stale-chat"));
    }
    let read = async {
        let auth = l.auth().await?;
        l.chatsvc.thread_properties(&l.http, &auth, &held.thread).await
    };
    // a thread that cannot be read proves nothing about the meeting: only a refused sign-in is an error
    let properties = match read.await {
        Ok(p) => p,
        Err(e @ Fail::SignedOut(_)) => return Err(e),
        Err(_) => None,
    };
    let Some(properties) = properties else { return Ok(open_failed(l, id, "not-live")) };
    let now = now_s();
    let Some(target) = live_target(&held.thread, &properties, now) else {
        return Ok(open_failed(l, id, if is_live(&properties, now) { "no-target" } else { "not-live" }));
    };
    // no await from here to the send
    if hold::observation(slot, &obs).as_ref() != Some(&held) {
        return Ok(open_failed(l, id, "expired"));
    }
    if l.list.borrow().ids.get(chat) != Some(&held.thread) {
        return Ok(open_failed(l, id, "stale-chat"));
    }
    if !bound(&calls, &under, &held.stamp) {
        return Ok(rebound(l, &calls, chat, id));
    }
    let mut args = Map::new();
    args.insert("via".into(), json!("chat"));
    args.insert("target".into(), target_json(&target));
    args.insert("name".into(), json!(chat));
    args.insert("expect".into(), json!(held.thread));
    Ok(dispatch(l, &calls, &held.stamp, args, "no-target", id).await)
}

/// Entry B: the held link is consumed whatever follows, and joined if it is a link and the binding still holds.
async fn join_link(l: &Rc<Light>, calls: Option<Rc<NativeCalls>>, a: &Map<String, Value>, id: i64) -> &'static str {
    let under = queued_under(a);
    let Some((link, stamp)) = hold::take_input(l.config.slot, &text(a, "input")) else { return gone(l, calls.as_ref(), id) };
    let Some(target) = parse_link(&link) else { return open_failed(l, id, "bad-link") };
    drop(link);
    let Some(calls) = calls else { return open_failed(l, id, "rebound") };
    if !bound(&calls, &under, &stamp) {
        calls.refresh_join();
        return open_failed(l, id, "rebound");
    }
    let mut args = Map::new();
    args.insert("via".into(), json!("link"));
    args.insert("target".into(), target_json(&target));
    dispatch(l, &calls, &stamp, args, "bad-link", id).await
}

/// The observation of a meeting chat: whether it is live and can be joined, with the handle a join carries. A binding
/// that is not the one the read started under clears the note, and a read with no binding at all also fails
/// `unsupported`; a thread that cannot be read leaves the note as it is.
async fn observe_meeting(l: &Rc<Light>, calls: Option<Rc<NativeCalls>>, chat: &str, id: i64) -> R<&'static str> {
    let slot = l.config.slot;
    if !l.store.chats().iter().any(|c| c.name == chat && c.kind == "meeting") {
        return Ok("failed");
    }
    let write = |live: bool, ok: bool, obs: &str| {
        let row = MeetingNote { ts: now_s() as f64, live, ok, obs: obs.to_string() }.row();
        l.store.set_state(&meeting_key(chat), &crate::js::stringify(&row));
    };
    let clear = || {
        hold::forget_observation(slot, chat);
        write(false, false, "");
        "failed"
    };
    let before = calls.as_ref().and_then(|c| c.join_binding());
    let (Some(calls), Some(before)) = (calls, before) else {
        clear();
        return Ok(open_failed(l, id, "unsupported"));
    };
    let Some(thread) = l.list.borrow().ids.get(chat).cloned() else { return Ok(clear()) };
    let read = async {
        let auth = l.auth().await?;
        l.chatsvc.thread_properties(&l.http, &auth, &thread).await
    };
    let properties = match read.await {
        Ok(p) => p,
        Err(e @ Fail::SignedOut(_)) => return Err(e),
        Err(_) => None,
    };
    if calls.join_binding().as_ref() != Some(&before) || l.list.borrow().ids.get(chat) != Some(&thread) {
        return Ok(clear());
    }
    let Some(properties) = properties else { return Ok("failed") };
    let now = now_s();
    let ok = live_target(&thread, &properties, now).is_some();
    let obs = if ok {
        hold::observe(slot, chat, &thread, &before.owner, before.epoch, before.stamp.clone())
    } else {
        hold::forget_observation(slot, chat);
        String::new()
    };
    write(is_live(&properties, now), ok, &obs);
    Ok("done")
}

/// What the loop does, asked now: read the chat list, read the feed.
pub struct Reads {
    pub list: Box<dyn Fn() -> futures_util::future::LocalBoxFuture<'static, bool>>,
    pub activity: Box<dyn Fn() -> futures_util::future::LocalBoxFuture<'static, bool>>,
}

/// One command; None for a type the light agent has no handler for.
async fn handle(l: &Rc<Light>, reads: &Reads, cmd: &PendingCommand) -> R<Option<&'static str>> {
    let (chat, ts) = (cmd.arg1.as_str(), cmd.ts);
    let done = |ok: bool| if ok { "done" } else { "failed" };
    let calls = l.calls.borrow().clone();
    let a = args(&cmd.arg2);
    Ok(Some(match cmd.kind.as_str() {
        "call" if l.config.relay && ts != 0 && now_s() - ts >= CALL_MAX_AGE => failed_for(l, cmd.id, "late"),
        "call" => {
            let thread = l.list.borrow().ids.get(chat).cloned();
            let mine = format!("8:orgid:{}", l.me.borrow().0);
            let peers: Option<Vec<String>> =
                thread.as_ref().and_then(|t| l.list.borrow().members.get(t).map(|m| m.iter().filter(|x| **x != mine).cloned().collect()));
            let peers = if thread.is_some() { peers } else { Some(vec![]) };
            match (&calls, &thread, peers.as_ref().filter(|p| p.len() == 1)) {
                (Some(c), Some(t), Some(p)) => {
                    let mut args = Map::new();
                    args.insert("thread".into(), json!(t));
                    args.insert("peer".into(), json!(p[0]));
                    args.insert("name".into(), json!(chat));
                    if c.command("call", args).await { "done" } else { failed_for(l, cmd.id, "no-call") }
                }
                _ => {
                    let n = peers.map_or(0, |p| p.len());
                    warn(
                        "calling",
                        "outgoing peer unavailable",
                        &[("worker", calls.is_some().into()), ("thread", thread.is_some().into()), ("peers", n.into())],
                    );
                    failed_for(
                        l,
                        cmd.id,
                        if calls.is_none() {
                            "no-call"
                        } else if thread.is_none() {
                            "not-listed"
                        } else {
                            "not-one"
                        },
                    )
                }
            }
        }
        "answer" | "mute" => match calls {
            Some(c) => {
                let parsed: Value = serde_json::from_str(if cmd.arg2.is_empty() { "{}" } else { &cmd.arg2 })
                    .map_err(|e| Fail::Other(format!("Unexpected token in JSON: {e}")))?;
                done(c.command(&cmd.kind, crate::js::obj(&parsed)).await)
            }
            None => "failed",
        },
        "hangup" => match calls {
            Some(c) => done(c.command("hangup", Map::new()).await),
            None => "failed",
        },
        "open" => {
            mark_viewing(&l.store, chat, ts);
            if l.signed_out.get() {
                return Ok(Some(open_failed(l, cmd.id, "signed-out")));
            }
            if !l.list.borrow().ids.contains_key(chat) {
                return Ok(Some(open_failed(l, cmd.id, "not-listed")));
            }
            if !save_chat(l, chat).await? {
                let denied = l.list.borrow().ids.get(chat).is_some_and(|id| l.chatsvc.denied(id));
                if !denied {
                    return Ok(Some(open_failed(l, cmd.id, "unreadable")));
                }
                // read all the same: in the app and on Teams, as Teams marks it when it shows the chat
                let (l2, c2) = (l.clone(), chat.to_string());
                tokio::task::spawn_local(crate::push::notify::keep_slot(async move { mark_read(&l2, &c2).await }));
                return Ok(Some(open_failed(l, cmd.id, "no-access")));
            }
            l.store.set_state(key::ACTIVE_CHAT, chat);
            let (l2, c2) = (l.clone(), chat.to_string());
            tokio::task::spawn_local(crate::push::notify::keep_slot(async move { mark_read(&l2, &c2).await }));
            "done"
        }
        "send" => {
            let t = target(l, chat).await?;
            let body = js_trim(&cmd.arg2).to_string();
            let sent = match (&t, body.is_empty()) {
                (Some((id, auth)), false) => l.chatsvc.send_text(&l.http, auth, id, &body).await?,
                _ => None,
            };
            if let Some(mid) = sent.as_ref().filter(|_| l.config.relay) {
                l.store.set_state(&cmd_result_key(cmd.id), &crate::js::stringify(&json!({ "mid": mid })));
            }
            after(l, chat, sent.is_some(), ts).await
        }
        "reply" | "edit" => {
            let (mid, body) = (text(&a, "mid"), js_trim(&text(&a, "text")).to_string());
            let t = target(l, chat).await?;
            let ok = match (&t, mid.is_empty() || body.is_empty()) {
                (Some((id, auth)), false) if cmd.kind == "reply" => l.chatsvc.reply_text(&l.http, auth, id, &mid, &body).await?.is_some(),
                (Some((id, auth)), false) => l.chatsvc.edit_text(&l.http, auth, id, &mid, &body).await?,
                _ => false,
            };
            after(l, chat, ok, ts).await
        }
        "delete" | "undodelete" => {
            let mid = text(&a, "mid");
            let t = target(l, chat).await?;
            let ok = match (&t, mid.is_empty()) {
                (Some((id, auth)), false) if cmd.kind == "delete" => l.chatsvc.delete_message(&l.http, auth, id, &mid).await?,
                (Some((id, auth)), false) => l.chatsvc.undelete_message(&l.http, auth, id, &mid).await?,
                _ => false,
            };
            after(l, chat, ok, ts).await
        }
        "react" => {
            let mid = text(&a, "mid");
            let pick = [text(&a, "pill"), text(&a, "emoji")].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
            let t = target(l, chat).await?;
            let ok = match (&t, mid.is_empty()) {
                (Some((id, auth)), false) => l.chatsvc.toggle_reaction(&l.http, auth, id, &mid, &pick).await,
                _ => false,
            };
            after(l, chat, ok, ts).await
        }
        // the upload is deleted whatever happened: the app sends it again on a retry
        "sendimage" => {
            let (file, caption) = (text(&a, "file"), text(&a, "text"));
            if !regex::Regex::new(r"^[0-9a-f]{16}\.(png|jpg|gif|webp)$").expect("fixed").is_match(&file) {
                return Ok(Some("failed"));
            }
            let upload = l.config.uploads_dir.join(&file);
            let run = async {
                let data = std::fs::read(&upload).map_err(|e| Fail::Other(e.to_string()))?;
                let mime = match file.rsplit('.').next().unwrap_or("") {
                    "png" => "image/png",
                    "jpg" => "image/jpeg",
                    "gif" => "image/gif",
                    _ => "image/webp",
                };
                let t = target(l, chat).await?;
                let ok = match &t {
                    Some((id, auth)) => l.chatsvc.send_image(&l.http, auth, id, &data, mime, &caption).await?,
                    None => false,
                };
                Ok::<&str, Fail>(after(l, chat, ok, ts).await)
            };
            let outcome = run.await;
            let _ = std::fs::remove_file(&upload);
            match outcome {
                Ok(o) => o,
                Err(e) => {
                    warn("image", &text_of(&e), &[("file", file.as_str().into())]);
                    "failed"
                }
            }
        }
        "members" => {
            mark_viewing(&l.store, chat, ts);
            l.store.set_state(key::ACTIVE_CHAT, chat);
            match people_of(l, chat).await? {
                None => "failed",
                Some(people) => {
                    let names: Vec<String> = people.into_iter().map(|p| p.0).collect();
                    l.store.set_state(&members_key(chat), &crate::js::stringify(&json!({ "ts": now_s(), "names": names })));
                    "done"
                }
            }
        }
        "sendmentions" => {
            let parts = parts(&a);
            let t = target(l, chat).await?;
            let people = people_of(l, chat).await?;
            let ok = match (&t, &people) {
                (Some((id, auth)), Some(people)) if taggable(l, &parts, people) => {
                    let mri_of = |name: &str| people.iter().find(|p| p.0 == name).map(|p| p.1.clone());
                    l.chatsvc.send_mentions(&l.http, auth, id, &parts, &mri_of).await?.is_some()
                }
                _ => false,
            };
            after(l, chat, ok, ts).await
        }
        // {mid, parts}, own messages only: queued by the API of a relay for an edit that tags people
        "editmentions" => {
            let (mid, parts) = (text(&a, "mid"), parts(&a));
            let t = target(l, chat).await?;
            let people = people_of(l, chat).await?;
            let ok = match (&t, &people) {
                (Some((id, auth)), Some(people)) if !mid.is_empty() && taggable(l, &parts, people) && l.chatsvc.is_own(&l.http, auth, id, &mid).await => {
                    let mri_of = |name: &str| people.iter().find(|p| p.0 == name).map(|p| p.1.clone());
                    l.chatsvc.edit_mentions(&l.http, auth, id, &mid, &parts, &mri_of).await?
                }
                _ => false,
            };
            after(l, chat, ok, ts).await
        }
        // arg1 the SharePoint address, arg2 {name}: the name of the file for the app goes in cmd_result
        "download" if l.config.relay => match l.media.download(&l.config.files_dir, &l.token, chat, &text(&a, "name")).await {
            Ok(f) => {
                l.store.set_state(&cmd_result_key(cmd.id), &crate::js::stringify(&json!({ "f": f })));
                "done"
            }
            Err(why) => failed_for(l, cmd.id, why),
        },
        "join" => join_chat(l, calls, chat, &a, cmd.id).await?,
        "joinlink" => join_link(l, calls, &a, cmd.id).await,
        "meeting" => observe_meeting(l, calls, chat, cmd.id).await?,
        "activity" => done((reads.activity)().await),
        "resync" => {
            (reads.list)().await;
            let active = l.store.get_state(key::ACTIVE_CHAT);
            if l.config.relay && !active.is_empty() {
                let _ = save_chat(l, &active).await;
            }
            "done"
        }
        // the outcome goes as a push: it also shows that notifications reach the phone
        "recheck" => {
            let ok = (reads.list)().await && (reads.activity)().await;
            let why = if l.signed_out.get() {
                "signed out, the browser signs in again soon".to_string()
            } else if l.error.borrow().is_empty() {
                "Teams not reachable".to_string()
            } else {
                l.error.borrow().clone()
            };
            l.notifier.alert("Teams", &if ok { "Everything works".to_string() } else { format!("Problem: {why}") }).await;
            "done"
        }
        "check" => "done",
        _ => return Ok(None),
    }))
}

/// Clears the file task when the task that owns it ends, on every path.
struct Release(Rc<Light>);

impl Drop for Release {
    fn drop(&mut self) {
        *self.0.file_task.borrow_mut() = None;
        let _ = self.0.file_handle.borrow_mut().take();
    }
}

/// The uploads of a `sendfile` and its arguments, opened and checked; the uploads are deleted by name as soon as they
/// are open, whatever the outcome, so no failure leaves one behind and no prune takes the bytes of one going up.
fn read_files(l: &Light, cmd: &PendingCommand) -> Result<files::Request, FileFail> {
    let input = || FileFail::new(Reason::Upload, "input");
    let read = || {
        let command = files::parse_command(&cmd.arg2).filter(|_| !cmd.arg1.is_empty()).ok_or_else(input)?;
        let mut items = vec![];
        for staged in command.files {
            let file = std::fs::File::open(l.config.uploads_dir.join(&staged.file)).map_err(|_| input())?;
            let size = file.metadata().map_err(|_| input())?.len() as usize;
            if size == 0 {
                return Err(FileFail::new(Reason::Empty, "empty"));
            }
            items.push(files::Item { name: staged.name, data: files::Data::Disk(file, size) });
        }
        Ok(files::Request { items, caption: command.caption })
    };
    let out = read();
    files::drop_uploads(&l.config.uploads_dir, &cmd.arg2);
    out
}

fn failed_with(l: &Light, id: i64, f: &FileFail) -> &'static str {
    warn("files", "not sent", &[("id", id.into()), ("reason", f.reason.as_str().into())]);
    l.store.set_state(&cmd_result_key(id), &crate::js::stringify(&f.result()));
    "failed"
}

/// How far the file of a command is, 0 to 100, where the web app reads it.
fn report(l: &Light, id: i64, percent: u8) {
    l.store.set_state(&cmd_progress_key(id), &percent.to_string());
}

/// The send of a `sendfile`, as a task of its own: it finishes the command unless the slot stopped meanwhile.
async fn send_files(l: Rc<Light>, cmd: PendingCommand, req: files::Request) {
    let chat = cmd.arg1.as_str();
    let conv = l.list.borrow().ids.get(chat).cloned();
    let sent = match conv {
        Some(id) => {
            let (l2, command) = (l.clone(), cmd.id);
            files::send_reporting(&l, &id, req, &Limits::default(), move |p| report(&l2, command, p)).await
        }
        None => Err(FileFail::new(Reason::Recipients, "chat")),
    };
    if l.abort.borrow().aborted() {
        return;
    }
    if let Err(f) = &sent {
        failed_with(&l, cmd.id, f);
    }
    let outcome = after(&l, chat, sent.is_ok(), cmd.ts).await;
    if !l.abort.borrow().aborted() {
        l.store.finish_command(cmd.id, outcome);
    }
}

/// A `sendfile` the lane lets go: unreadable input ends at once, the rest sends as a task bound to this slot run.
fn start_files(l: &Rc<Light>, cmd: PendingCommand) {
    if l.abort.borrow().aborted() {
        return;
    }
    match read_files(l, &cmd) {
        Err(f) => {
            let outcome = failed_with(l, cmd.id, &f);
            l.store.finish_command(cmd.id, outcome);
        }
        Ok(req) => {
            let abort = l.abort.borrow().clone();
            if abort.aborted() {
                return;
            }
            *l.file_task.borrow_mut() = Some(FileTask { chat: cmd.arg1.clone() });
            let l_task = l.clone();
            let handle = tokio::task::spawn_local(keep_slot(async move {
                let _release = Release(l_task.clone());
                tokio::select! {
                    biased;
                    _ = abort.wait() => {}
                    _ = send_files(l_task, cmd, req) => {}
                }
            }));
            *l.file_handle.borrow_mut() = Some(handle);
        }
    }
}

/// Clears the download task when the task that owns it ends, on every path.
struct Downloaded(Rc<Light>);

impl Drop for Downloaded {
    fn drop(&mut self) {
        let _ = self.0.download_handle.borrow_mut().take();
    }
}

/// The file behind the link of a `download`, fetched into the files folder: its name there, or why not, as the result.
async fn download(l: Rc<Light>, cmd: PendingCommand) {
    let name = text(&args(&cmd.arg2), "name");
    let got = files::download::fetch(&l, &cmd.arg1, &name, &files::download::pace(), |p| report(&l, cmd.id, p)).await;
    if l.abort.borrow().aborted() {
        return;
    }
    let (result, outcome) = match got {
        Ok(file) => (json!({ "f": file }), "done"),
        Err(why) => {
            warn("files", "not downloaded", &[("id", cmd.id.into()), ("reason", why.into())]);
            (json!({ "error": why }), "failed")
        }
    };
    l.store.set_state(&cmd_result_key(cmd.id), &crate::js::stringify(&result));
    l.store.finish_command(cmd.id, outcome);
}

/// A `download` the lane lets go: it runs as a task bound to this slot run.
fn start_download(l: &Rc<Light>, cmd: PendingCommand) {
    let abort = l.abort.borrow().clone();
    if abort.aborted() {
        return;
    }
    let l_task = l.clone();
    let handle = tokio::task::spawn_local(keep_slot(async move {
        let _release = Downloaded(l_task.clone());
        tokio::select! {
            biased;
            _ = abort.wait() => {}
            _ = download(l_task, cmd) => {}
        }
    }));
    *l.download_handle.borrow_mut() = Some(handle);
}

/// Every pending command of the lane, oldest first, as the browser agent runs them. A `sendfile` takes a while, so it runs
/// as a task of its own and the lane goes on: while it runs, another `sendfile` waits, and so does every non-call command
/// for its chat and for the chat of any command that waits, so the messages of a chat keep their order; call controls and
/// the rest run. A `download` is a task too, one at a time, and holds no chat. What waits for a file does not expire.
pub async fn run_light_commands(l: &Rc<Light>, reads: &Reads, lane: Lane) {
    if l.abort.borrow().aborted() {
        return;
    }
    // a command running for a file task is not one an agent that stopped left
    let idle = l.file_task.borrow().is_none() && l.download_handle.borrow().is_none();
    let interrupted = if lane == Lane::All && idle { l.store.interrupted_commands() } else { 0 };
    if interrupted > 0 {
        warn("cmd", "stopped while running, not run again: unconfirmed", &[("commands", interrupted.into())]);
    }
    let mut waiting: Vec<String> = vec![];
    let mut file_waiting = false;
    for cmd in l.store.pending_commands() {
        if l.abort.borrow().aborted() {
            break;
        }
        let call = CALL_LANE.contains(&cmd.kind.as_str());
        if (lane == Lane::Calls && !call) || (lane == Lane::Other && call) {
            continue;
        }
        let expired = l.store.expire_pending_commands(COMMAND_MAX_AGE, &l.held.borrow());
        if !expired.is_empty() {
            files::drop_expired_uploads(&l.config.uploads_dir, &expired);
            warn("cmd", "waited too long, not run", &[("commands", expired.len().into())]);
        }
        if l.store.command_status(cmd.id).as_deref() != Some("pending") {
            continue;
        }
        // a relay downloads in its turn, to the computer it runs on (media.rs)
        let download = cmd.kind == "download" && !l.config.relay;
        if download {
            if l.download_handle.borrow().is_some() {
                l.held.borrow_mut().insert(cmd.id);
                continue;
            }
        } else if !call {
            let sending = l.file_task.borrow().as_ref().map(|t| t.chat.clone());
            let behind = !cmd.arg1.is_empty() && (sending.as_deref() == Some(cmd.arg1.as_str()) || waiting.contains(&cmd.arg1));
            if behind || (cmd.kind == "sendfile" && (sending.is_some() || file_waiting)) {
                l.held.borrow_mut().insert(cmd.id);
                if cmd.kind == "sendfile" {
                    file_waiting = true;
                    files::keep_uploads(&l.config.uploads_dir, &cmd.arg2);
                }
                if !cmd.arg1.is_empty() {
                    waiting.push(cmd.arg1.clone());
                }
                continue;
            }
        }
        let mut fields = vec![("id", cmd.id.into())];
        if cmd.kind != "download" && cmd.kind != "sendfile" {
            fields.push(("arg", cmd.arg1.as_str().into()));
        }
        info("CMD", &cmd.kind, &fields);
        l.held.borrow_mut().remove(&cmd.id);
        l.store.start_command(cmd.id);
        if cmd.kind == "sendfile" {
            start_files(l, cmd);
            continue;
        }
        if download {
            start_download(l, cmd);
            continue;
        }
        let outcome = match handle(l, reads, &cmd).await {
            Ok(Some(o)) => o,
            Ok(None) => {
                if LIGHT_UNSUPPORTED.contains(&cmd.kind.as_str()) {
                    "failed"
                } else {
                    "done"
                }
            }
            Err(e) => {
                if matches!(e, Fail::SignedOut(_)) {
                    l.signed_out.set(true);
                }
                warn("cmd", &text_of(&e), &[("id", cmd.id.into()), ("type", cmd.kind.as_str().into())]);
                "failed"
            }
        };
        l.store.finish_command(cmd.id, outcome);
    }
}

/// Whether the app shows this chat now (inApp), for the commands of other modules.
pub fn shown_in_app(l: &Light, chat: &str) -> bool {
    in_app(&l.store, chat)
}
