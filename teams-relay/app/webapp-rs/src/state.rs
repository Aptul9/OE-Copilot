//! The state rows of data/N/messages.db and their schemas (src/shared/slot-db/state.ts): every field falls back on its
//! own (zod .catch), a value that is not an object gives the fallback, keys come out in schema order.

use crate::calling::meeting::{END_WORDS, NAME_MAX, PEOPLE_MAX};
use serde_json::{Map, Value, json};

pub mod key {
    pub const HEALTH: &str = "health";
    pub const PRESENCE: &str = "presence";
    pub const LOGIN_WATCH: &str = "login_watch";
    pub const ACTIVE_CHAT: &str = "active_chat";
    pub const VIEWING: &str = "viewing";
    pub const ME: &str = "me";
    pub const ACTIVITY_TS: &str = "activity_ts";
    pub const CHECK_SEEN: &str = "check_seen";
    pub const CALL: &str = "call";
    pub const IN_CALL: &str = "in_call";
    pub const RELAY: &str = "relay";
    pub const DESKTOP: &str = "desktop";
    pub const CALL_AUDIO: &str = "call_audio";
    pub const SEND_FILES: &str = "send_files";
    pub const LIGHT_TOKEN: &str = "light_token";
    pub const STATUS_NAMES: &str = "status_names";
    pub const MEETING_END: &str = "meeting_end";
    pub const CALL_JOIN: &str = "call_join";
    pub const MEETING_CAPTURE: &str = "meeting_capture";
}

pub fn cmd_result_key(id: i64) -> String {
    format!("cmd_result:{id}")
}

pub fn meeting_key(chat: &str) -> String {
    format!("meeting:{chat}")
}

/// How far a command that moves a file is, 0 to 100.
pub fn cmd_progress_key(id: i64) -> String {
    format!("cmd_progress:{id}")
}

pub fn members_key(chat: &str) -> String {
    format!("members:{chat}")
}

pub const CALL_FRESH_FOR: f64 = 10.0;
/// Seconds a meeting end stays news for the phone.
pub const CALL_END_FRESH_FOR: f64 = 10.0;
/// The phases of a meeting session as the worker reports them, and the ones the card of a call in progress shows: `ended`
/// reaches the phone only as the word of a `callend` event.
pub const SESSION_PHASES: [&str; 4] = ["joining", "lobby", "in", "ended"];
pub const CARD_PHASES: [&str; 3] = ["joining", "lobby", "in"];
/// Why a join command can fail, as the host writes it.
pub const JOIN_REASONS: [&str; 8] = ["busy", "not-live", "no-target", "stale-chat", "bad-link", "expired", "rebound", "unsupported"];

/// z.string().catch(d)
pub fn s(o: &Map<String, Value>, k: &str, d: &str) -> String {
    o.get(k).and_then(Value::as_str).unwrap_or(d).to_string()
}

/// z.number().catch(d)
pub fn n(o: &Map<String, Value>, k: &str, d: f64) -> f64 {
    o.get(k).and_then(Value::as_f64).unwrap_or(d)
}

/// z.boolean().catch(d)
pub fn b(o: &Map<String, Value>, k: &str, d: bool) -> bool {
    o.get(k).and_then(Value::as_bool).unwrap_or(d)
}

/// z.number() kept as JSON (an integer stays one)
fn nv(o: &Map<String, Value>, k: &str) -> Value {
    match o.get(k) {
        Some(v @ Value::Number(_)) => v.clone(),
        _ => json!(0),
    }
}

