//! Commands for the agent of an account (src/lib/commands.ts, src/shared/command-input.ts, src/lib/mentions.ts):
//! rows in data/N/messages.db, refused while nothing would run them.

use crate::agent::files::Reason;
use crate::appdb;
use crate::slotdb::{with_slot, with_slot_or};
use crate::state::key;
use crate::web::{Res, err};
use serde_json::{Map, Value, json};

pub const REACTIONS: [&str; 6] = ["like", "heart", "laugh", "surprised", "cry", "angry"];

/// Commands that need the Teams page or its calls: on a light account they run only while its worker is up.
pub fn needs_worker(kind: &str) -> bool {
    matches!(kind, "call" | "answer" | "hangup" | "mute" | "join" | "joinlink")
}

/// A join needs the worker of a light account or the relay of one on another computer: the browser run of a light account
/// (refreshing) is no exemption for it.
fn is_join(kind: &str) -> bool {
    matches!(kind, "join" | "joinlink")
}

/// Why the account takes no command, None when it takes them.
pub fn idle_reason(slot: i64) -> Res<Option<String>> {
    let s = appdb::slot_row(slot)?;
    if s.as_ref().is_some_and(|s| s.stopped != 0) {
        return Ok(Some("This Teams account is stopped: start it from its page or from Settings".into()));
    }
    if s.as_ref().is_some_and(|s| s.check_every != 0) {
        return Ok(Some("This Teams account runs only during its checks: set it to always on in Settings to act on Teams".into()));
    }
    if s.as_ref().is_some_and(|s| s.relay != 0) {
        let (agent, host) = with_slot(slot, |r| Ok((r.health(0).get("agent").cloned(), r.relay_link().host)))?;
        if agent != Some(json!("ok")) {
            let on = if host.is_empty() { String::new() } else { format!(" on {host}") };
            return Ok(Some(format!("The relay of this Teams account{on} is not connected: start it on that computer")));
        }
    }
    Ok(None)
}

/// Why the account cannot send files, None when it can: files go out of the light agent of an account with a sign-in of
/// its own, or out of a relay that says it can now.
pub fn files_refusal(slot: &appdb::Slot) -> Option<Reason> {
    if !slot.shared_account.is_empty() {
        Some(Reason::SharedAccount)
    } else if slot.relay != 0 {
        relay_files(slot.slot)
    } else if slot.light == 0 {
        Some(Reason::NoLight)
    } else {
        None
    }
}

/// What the relay of the account says of its files: "1" when it can send them, else why not (SendFiles in
/// src/local/relay-files.ts). One of before, or with another engine than Node, says nothing.
fn relay_says(slot: i64) -> String {
    with_slot_or(slot, |r| Ok(r.raw(key::SEND_FILES)), None).ok().flatten().unwrap_or_default()
}

fn relay_files(slot: i64) -> Option<Reason> {
    let said = relay_says(slot);
    if said == "1" { None } else { Some(Reason::parse(&said).unwrap_or(Reason::NoLight)) }
}

const RELAY_NO_FILES: &str =
    "The relay of this account cannot send files now: on its computer it needs the current version, with RELAY_ENGINE=node and Teams signed in.";
const RELAY_UNSETTLED: &str = "The relay of this account does not know yet whether the tenant controls the session with Defender for Cloud Apps, so it sends no files: its next sign-in says so, within 12 hours or right after relay:login.";
const RELAY_EDGE: &str = "Files are off on the relay of this account: it signs in with Microsoft Edge, which can protect the session for your company without the relay seeing it. To check, open Teams with this account in Edge on that computer and click the lock icon in the address bar. A suitcase symbol there means the session is protected: leave files off. No suitcase: set RELAY_FILES=1 in relay.env and restart the relay.";
const RELAY_OFF: &str = "Files are switched off on the computer of this relay (RELAY_FILES=0).";

/// What a refusal of files_refusal tells the sender, one line.
pub fn files_sentence(slot: &appdb::Slot, why: Reason) -> &'static str {
    if slot.relay == 0 || why != Reason::NoLight {
        why.sentence()
    } else {
        match relay_says(slot.slot).as_str() {
            "unsettled" => RELAY_UNSETTLED,
            "edge" => RELAY_EDGE,
            "off" => RELAY_OFF,
            _ => RELAY_NO_FILES,
        }
    }
}

/// The refusal of a file send, before the ones any command has.
pub fn takes_files(slot: Option<&appdb::Slot>) -> Res<()> {
    let why = match slot {
        None => Reason::NoLight.sentence(),
        Some(s) => match files_refusal(s) {
            Some(why) => files_sentence(s, why),
            None => return Ok(()),
        },
    };
    Err(err(409, why))
}

fn takes_commands(slot: i64, kind: &str) -> Res<()> {
    let s = appdb::slot_row(slot)?;
    if kind == "sendfile" {
        takes_files(s.as_ref())?;
    }
    if let Some(why) = idle_reason(slot)? {
        return Err(err(409, why));
    }
    if let Some(s) = s
    {
        let light = s.light != 0 && s.refreshing == 0;
        // a light account downloads with its own sign-in, which a shared one has not
        if light && kind == "download" && !s.shared_account.is_empty() {
            return Err(err(409, "A shared account cannot download files."));
        }
        if needs_worker(kind) && (is_join(kind) || light) && ((s.light == 0 && s.relay == 0) || !with_slot(slot, |r| Ok(r.state(key::CALL_AUDIO, json!(0)) == json!(1)))?) {
            return Err(err(409, if is_join(kind) { "This account cannot join meetings." } else { "This Teams account runs without a browser: calls need Always on in Settings" }));
        }
    }
    Ok(())
}

pub fn queue(slot: i64, kind: &str, arg1: &str, arg2: &str) -> Res<i64> {
    takes_commands(slot, kind)?;
    with_slot(slot, |r| r.enqueue(kind, arg1, arg2))
}

pub fn queue_once(slot: i64, kind: &str, arg1: &str, arg2: &str) -> Res<i64> {
    takes_commands(slot, kind)?;
    with_slot(slot, |r| r.enqueue_once(kind, arg1, arg2))
}

fn utf16(s: &str) -> usize {
    s.encode_utf16().count()
}

pub fn chat_name(v: Option<&Value>) -> Res<String> {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() && utf16(s) <= 200 => Ok(s.clone()),
        _ => Err(err(400, "Invalid chat name")),
    }
}

fn message_id(v: Option<&Value>) -> Res<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() && utf16(s) <= 100 => Ok(s.clone()),
        _ => Err(err(400, "Invalid message id")),
    }
}

pub fn message_text(v: Option<&Value>) -> Res<String> {
    let Some(Value::String(s)) = v.filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) else { return Err(err(400, "Empty text")) };
    if utf16(s) > 20000 {
        return Err(err(400, "Text too long"));
    }
    Ok(s.clone())
}

/// People tagged with @ in a message: up to 20 names as the members list shows them.
pub fn mention_names(v: Option<&Value>) -> Res<Vec<String>> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a))
            if a.len() <= 20 && a.iter().all(|n| n.as_str().is_some_and(|n| !n.trim().is_empty() && utf16(n) <= 100 && !n.contains(['\n', '@']))) =>
        {
            Ok(a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
        }
        _ => Err(err(400, "Invalid mentions")),
    }
}

fn message_args(mid: Option<&Value>) -> Res<String> {
    Ok(crate::js::stringify(&json!({ "mid": message_id(mid)? })))
}

fn text_args(mid: Option<&Value>, text: Option<&Value>) -> Res<String> {
    let mid = message_id(mid)?;
    Ok(crate::js::stringify(&json!({ "mid": mid, "text": message_text(text)? })))
}

fn react_args(mid: Option<&Value>, emoji: Option<&Value>, pill: Option<&Value>) -> Res<String> {
    let id = message_id(mid)?;
    if pill.is_some_and(crate::js::truthy) {
        match pill {
            Some(Value::String(p)) if utf16(p) <= 16 => return Ok(crate::js::stringify(&json!({ "mid": id, "pill": p }))),
            _ => return Err(err(400, "Invalid reaction")),
        }
    }
    match emoji.and_then(Value::as_str) {
        Some(e) if REACTIONS.contains(&e) => Ok(crate::js::stringify(&json!({ "mid": id, "emoji": e }))),
        _ => Err(err(400, "Unsupported reaction")),
    }
}