/// parseState: JSON of a row; missing, broken or not an object gives None (the caller's fallback).
pub fn object(raw: Option<&str>) -> Option<Map<String, Value>> {
    let raw = raw.filter(|r| !r.is_empty())?;
    match serde_json::from_str::<Value>(raw).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Identity {
    pub name: String,
    pub email: String,
    pub tenant: String,
    pub av: String,
    pub logo: String,
}

impl Identity {
    pub fn parse(raw: Option<&str>) -> Self {
        let o = object(raw).unwrap_or_default();
        Identity { name: s(&o, "name", ""), email: s(&o, "email", ""), tenant: s(&o, "tenant", ""), av: s(&o, "av", ""), logo: s(&o, "logo", "") }
    }
    pub fn json(&self) -> Value {
        json!({ "name": self.name, "email": self.email, "tenant": self.tenant, "av": self.av, "logo": self.logo })
    }
}

/// The computer of the relay of an account on another computer and its last sync.
pub struct RelayLink {
    pub host: String,
    pub seen: Value,
}

impl RelayLink {
    pub fn parse(raw: Option<&str>) -> Self {
        let o = object(raw).unwrap_or_default();
        RelayLink { host: s(&o, "host", ""), seen: nv(&o, "seen") }
    }
}

pub struct Viewing {
    pub chat: String,
    pub ts: f64,
}

impl Viewing {
    pub fn parse(raw: Option<&str>) -> Self {
        let o = object(raw).unwrap_or_default();
        Viewing { chat: s(&o, "chat", ""), ts: n(&o, "ts", 0.0) }
    }
}

/// The incoming call (since, seen: ms on the wall clock).
#[derive(Clone, Debug)]
pub struct CallState {
    pub caller: String,
    pub since: Value,
    pub seen: f64,
    pub ringing: bool,
}

impl CallState {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let o = object(raw)?;
        Some(CallState { caller: s(&o, "caller", ""), since: nv(&o, "since"), seen: n(&o, "seen", 0.0), ringing: b(&o, "ringing", false) })
    }
}

/// The call in progress; muted absent while the agent cannot read it; `meeting` the sanitized view of a meeting call.
#[derive(Clone)]
pub struct InCall {
    pub caller: String,
    pub since: Value,
    pub seen: f64,
    pub active: bool,
    pub muted: Option<bool>,
    pub meeting: Option<Value>,
}

// the people of a meeting are never printed
impl std::fmt::Debug for InCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InCall")
            .field("caller", &self.caller)
            .field("since", &self.since)
            .field("seen", &self.seen)
            .field("active", &self.active)
            .field("muted", &self.muted)
            .field("meeting", &self.meeting.is_some())
            .finish()
    }
}

impl InCall {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let o = object(raw)?;
        Some(InCall {
            caller: s(&o, "caller", ""),
            since: nv(&o, "since"),
            seen: n(&o, "seen", 0.0),
            active: b(&o, "active", false),
            muted: o.get("muted").and_then(Value::as_bool),
            meeting: o.get("meeting").and_then(meeting_view),
        })
    }
}

/// A count of people the phone may show: an integer from 0 to 100000, else 0.
fn count(o: &Map<String, Value>, k: &str) -> i64 {
    o.get(k).and_then(Value::as_i64).filter(|n| (0..=100_000).contains(n)).unwrap_or(0)
}

/// One person of a meeting: a name cut at `NAME_MAX` characters and the two marks, nothing else; no name, no person.
fn person(v: &Value) -> Option<Value> {
    let o = v.as_object()?;
    let name: String = o.get("name")?.as_str()?.chars().take(NAME_MAX).collect();
    Some(json!({ "name": name, "muted": b(o, "muted", false), "lobby": b(o, "lobby", false) }))
}

/// The `meeting` object of a call as the phone may see it: a phase of the four of a session, an end word of `END_WORDS` with
/// `ended` only, two counts, and at most `PEOPLE_MAX` people. Anything else of the row is dropped; no phase, no meeting.
pub fn meeting_view(v: &Value) -> Option<Value> {
    let o = v.as_object()?;
    let phase = o.get("phase")?.as_str().filter(|p| SESSION_PHASES.contains(p))?;
    let mut m = Map::new();
    m.insert("phase".into(), json!(phase));
    if phase == "ended"
        && let Some(end) = o.get("end").and_then(Value::as_str).filter(|e| END_WORDS.contains(e))
    {
        m.insert("end".into(), json!(end));
    }
    m.insert("count".into(), json!(count(o, "count")));
    m.insert("waiting".into(), json!(count(o, "waiting")));
    let people: Vec<Value> = o.get("people").and_then(Value::as_array).map(|a| a.iter().filter_map(person).take(PEOPLE_MAX).collect()).unwrap_or_default();
    m.insert("people".into(), Value::Array(people));
    Some(Value::Object(m))
}