/// commandOf: the command of a body as the agent reads it (type, arg1, arg2).
pub fn command_of(kind: &str, b: &Map<String, Value>) -> Res<(String, String, String)> {
    let chat = || chat_name(b.get("chat"));
    Ok(match kind {
        "open" => (kind.into(), chat()?, String::new()),
        "send" => (kind.into(), chat()?, message_text(b.get("text"))?),
        "reply" | "edit" => (kind.into(), chat()?, text_args(b.get("mid"), b.get("text"))?),
        "delete" | "undodelete" => (kind.into(), chat()?, message_args(b.get("mid"))?),
        "react" => (kind.into(), chat()?, react_args(b.get("mid"), b.get("emoji"), b.get("pill"))?),
        "resync" | "recheck" => (kind.into(), String::new(), String::new()),
        _ => return Err(err(400, "Unknown command")),
    })
}

/// commandRoute: a command made of what the app sends alone, the chat named `name`.
pub async fn command_route(kind: &'static str, req: crate::web::Req) -> crate::web::Res {
    let (_, slot) = crate::auth::require_slot(&req)?;
    let mut b = req.json()?;
    let name = b.get("name").cloned();
    b.insert("type".into(), json!(kind));
    match name {
        Some(n) => b.insert("chat".into(), n),
        None => b.shift_remove("chat"),
    };
    let (t, a1, a2) = command_of(kind, &b)?;
    crate::web::json(json!({ "ok": true, "id": queue(slot, &t, &a1, &a2)? }))
}

/// mentionParts: the message in the order Teams gets it, text and the people tagged with @.
pub fn mention_parts(text: &str, names: &[String]) -> Vec<Value> {
    let mut unique: Vec<&String> = vec![];
    for n in names.iter().filter(|n| !n.is_empty()) {
        if !unique.contains(&n) {
            unique.push(n);
        }
    }
    // longest first, as the stable sort of the TypeScript keeps equal lengths in order
    unique.sort_by_key(|n| std::cmp::Reverse(n.encode_utf16().count()));
    if unique.is_empty() {
        return vec![json!({ "text": text })];
    }
    // (?<![\p{L}\p{N}@.])@(names)(?![\p{L}\p{N}]), the names tried in that order at each @, as the regex backtracks
    let word = |c: char| c.is_alphanumeric();
    let mut parts = vec![];
    let mut at = 0;
    let mut i = 0;
    while let Some(off) = text[i..].find('@') {
        let start = i + off;
        let before = text[..start].chars().last();
        let mut matched = None;
        if !before.is_some_and(|c| word(c) || c == '@' || c == '.') {
            for n in &unique {
                if text[start + 1..].starts_with(n.as_str()) && !text[start + 1 + n.len()..].chars().next().is_some_and(word) {
                    matched = Some(*n);
                    break;
                }
            }
        }
        match matched {
            Some(n) => {
                if start > at {
                    parts.push(json!({ "text": &text[at..start] }));
                }
                parts.push(json!({ "mention": n }));
                at = start + 1 + n.len();
                i = at;
            }
            None => i = start + 1,
        }
    }
    if at < text.len() {
        parts.push(json!({ "text": &text[at..] }));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions() {
        let names = vec!["Anna".to_string(), "Anna Rossi".to_string()];
        assert_eq!(
            mention_parts("hi @Anna Rossi and @Anna!", &names),
            vec![json!({"text": "hi "}), json!({"mention": "Anna Rossi"}), json!({"text": " and "}), json!({"mention": "Anna"}), json!({"text": "!"})]
        );
        assert_eq!(mention_parts("mail anna@Anna.it", &names), vec![json!({"text": "mail anna@Anna.it"})]);
        assert_eq!(mention_parts("@Annabel", &names), vec![json!({"text": "@Annabel"})]);
        assert_eq!(mention_parts("x", &[]), vec![json!({"text": "x"})]);
    }

    /// The status and text of a refused command.
    fn refused(r: Res<i64>) -> Option<(u16, String)> {
        match r {
            Err(crate::web::Error::Http(status, text, _)) => Some((status, text)),
            Err(e) => panic!("not a refusal: {e}"),
            Ok(_) => None,
        }
    }

    fn slot(light: i64, relay: i64, shared: &str) -> appdb::Slot {
        appdb::Slot {
            slot: 3,
            owner_id: "u1".into(),
            added: 0,
            stopped: 0,
            started: 0,
            check_every: 0,
            check_due: 0,
            checked: 0,
            check_result: String::new(),
            checking: 0,
            relay,
            browser_off: 0,
            light,
            refreshing: 0,
            refreshed: 0,
            refresh_result: String::new(),
            calls: 1,
            notify_mobile: 1,
            notify_desktop: 1,
            shared_account: shared.into(),
            shared_region: String::new(),
            refresh_failures: 0,
        }
    }

    #[test]
    fn a_join_is_a_call_command_a_light_account_runs_only_while_its_worker_is_up_with_no_refreshing_exemption_and_the_read_is_not() {
        use crate::accounts::tests::{joinable_slot, sql, state, world};
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let w = world("commands");
        use crate::agent::commands::LIGHT_UNSUPPORTED;
        // the agent refuses the same kinds on a light account that the web app queues only for a worker
        assert!(LIGHT_UNSUPPORTED.iter().all(|k| needs_worker(k)));
        for kind in ["join", "joinlink", "call", "answer", "hangup", "mute"] {
            assert!(needs_worker(kind), "{kind}");
            assert!(LIGHT_UNSUPPORTED.contains(&kind), "{kind}");
        }
        for kind in ["meeting", "open", "send", "reply", "edit", "delete", "undodelete", "react", "resync", "recheck", "sendimage", "download"] {
            assert!(!needs_worker(kind), "{kind}");
        }
        let n = joinable_slot(&w.user);
        let cannot = Some((409, "This account cannot join meetings.".to_string()));
        let no_browser = Some((409, "This Teams account runs without a browser: calls need Always on in Settings".to_string()));

        // the worker is up: the joins and the read are taken
        for kind in ["join", "joinlink", "meeting", "call"] {
            assert_eq!(refused(queue(n, kind, "Weekly sync", "")), None, "{kind}");
        }
        // the worker is down: a join is refused like a call, the read is not a call command
        state(n, key::CALL_AUDIO, "0");
        for kind in ["join", "joinlink"] {
            assert_eq!(refused(queue(n, kind, "Weekly sync", "")), cannot, "{kind}");
        }
        assert_eq!(refused(queue(n, "call", "Anna", "")), no_browser);
        assert_eq!(refused(queue(n, "download", "Anna", "")), None, "a light account downloads by itself");
        assert_eq!(refused(queue(n, "meeting", "Weekly sync", "")), None);
        assert_eq!(refused(queue_once(n, "meeting", "Weekly sync", "")), None);

        // a browser run on a light account (refreshing) is the exemption of the old kinds, and no join has it
        sql(&format!("UPDATE teams_accounts SET refreshing = 1 WHERE slot = {n}"));
        for kind in ["call", "answer", "hangup", "mute"] {
            assert_eq!(refused(queue(n, kind, "Anna", "")), None, "{kind} keeps its exemption");
        }
        for kind in ["join", "joinlink"] {
            assert_eq!(refused(queue(n, kind, "Weekly sync", "")), cannot, "{kind} has none");
        }
        assert_eq!(refused(queue(n, "meeting", "Weekly sync", "")), None);
        state(n, key::CALL_AUDIO, "1");
        assert_eq!(refused(queue(n, "join", "Weekly sync", "")), None, "the worker is up");

        // an account with a browser has no worker to join with
        sql(&format!("UPDATE teams_accounts SET light = 0, refreshing = 0 WHERE slot = {n}"));
        for kind in ["join", "joinlink"] {
            assert_eq!(refused(queue(n, kind, "Weekly sync", "")), cannot, "{kind}");
        }
        assert_eq!(refused(queue(n, "call", "Anna", "")), None, "the browser runs calls itself");

        // an account that takes no command at all says why, before anything else
        sql(&format!("UPDATE teams_accounts SET light = 1, stopped = 1 WHERE slot = {n}"));
        assert_eq!(refused(queue(n, "join", "Weekly sync", "")), Some((409, "This Teams account is stopped: start it from its page or from Settings".to_string())));
    }

    #[test]
    fn files_are_refused_to_what_has_no_light_sign_in_of_its_own() {
        assert_eq!(files_refusal(&slot(0, 0, "")), Some(Reason::NoLight));
        assert_eq!(files_refusal(&slot(1, 1, "")), Some(Reason::NoLight));
        assert_eq!(files_refusal(&slot(0, 1, "")), Some(Reason::NoLight));
        assert_eq!(files_refusal(&slot(1, 0, "calendar@contoso.example")), Some(Reason::SharedAccount));
        assert_eq!(files_refusal(&slot(1, 0, "")), None);
    }

    #[test]
    fn sendfile_is_taken_by_a_light_slot_or_a_relay_that_says_so_and_refused_with_the_sentence_of_its_reason() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let saved = std::env::var_os("APP_DB");
        let dir = crate::agent::testing::temp_dir();
        // SAFETY: the tests that set the environment hold TEST_ENV
        unsafe { std::env::set_var("APP_DB", dir.join("app.db")) };
        appdb::with(appdb::migrate).expect("migrated");
        appdb::with(crate::auth::rows::migrate).expect("auth tables");
        let owner = crate::auth::rows::create_user("owner@contoso.example", "Test User", "user", 1).expect("user").id;
        let claim = || appdb::claim_slot(&owner, None).expect("slot");
        let (browser, relay, shared, light) = (claim(), claim(), claim(), claim());
        appdb::set_relay_token(relay, "digest").expect("relay");
        appdb::bind_shared(shared, "calendar@contoso.example", "emea").expect("shared");
        appdb::set_light(light, true).expect("light");
        let refusal = |slot: i64| takes_commands(slot, "sendfile").expect_err("refused").to_string();
        assert_eq!(refusal(browser), format!("409 {}", Reason::NoLight.sentence()));
        // a relay of before, or with another engine, says nothing of its files; one that can not says why
        crate::relay::create_relay_slot(relay).expect("database");
        let says = |v: &str| with_slot(relay, |r| Ok(r.conn().execute("INSERT OR REPLACE INTO state(k, v) VALUES(?, ?)", [key::SEND_FILES, v])?)).expect("state");
        assert_eq!(refusal(relay), format!("409 {RELAY_NO_FILES}"));
        for (v, sentence) in [("", RELAY_NO_FILES), ("mystery", RELAY_NO_FILES), ("unsettled", RELAY_UNSETTLED), ("edge", RELAY_EDGE), ("off", RELAY_OFF), ("mcas", Reason::Mcas.sentence()), ("no-grant", Reason::NoGrant.sentence())] {
            says(v);
            assert_eq!(refusal(relay), format!("409 {sentence}"), "{v}");
        }
        says("1");
        let s = appdb::slot_row(relay).expect("row").expect("slot");
        assert_eq!(files_refusal(&s), None);
        // it can, and is not connected
        assert!(refusal(relay).contains("not connected"));
        assert_eq!(refusal(shared), format!("409 {}", Reason::SharedAccount.sentence()));
        assert!(takes_commands(light, "sendfile").is_ok());
        assert_eq!(refusal(999), format!("409 {}", Reason::NoLight.sentence()));
        // the other commands keep their own rules
        assert!(takes_commands(browser, "send").is_ok());
        // a download goes to the browser or, without one, to the light agent: never to a shared account
        appdb::set_light(shared, true).expect("light");
        assert!(takes_commands(light, "download").is_ok());
        assert!(takes_commands(browser, "download").is_ok());
        assert_eq!(takes_commands(shared, "download").expect_err("refused").to_string(), "409 A shared account cannot download files.");
        match saved {
            // SAFETY: as above
            Some(v) => unsafe { std::env::set_var("APP_DB", v) },
            // SAFETY: as above
            None => unsafe { std::env::remove_var("APP_DB") },
        }
    }

    #[test]
    fn inputs() {
        assert!(chat_name(Some(&json!("  "))).is_err());
        assert_eq!(
            command_of("react", json!({"chat": "c", "mid": "1", "emoji": "like"}).as_object().unwrap()).ok().unwrap().2,
            r#"{"mid":"1","emoji":"like"}"#
        );
        assert!(command_of("react", json!({"chat": "c", "mid": "1", "emoji": "x"}).as_object().unwrap()).is_err());
        assert_eq!(command_of("reply", json!({"chat": "c", "mid": "1", "text": "t"}).as_object().unwrap()).ok().unwrap().2, r#"{"mid":"1","text":"t"}"#);
    }
}