/// The `calls` entry of a call in progress, with the view of its meeting after `active` when the phase is one of the card's.
pub fn call_entry(acc: i64, c: &InCall, now_ms: f64) -> Option<Value> {
    let (caller, since, muted) = in_call_of(Some(c), now_ms)?;
    let mut o = Map::new();
    o.insert("acc".into(), json!(acc));
    o.insert("caller".into(), json!(caller));
    o.insert("since".into(), since);
    if let Some(m) = muted {
        o.insert("muted".into(), json!(m));
    }
    o.insert("active".into(), json!(true));
    if let Some(m) = c.meeting.as_ref().filter(|m| m["phase"].as_str().is_some_and(|p| CARD_PHASES.contains(&p))) {
        o.insert("meeting".into(), m.clone());
    }
    Some(Value::Object(o))
}

/// The end of a meeting call as the host wrote it once (`since`, `seen`: ms on the wall clock). `caller` is the label the
/// worker gave the call.
#[derive(Clone)]
pub struct CallEndNote {
    pub caller: String,
    pub since: Value,
    pub end: String,
    pub seen: f64,
}

impl CallEndNote {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let o = object(raw)?;
        Some(CallEndNote { caller: s(&o, "caller", ""), since: nv(&o, "since"), end: s(&o, "end", ""), seen: n(&o, "seen", 0.0) })
    }
}

/// The `callend` entry of a meeting that ended a moment ago, with a word of the closed set.
pub fn ended_entry(acc: i64, note: &CallEndNote, now_ms: f64) -> Option<Value> {
    if now_ms - note.seen > CALL_END_FRESH_FOR * 1000.0 || !END_WORDS.contains(&note.end.as_str()) {
        return None;
    }
    Some(json!({ "acc": acc, "caller": note.caller, "since": note.since, "end": note.end }))
}

/// The call the account rings with now: caller and since.
pub fn ringing_call(c: Option<&CallState>, now_ms: f64) -> Option<(String, Value)> {
    let c = c?;
    if !c.ringing || now_ms - c.seen > CALL_FRESH_FOR * 1000.0 {
        return None;
    }
    Some((c.caller.clone(), c.since.clone()))
}

/// The call in progress, if the agent saw it a moment ago: caller, since, muted.
pub fn in_call_of(c: Option<&InCall>, now_ms: f64) -> Option<(String, Value, Option<bool>)> {
    let c = c?;
    if !c.active || now_ms - c.seen > CALL_FRESH_FOR * 1000.0 {
        return None;
    }
    Some((c.caller.clone(), c.since.clone(), c.muted))
}

/// The sign-in of a light account (src/shared/slot-db/state.ts LightSignIn).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LightSignIn {
    pub at: f64,
    pub expires_on: f64,
    pub refused: bool,
    pub session: Option<bool>,
    pub browser: Option<bool>,
    pub mcas: Option<bool>,
    pub broker: Option<bool>,
}

impl LightSignIn {
    /// An object that is not one, or an optional field of the wrong type, fails the whole parse: the fallback.
    pub fn parse_value(v: &Value) -> Self {
        let Value::Object(o) = v else { return Self::default() };
        let opt = |k: &str| -> Result<Option<bool>, ()> {
            match o.get(k) {
                None => Ok(None),
                Some(Value::Bool(b)) => Ok(Some(*b)),
                Some(_) => Err(()),
            }
        };
        let (Ok(session), Ok(browser), Ok(mcas), Ok(broker)) = (opt("session"), opt("browser"), opt("mcas"), opt("broker")) else { return Self::default() };
        LightSignIn { at: n(o, "at", 0.0), expires_on: n(o, "expiresOn", 0.0), refused: b(o, "refused", false), session, browser, mcas, broker }
    }
}

/// Members of a chat; Members.parse throws on a value that is not an object.
pub fn members(v: &Value) -> Option<Value> {
    let Value::Object(o) = v else { return None };
    let names: Vec<Value> = match o.get("names") {
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => a.clone(),
        _ => vec![],
    };
    let ts = match o.get("ts") {
        Some(v @ Value::Number(_)) => v.clone(),
        _ => json!(0),
    };
    Some(json!({ "ts": ts, "names": names }))
}

/// healthOf: the agent's row, plus whether the agent still writes it. Older than a minute, it no longer describes
/// reality; `added` is when the slot was switched on.
pub fn health_of(saved: &Value, added: i64, now_s: f64) -> Map<String, Value> {
    let mut h = match saved {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    let ts = crate::js::number(h.get("ts"));
    let ts = if ts.is_nan() { 0.0 } else { ts };
    let agent_ok = now_s - ts < 60.0;
    crate::js::set(&mut h, "agent", Some(json!(if agent_ok { "ok" } else { "stale" })));
    if !agent_ok {
        let starting = now_s - (added as f64) < 180.0;
        crate::js::set(&mut h, "teams", Some(json!(if starting { "starting" } else { "unknown" })));
        crate::js::set(&mut h, "watcher", Some(json!("stale")));
        crate::js::set(&mut h, "overall", Some(json!(if starting { "yellow" } else { "red" })));
    }
    if h.get("overall").is_none_or(Value::is_null) {
        crate::js::set(&mut h, "overall", Some(json!("yellow")));
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health() {
        let h = health_of(&json!({"cdp": "ok", "ts": 100, "teams": "ok", "overall": "green"}), 0, 130.0);
        assert_eq!(Value::Object(h).to_string(), r#"{"cdp":"ok","ts":100,"teams":"ok","overall":"green","agent":"ok"}"#);
        let h = health_of(&json!({"ts": 100, "teams": "ok", "overall": "green"}), 50, 200.0);
        assert_eq!(Value::Object(h).to_string(), r#"{"ts":100,"teams":"starting","overall":"yellow","agent":"stale","watcher":"stale"}"#);
        let h = health_of(&json!({}), 0, 1000.0);
        assert_eq!(Value::Object(h).to_string(), r#"{"agent":"stale","teams":"unknown","watcher":"stale","overall":"red"}"#);
    }

    #[test]
    fn schemas() {
        assert_eq!(Identity::parse(Some(r#"{"name":5,"email":"a","x":1}"#)).json().to_string(), r#"{"name":"","email":"a","tenant":"","av":"","logo":""}"#);
        assert_eq!(Identity::parse(Some("[1]")), Identity::default());
        assert!(CallState::parse(Some("nope")).is_none());
        assert_eq!(LightSignIn::parse_value(&json!({"at": 5, "session": "x"})), LightSignIn::default());
        assert_eq!(LightSignIn::parse_value(&json!({"at": 5, "broker": true})).broker, Some(true));
        assert_eq!(members(&json!({"ts": 3, "names": ["a", 1]})), Some(json!({"ts": 3, "names": []})));
    }

    fn meeting_replies() -> Value {
        serde_json::from_str(include_str!("routes/meeting-replies.json")).expect("fixture")
    }

    fn lists_of(f: &Value, k: &str) -> Vec<String> {
        f["reference_lists"][k].as_array().expect("list").iter().map(|v| v.as_str().expect("word").to_string()).collect()
    }

    fn keys(v: &Value) -> Vec<&str> {
        v.as_object().expect("object").keys().map(String::as_str).collect()
    }

    #[test]
    fn the_meeting_view_is_what_the_app_may_see_and_nothing_else() {
        use crate::calling::meeting::{NAME_MAX, PEOPLE_MAX};
        let raw = json!({
            "phase": "in", "end": "left", "count": 2, "waiting": 1, "link": "https://example.invalid/x", "token": "t",
            "people": [{ "name": "Anna", "muted": true, "lobby": false, "mri": "8:orgid:x" }]
        });
        assert_eq!(meeting_view(&raw).expect("view").to_string(), r#"{"phase":"in","count":2,"waiting":1,"people":[{"name":"Anna","muted":true,"lobby":false}]}"#);
        // an end word is kept with `ended` only, and only a known one
        let ended = |end: Value| meeting_view(&json!({ "phase": "ended", "end": end, "count": 0, "waiting": 0, "people": [] })).expect("view");
        assert_eq!(ended(json!("removed")).to_string(), r#"{"phase":"ended","end":"removed","count":0,"waiting":0,"people":[]}"#);
        for bad in [json!("gone"), json!("Left"), json!(""), json!(5), Value::Null] {
            assert!(ended(bad.clone()).get("end").is_none(), "{bad}");
        }
        assert_eq!(keys(&ended(json!("left"))), lists_of(&meeting_replies(), "meeting_keys"));
        // only the four session phases are read
        for bad in [json!({ "phase": "paused" }), json!({ "phase": 3 }), json!({}), json!("in"), json!([1]), Value::Null] {
            assert!(meeting_view(&bad).is_none(), "{bad}");
        }
        for phase in ["joining", "lobby", "in", "ended"] {
            assert_eq!(meeting_view(&json!({ "phase": phase })).expect("view")["phase"], phase);
        }
        // counts are integers from 0 to 100000, else 0
        let count = |c: Value| meeting_view(&json!({ "phase": "in", "count": c, "waiting": c })).expect("view");
        for (given, kept) in [(json!(0), 0), (json!(100000), 100000), (json!(100001), 0), (json!(-1), 0), (json!(2.5), 0), (json!("3"), 0), (Value::Null, 0)] {
            let v = count(given.clone());
            assert_eq!((&v["count"], &v["waiting"]), (&json!(kept), &json!(kept)), "{given}");
        }
        assert_eq!(meeting_view(&json!({ "phase": "in" })).expect("view").to_string(), r#"{"phase":"in","count":0,"waiting":0,"people":[]}"#);
        // people: at most PEOPLE_MAX, names cut at 60, the three keys, a person without a name is dropped
        let many: Vec<Value> = (0..PEOPLE_MAX + 5).map(|i| json!({ "name": format!("P{i}") })).collect();
        let v = meeting_view(&json!({ "phase": "in", "people": many })).expect("view");
        assert_eq!(v["people"].as_array().expect("people").len(), PEOPLE_MAX);
        assert_eq!(v["people"][0].to_string(), r#"{"name":"P0","muted":false,"lobby":false}"#);
        assert_eq!(keys(&v["people"][0]), lists_of(&meeting_replies(), "people_keys"));
        let odd = json!({ "phase": "in", "people": [{ "name": "é".repeat(NAME_MAX + 9), "muted": "yes", "lobby": 1 }, { "muted": true }, 7, { "name": 5 }] });
        let v = meeting_view(&odd).expect("view");
        assert_eq!(v["people"].as_array().expect("people").len(), 1);
        assert_eq!((v["people"][0]["name"].as_str().map(|n| n.chars().count()), &v["people"][0]["muted"], &v["people"][0]["lobby"]), (Some(NAME_MAX), &json!(false), &json!(false)));
        assert_eq!(meeting_view(&json!({ "phase": "in", "people": "x" })).expect("view")["people"], json!([]));
    }

    /// What `CallReaders::ringing` built inline before `call_entry` took its place.
    fn built_before(acc: i64, c: &InCall, now_ms: f64) -> Option<Value> {
        let (caller, since, muted) = in_call_of(Some(c), now_ms)?;
        let mut o = Map::new();
        o.insert("acc".into(), json!(acc));
        o.insert("caller".into(), json!(caller));
        o.insert("since".into(), since);
        if let Some(m) = muted {
            o.insert("muted".into(), json!(m));
        }
        o.insert("active".into(), json!(true));
        Some(Value::Object(o))
    }

    #[test]
    fn a_plain_call_entry_is_what_it_was_and_a_meeting_call_adds_its_view_after_active() {
        let now = 1_800_000_000_000.0;
        let row = |extra: &str, active: bool, seen: i64| format!(r#"{{"caller":"Anna","since":1799999990000,"seen":{seen},"active":{active}{extra}}}"#);
        let plain = |extra: &str| InCall::parse(Some(&row(extra, true, 1_799_999_999_000))).expect("row");
        assert_eq!(call_entry(4, &plain(r#","muted":false"#), now).expect("entry").to_string(), r#"{"acc":4,"caller":"Anna","since":1799999990000,"muted":false,"active":true}"#);
        assert_eq!(call_entry(4, &plain(""), now).expect("entry").to_string(), r#"{"acc":4,"caller":"Anna","since":1799999990000,"active":true}"#);
        for extra in ["", r#","muted":true"#, r#","muted":"x""#] {
            assert_eq!(call_entry(9, &plain(extra), now), built_before(9, &plain(extra), now), "{extra}");
        }
        // not a call in progress: not active, or not seen for ten seconds
        assert!(call_entry(4, &InCall::parse(Some(&row("", false, 1_799_999_999_000))).expect("row"), now).is_none());
        assert!(call_entry(4, &InCall::parse(Some(&row("", true, 1_799_999_989_000))).expect("row"), now).is_none());
        // a meeting call: its view after `active`, whatever else the row holds
        let view = r#""meeting":{"phase":"lobby","count":0,"waiting":0,"people":[],"junk":1}"#;
        let entry = call_entry(4, &plain(&format!(",{view}")), now).expect("entry");
        assert_eq!(entry.to_string(), r#"{"acc":4,"caller":"Anna","since":1799999990000,"active":true,"meeting":{"phase":"lobby","count":0,"waiting":0,"people":[]}}"#);
        let with_muted = call_entry(4, &plain(&format!(r#","muted":true,{view}"#)), now).expect("entry");
        assert_eq!(keys(&with_muted), ["acc", "caller", "since", "muted", "active", "meeting"]);
        for phase in ["joining", "lobby", "in"] {
            let e = call_entry(4, &plain(&format!(r#","meeting":{{"phase":"{phase}"}}"#)), now).expect("entry");
            assert_eq!(e["meeting"]["phase"], phase);
        }
        // `ended` is not a card phase, and a meeting that is no meeting adds no key
        for meeting in [r#"{"phase":"ended","end":"left"}"#, r#"{"phase":"paused"}"#, r#""x""#, "null", "{}"] {
            let e = call_entry(4, &plain(&format!(r#","meeting":{meeting}"#)), now).expect("entry");
            assert_eq!(e, built_before(4, &plain(""), now).expect("entry"), "{meeting}");
        }
    }

    #[test]
    fn a_call_end_entry_lives_ten_seconds_and_only_with_a_known_word() {
        use crate::calling::meeting::END_WORDS;
        assert_eq!(CALL_END_FRESH_FOR, 10.0);
        let note = |end: &str| CallEndNote { caller: "Weekly sync".into(), since: json!(1_700_000_000_000_i64), end: end.into(), seen: 1_000_000.0 };
        assert_eq!(ended_entry(3, &note("removed"), 1_005_000.0).expect("entry").to_string(), r#"{"acc":3,"caller":"Weekly sync","since":1700000000000,"end":"removed"}"#);
        assert!(ended_entry(3, &note("removed"), 1_010_000.0).is_some(), "ten seconds old still counts");
        assert!(ended_entry(3, &note("removed"), 1_010_001.0).is_none());
        assert!(ended_entry(3, &note("removed"), 990_000.0).is_some(), "a clock that is behind does not hide it");
        for word in END_WORDS {
            assert_eq!(ended_entry(3, &note(word), 1_000_000.0).expect("entry")["end"], word);
        }
        for bad in ["", "gone", "Left", "left ", "ended:", "in"] {
            assert!(ended_entry(3, &note(bad), 1_000_000.0).is_none(), "{bad}");
        }
        let unseen = CallEndNote { seen: 0.0, ..note("left") };
        assert!(ended_entry(3, &unseen, 1_000_000.0).is_none(), "a note without a time is not fresh");
    }

    #[test]
    fn the_meeting_contract_lists_are_the_ones_of_the_worker() {
        use crate::calling::join::Phase;
        use crate::calling::meeting::{END_WORDS, End};
        let f = meeting_replies();
        assert_eq!(END_WORDS.to_vec(), lists_of(&f, "end_words"));
        assert_eq!(SESSION_PHASES.to_vec(), lists_of(&f, "phases_rust"));
        assert_eq!(CARD_PHASES.to_vec(), lists_of(&f, "phases_typescript_const"));
        assert_eq!(JOIN_REASONS.to_vec(), lists_of(&f, "command_reasons"));
        let worker = [Phase::Joining, Phase::Lobby, Phase::In, Phase::Ended].map(Phase::word);
        assert_eq!(SESSION_PHASES, worker);
        let ends = [End::Left, End::Cancelled, End::Ended, End::Removed, End::Denied, End::NotFound, End::Mismatch, End::Refused, End::Media, End::Timeout, End::Error];
        assert_eq!(END_WORDS, ends.map(End::word));
        // the card phases are the session phases but `ended`, and `ended` is in no card list
        let without: Vec<&str> = SESSION_PHASES.iter().copied().filter(|p| *p != "ended").collect();
        assert_eq!(CARD_PHASES.to_vec(), without);
        assert!(!CARD_PHASES.contains(&"ended") && SESSION_PHASES.contains(&"ended"));
        assert_eq!(f["reference_lists"]["phases_relation"], "phases_rust minus ended equals phases_typescript_const");
        // eight reasons, and each entry uses some of them
        assert_eq!(JOIN_REASONS.len(), 8);
        for entry in ["chat", "link"] {
            for reason in f["reference_lists"]["reasons_by_entry"][entry].as_array().expect("reasons") {
                assert!(JOIN_REASONS.contains(&reason.as_str().expect("word")), "{entry} {reason}");
            }
        }
    }
}
