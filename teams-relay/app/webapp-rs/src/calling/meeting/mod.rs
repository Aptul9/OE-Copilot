//! The meeting model of the join: the target of a meeting (from a pasted link or from the properties of a live meeting
//! chat), the bodies sent to the conversation service, the roster, the words an end is reported with and the note a
//! meeting chat is observed through. Pure functions on JSON: no IO, no clock (the caller passes the time), total on any
//! input, and nothing here prints or returns a link, a code, a passcode or an id of a meeting.

use serde_json::{Map, Value};

#[cfg(test)]
pub(crate) mod testing;

/// What a join aims at: the ids of a meeting (a thread, its tenant and organizer, and the code and passcode when known), or
/// a meeting code to resolve into them first.
#[derive(Clone, PartialEq)]
pub enum Target {
    Ids { thread: String, tenant: String, organizer: String, data: Option<Value> },
    Code { code: String, passcode: Option<String> },
}

/// The ids a resolved code gives, the same fields as `Target::Ids`. Teams hides the thread, with the roster, from an account that
/// has to wait in the lobby: that meeting is joined by its code.
pub struct Resolved {
    pub thread: Option<String>,
    pub tenant: String,
    pub organizer: String,
    pub data: Value,
}

/// The closed set of words a meeting call ends with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    Left,
    Cancelled,
    Ended,
    Removed,
    Denied,
    NotFound,
    Mismatch,
    Refused,
    Media,
    Timeout,
    Error,
}

pub const END_WORDS: [&str; 11] = ["left", "cancelled", "ended", "removed", "denied", "not-found", "mismatch", "refused", "media", "timeout", "error"];

/// `callKeepAliveInterval` when an acceptance carries none, in seconds.
pub const KEEPALIVE_DEFAULT_S: u64 = 2700;

pub const PEOPLE_MAX: usize = 30;
pub const NAME_MAX: usize = 60;

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub name: String,
    pub muted: bool,
    pub lobby: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct People {
    pub count: u32,
    pub waiting: u32,
    pub list: Vec<Person>,
}

/// The row `meeting:<chat>` of a chat observed by the host: when it was read, whether the meeting was live, whether a join
/// can be offered and the opaque handle of the observation. It names nothing of the meeting.
#[derive(Clone, Debug, PartialEq)]
pub struct MeetingNote {
    pub ts: f64,
    pub live: bool,
    pub ok: bool,
    pub obs: String,
}

/// Seconds a note is shown for, and after which a read is due again.
const NOTE_FRESH_S: f64 = 120.0;
const NOTE_DUE_S: f64 = 30.0;

use serde_json::json;
use std::collections::{HashMap, HashSet};

/// The digits of a meeting code: Teams gives 13 to 16 of them, and more over time.
const CODE_LEN: std::ops::RangeInclusive<usize> = 9..=20;

/// The hosts of the links of Teams for work and school.
const HOSTS: [&str; 2] = ["teams.microsoft.com", "teams.cloud.microsoft"];

/// What joins the post of a channel to its thread, in the thread of a `Target::Ids`, as Teams writes the two.
const POST: &str = ";messageid=";

/// A search that walks a value stops at this depth.
const DEPTH: usize = 6;

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut at = v;
    for k in path {
        at = at.get(k)?;
    }
    at.as_str()
}

fn guid(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.split('-').collect();
    let sizes = [8, 4, 4, 4, 12];
    if parts.len() != sizes.len() || parts.iter().zip(sizes).any(|(p, n)| p.len() != n || !p.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    Some(s.to_ascii_lowercase())
}

fn alnum(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Strict `%XX`: a malformed escape or a non-ASCII result is refused.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        if c == b'%' {
            let (h, l) = (b.get(i + 1)?, b.get(i + 2)?);
            let hi = (*h as char).to_digit(16)?;
            let lo = (*l as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(c);
            i += 1;
        }
    }
    if !out.is_ascii() {
        return None;
    }
    String::from_utf8(out).ok()
}

/// `name[=value]` pairs of a query, split on `&`, empty pairs skipped, nothing decoded.
fn pairs(query: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    query.split('&').filter(|p| !p.is_empty()).map(|p| match p.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (p, None),
    })
}

impl Target {
    pub fn kind(&self) -> &'static str {
        match self {
            Target::Ids { .. } => "ids",
            Target::Code { .. } => "code",
        }
    }

    pub fn validate(&self) -> bool {
        match self {
            Target::Code { code, passcode } => {
                CODE_LEN.contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit()) && passcode.as_deref().is_none_or(|p| alnum(p, 32))
            }
            Target::Ids { thread, tenant, organizer, .. } => (is_meeting_thread(thread) || is_channel_post(thread)) && guid(tenant).is_some() && guid(organizer).is_some(),
        }
    }
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Target({})", self.kind())
    }
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolved")
    }
}

/// The link grammar of the join, by bytes: no URL parser and nothing Unicode aware, so that the phone applies the same
/// rules (`links.json` is the contract of both).
pub fn parse_link(text: &str) -> Option<Target> {
    let t = text.trim_matches([' ', '\t', '\n', '\x0c', '\r']);
    // printable ASCII only, so the length in bytes is the length in UTF-16 units
    if t.is_empty() || !t.bytes().all(|b| (0x21..=0x7e).contains(&b)) || t.len() > 2048 || t.contains('#') {
        return None;
    }
    if !t.get(..8)?.eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = t.get(8..)?;
    let (host, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    if !HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h)) {
        return None;
    }
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    if let Some(code) = path.strip_prefix("/meet/") {
        return code_link(code, query);
    }
    if let Some(ids) = path.strip_prefix("/l/meetup-join/") {
        return ids_link(ids, query);
    }
    None
}

fn code_link(code: &str, query: &str) -> Option<Target> {
    if !CODE_LEN.contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut passcode = None;
    for (name, value) in pairs(query) {
        if name == "p" {
            let v = value.filter(|v| alnum(v, 32))?;
            if passcode.replace(v.to_string()).is_some() {
                return None;
            }
        }
    }
    Some(Target::Code { code: code.to_string(), passcode })
}

fn ids_link(path: &str, query: &str) -> Option<Target> {
    let mut segments = path.split('/');
    let (thread, message) = (segments.next()?, segments.next()?);
    if thread.is_empty() || message.is_empty() || segments.next().is_some() {
        return None;
    }
    let thread = percent_decode(thread)?;
    let thread = if is_meeting_thread(&thread) { thread } else { Some(format!("{thread}{POST}{message}")).filter(|t| is_channel_post(t))? };
    let mut context = pairs(query).filter(|(name, _)| *name == "context");
    let raw = context.next()?.1?;
    if context.next().is_some() {
        return None;
    }
    let parsed: Value = serde_json::from_str(&percent_decode(raw)?).ok()?;
    let ids = parsed.as_object()?;
    let tenant = guid(ids.get("Tid")?.as_str()?)?;
    let organizer = guid(ids.get("Oid")?.as_str()?)?;
    Some(Target::Ids { thread, tenant, organizer, data: None })
}

/// `^19:meeting_[A-Za-z0-9_-]+@thread\.(v2|skype)$`
pub fn is_meeting_thread(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("19:meeting_") else { return false };
    let Some(name) = rest.strip_suffix("@thread.v2").or_else(|| rest.strip_suffix("@thread.skype")) else { return false };
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `^19:[A-Za-z0-9_-]+@thread\.(tacv2|skype);messageid=[0-9]+$`: the post of a channel its meeting hangs from.
fn is_channel_post(id: &str) -> bool {
    let Some((thread, message)) = id.split_once(POST) else { return false };
    let Some(name) = thread.strip_prefix("19:").and_then(|r| r.strip_suffix("@thread.tacv2").or_else(|| r.strip_suffix("@thread.skype"))) else { return false };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    !name.is_empty() && !name.starts_with("meeting_") && name.bytes().all(plain) && !message.is_empty() && message.len() <= 20 && message.bytes().all(|b| b.is_ascii_digit())
}

/// The live states among the properties: entries whose key starts with `awareness_conversationLiveState`, an object or a
/// string holding one.
fn live_states(v: &Value, depth: usize, out: &mut Vec<Map<String, Value>>) {
    let Some(map) = v.as_object() else { return };
    for (k, val) in map {
        if k.starts_with("awareness_conversationLiveState") {
            if let Some(o) = object_of(val) {
                out.push(o);
            }
        } else if depth < DEPTH {
            live_states(val, depth + 1, out);
        }
    }
}

/// An object, or a string holding one.
fn object_of(v: &Value) -> Option<Map<String, Value>> {
    match v {
        Value::Object(o) => Some(o.clone()),
        Value::String(s) => match serde_json::from_str::<Value>(s).ok()? {
            Value::Object(o) => Some(o),
            _ => None,
        },
        _ => None,
    }
}

/// An absent or null expiration is live (the read is fresh), a malformed one is not, a number is seconds or, from 1e12,
/// milliseconds.
fn unexpired(expiration: Option<&Value>, now_s: i64) -> bool {
    let v = match expiration {
        None | Some(Value::Null) => return true,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    };
    let Some(v) = v.filter(|v| v.is_finite()) else { return false };
    let secs = if v >= 1e12 { v / 1000.0 } else { v };
    secs > now_s as f64
}

pub fn is_live(properties: &Value, now_s: i64) -> bool {
    let mut states = Vec::new();
    live_states(properties, 0, &mut states);
    states.iter().any(|s| s.get("status").and_then(Value::as_str) == Some("Active") && unexpired(s.get("expiration"), now_s))
}

/// The target of a meeting chat that is live: thread a meeting thread, tenant and organizer from `meetingInfo`, else from
/// the `meeting` property (an object, or a string holding one); the code and passcode ride along when they are there. Ids
/// that `Target::validate` refuses give no target, so that no Join is offered for a meeting the worker would refuse.
pub fn live_target(thread: &str, properties: &Value, now_s: i64) -> Option<Target> {
    if !is_meeting_thread(thread) || !is_live(properties, now_s) {
        return None;
    }
    let mut sources = Vec::new();
    for key in ["meetingInfo", "meeting"] {
        sources.extend(properties.get(key).and_then(object_of));
    }
    let field = |name: &str| sources.iter().find_map(|o| o.get(name).and_then(Value::as_str).filter(|s| !s.is_empty())).map(str::to_string);
    let (tenant, organizer) = (field("tenantId")?, field("organizerId")?);
    let mut data = Map::new();
    for name in ["meetingCode", "passcode"] {
        if let Some(v) = field(name) {
            data.insert(name.to_string(), json!(v));
        }
    }
    Some(Target::Ids { thread: thread.to_string(), tenant, organizer, data: (!data.is_empty()).then_some(Value::Object(data)) }).filter(Target::validate)
}

fn endpoint_state() -> Value {
    json!({ "endpointStateSequenceNumber": 2, "endpointProperties": { "additionalEndpointProperties": { "infoShownInReportMode": "FullInformation" } } })
}

/// The request both the resolve and the subscribe make: a conversation with a roster and its links and no call in it.
fn request(me: &Value, roster_link: &str, links: &Map<String, Value>) -> Map<String, Value> {
    json!({
        "conversationRequest": {
            "conversationType": null,
            "subject": null,
            "suppressDialout": true,
            "roster": { "type": "Delta", "rosterUpdate": roster_link },
            "properties": {
                "allowConversationWithoutHost": true,
                "enableGroupCallEventMessages": true,
                "enableGroupCallUpgradeMessage": false,
                "enableGroupCallMeetupGeneration": false,
            },
            "links": links,
        },
        "participants": { "from": me, "to": [] },
        "contentSharing": null,
        "capabilities": null,
        "endpointCapabilities": 1255,
        "clientEndpointCapabilities": null,
        "endpointMetadata": {},
        "groupContext": null,
        "endpointState": endpoint_state(),
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

/// Reads the roster of a meeting by its code, which joins nothing. Null for a target that is not a code.
pub fn resolve_body(me: &Value, roster_link: &str, links: &Map<String, Value>, target: &Target) -> Value {
    let Target::Code { code, passcode } = target else { return Value::Null };
    let mut body = request(me, roster_link, links);
    let mut data = Map::new();
    data.insert("meetingCode".into(), json!(code));
    if let Some(p) = passcode {
        data.insert("passcode".into(), json!(p));
    }
    body.insert("groupChat".into(), Value::Null);
    body.insert("meetingInfo".into(), Value::Null);
    body.insert("meetingData".into(), Value::Object(data));
    body.insert("shouldResurrect".into(), json!("resurrect"));
    Value::Object(body)
}

/// Subscribes to the conversation of a meeting by its ids, or by its code when Teams gave no thread.
pub fn subscribe_body(me: &Value, roster_link: &str, links: &Map<String, Value>, target: &Target) -> Value {
    let Target::Ids { thread, tenant, organizer, .. } = target else { return resolve_body(me, roster_link, links, target) };
    let (thread, message) = thread.split_once(POST).unwrap_or((thread, "0"));
    let mut body = request(me, roster_link, links);
    body.insert("groupChat".into(), json!({ "threadId": thread, "messageId": message }));
    body.insert("meetingInfo".into(), json!({ "organizerId": organizer, "tenantId": tenant }));
    body.insert("meetingData".into(), Value::Null);
    Value::Object(body)
}

/// The ids the answer to a resolve gives for a code target; a target that already holds its ids needs no answer.
pub fn resolved_of(answer: &Value, target: &Target) -> Option<Resolved> {
    match target {
        Target::Ids { thread, tenant, organizer, data } => {
            Some(Resolved { thread: Some(thread.clone()), tenant: tenant.clone(), organizer: organizer.clone(), data: data.clone().unwrap_or(Value::Null) })
        }
        Target::Code { code, passcode } => {
            let thread = str_at(answer, &["activeModalities", "groupChat", "threadId"]).filter(|t| is_meeting_thread(t));
            let tenant = str_at(answer, &["meetingInfo", "tenantId"])
                .filter(|s| !s.is_empty())
                .or_else(|| str_at(answer, &["tenantId"]).filter(|s| !s.is_empty()))?;
            let organizer = str_at(answer, &["meetingInfo", "organizerId"]).filter(|s| !s.is_empty())?;
            let mut data = Map::new();
            data.insert("meetingCode".into(), json!(code));
            if let Some(p) = passcode {
                data.insert("passcode".into(), json!(p));
            }
            Some(Resolved { thread: thread.map(String::from), tenant: tenant.to_string(), organizer: organizer.to_string(), data: Value::Object(data) })
        }
    }
}

/// An acceptance is the answer of the lobby when its controller says so.
pub fn is_lobby_acceptance(body: &Value) -> bool {
    str_at(body, &["callAcceptance", "controllerName"]) == Some("lobby")
}

/// `(code, subCode)` of an end, each 0 when the body does not carry it as an integer.
pub fn end_info(body: &Value) -> (i64, i64) {
    let at = |k: &str| body.get("callEnd").and_then(|e| e.get(k)).and_then(Value::as_i64).unwrap_or(0);
    (at("code"), at("subCode"))
}

/// `callKeepAliveInterval` in seconds, only as a non-negative integer.
pub fn acceptance_keepalive(body: &Value) -> Option<u64> {
    body.get("callAcceptance")?.get("callKeepAliveInterval")?.as_u64()
}

impl End {
    pub fn word(self) -> &'static str {
        END_WORDS[self as usize]
    }
}

/// The classification of the reference, in its order.
pub fn end_of(code: i64, sub_code: i64, in_lobby: bool) -> End {
    let removal = code == 0 && matches!(sub_code, 5000 | 5300);
    if matches!(sub_code, 4097 | 5030) {
        End::Ended
    } else if removal && in_lobby {
        End::Denied
    } else if removal {
        End::Removed
    } else if code == 0 {
        End::Ended
    } else if (code == 603 || sub_code == 10603) && in_lobby {
        End::Denied
    } else if code == 410 {
        End::Media
    } else if code == 487 {
        End::Ended
    } else {
        End::Error
    }
}

type Shown = (String, String, bool, bool, bool);

struct Member {
    mri: String,
    name: String,
    muted: bool,
    /// muted by the meeting, as an organizer does
    server_muted: bool,
    call: bool,
    lobby: bool,
    version: i64,
}

impl Member {
    /// `known` is the name an earlier update gave: a later one can come without.
    fn of(mri: &str, p: &Map<String, Value>, version: i64, known: Option<&str>) -> Member {
        let name = p.get("details").and_then(|d| d.get("displayName")).and_then(Value::as_str).filter(|n| !n.is_empty()).or(known).unwrap_or("Unknown").to_string();
        let endpoints: Vec<&Value> = p.get("endpoints").and_then(Value::as_object).map(|e| e.values().collect()).unwrap_or_default();
        let server = |e: &&Value| {
            e.get("call").and_then(|c| c.get("mediaStreams")).and_then(Value::as_array).is_some_and(|streams| {
                streams.iter().any(|s| s.get("type").and_then(Value::as_str) == Some("audio") && s.get("serverMuted").and_then(Value::as_bool) == Some(true))
            })
        };
        let muted_call = |e: &&Value| {
            let own = e.get("endpointState").and_then(|s| s.get("state")).and_then(|s| s.get("isMuted")).and_then(Value::as_bool) == Some(true);
            own || server(e)
        };
        let call_endpoints: Vec<&Value> = endpoints.iter().copied().filter(|e| e.get("call").is_some_and(Value::is_object)).collect();
        let call = !call_endpoints.is_empty();
        let lobby = !call && endpoints.iter().any(|e| e.get("lobby").is_some_and(Value::is_object));
        Member { mri: mri.to_string(), name, muted: call && call_endpoints.iter().all(muted_call), server_muted: call_endpoints.iter().any(server), call, lobby, version }
    }
}

/// The people of a meeting, kept from a snapshot and its deltas. Members are keyed by MRI and ordered by first sight,
/// `version` decides which update wins, and a member that left is remembered by the version of that departure so that a
/// replay of an older update does not bring them back.
#[derive(Default)]
pub struct Roster {
    members: Vec<Member>,
    gone: HashMap<String, i64>,
    floor: Option<i64>,
    lobby_count: u32,
}

impl Roster {
    /// A delta: true when the people or the lobby count changed.
    pub fn apply(&mut self, body: &Value) -> bool {
        self.merge(body, false)
    }

    /// The snapshot of the join answer: it also drops whoever it does not list and is not newer than its sequence.
    pub fn apply_snapshot(&mut self, body: &Value) -> bool {
        self.merge(body, true)
    }

    fn merge(&mut self, body: &Value, snapshot: bool) -> bool {
        let before = self.shown();
        let lobby_before = self.lobby_count;
        let seq = body.get("sequenceNumber").and_then(Value::as_i64);
        if let Some(n) = body.get("participantCounts").and_then(|c| c.get("lobbyParticipants")).and_then(Value::as_u64) {
            self.lobby_count = u32::try_from(n).unwrap_or(u32::MAX);
        }
        let mut listed = HashSet::new();
        if let Some(participants) = body.get("participants").and_then(Value::as_object) {
            for (mri, p) in participants {
                listed.insert(mri.as_str());
                self.update(mri, p, seq, snapshot);
            }
        }
        if let (true, Some(seq)) = (snapshot, seq) {
            self.members.retain(|m| listed.contains(m.mri.as_str()) || m.version > seq);
            let floor = self.floor.map_or(seq, |f| f.max(seq));
            self.floor = Some(floor);
            self.gone.retain(|_, v| *v > floor);
        }
        self.shown() != before || self.lobby_count != lobby_before
    }

    /// What a change is judged on: a new version of the same person is not one.
    fn shown(&self) -> Vec<Shown> {
        self.members.iter().map(|m| (m.mri.clone(), m.name.clone(), m.muted, m.call, m.lobby)).collect()
    }

    fn update(&mut self, mri: &str, p: &Value, seq: Option<i64>, snapshot: bool) {
        let (version, active) = match p {
            Value::Null => (seq.unwrap_or(0), false),
            Value::Object(o) => {
                let version = o.get("version").and_then(Value::as_i64).or(seq).unwrap_or(0);
                match o.get("state").and_then(Value::as_str) {
                    Some("active") => (version, true),
                    Some("inactive") => (version, false),
                    Some(_) => {
                        self.members.retain(|m| m.mri != mri);
                        return;
                    }
                    None => return,
                }
            }
            _ => return,
        };
        let at = self.members.iter().position(|m| m.mri == mri);
        if !active {
            match at {
                Some(i) if self.members.get(i).is_some_and(|m| version < m.version) => {}
                Some(i) => {
                    self.members.remove(i);
                    self.remember(mri, version);
                }
                None => self.remember(mri, version),
            }
            return;
        }
        if self.gone.get(mri).is_some_and(|g| version <= *g) {
            return;
        }
        match at {
            Some(i) if self.members.get(i).is_some_and(|m| version < m.version) => return,
            None if !snapshot && self.floor.is_some_and(|f| version <= f) => return,
            _ => {}
        }
        let Some(o) = p.as_object() else { return };
        let m = Member::of(mri, o, version, at.and_then(|i| self.members.get(i)).map(|m| m.name.as_str()));
        match at.and_then(|i| self.members.get_mut(i)) {
            Some(slot) => *slot = m,
            None => self.members.push(m),
        }
    }

    fn remember(&mut self, mri: &str, version: i64) {
        let v = self.gone.entry(mri.to_string()).or_insert(version);
        *v = (*v).max(version);
    }

    /// Whether `own` is waiting in the lobby: None when it is not listed with a call or a lobby endpoint.
    pub fn own_lobby(&self, own: &str) -> Option<bool> {
        if own.is_empty() {
            return None;
        }
        self.members.iter().find(|m| m.mri == own).and_then(|m| (m.call || m.lobby).then_some(m.lobby))
    }

    /// Whether the meeting muted `own`.
    pub fn own_server_muted(&self, own: &str) -> bool {
        self.members.iter().any(|m| m.mri == own && m.server_muted)
    }

    /// What the phone shows: everyone but this client and the bots, the meeting before the lobby, `count` the people in
    /// the meeting with this client once it is in, `waiting` the larger of the service's count and the lobby entries.
    pub fn view(&self, own: &str) -> People {
        let (mut meeting, mut lobby) = (Vec::new(), Vec::new());
        let (mut count, mut entries) = (0u32, 0u32);
        for m in self.members.iter().filter(|m| !m.mri.starts_with("28:")) {
            let is_own = !own.is_empty() && m.mri == own;
            if m.lobby {
                entries += 1;
            } else if !is_own || m.call {
                count += 1;
            }
            if is_own {
                continue;
            }
            let person = Person { name: m.name.chars().take(NAME_MAX).collect(), muted: m.muted, lobby: m.lobby };
            if m.lobby { lobby.push(person) } else { meeting.push(person) }
        }
        meeting.extend(lobby);
        meeting.truncate(PEOPLE_MAX);
        People { count, waiting: self.lobby_count.max(entries), list: meeting }
    }
}

impl MeetingNote {
    /// Every field falls back on its own, as the other state rows do; a row that is missing or broken is all fallbacks.
    pub fn parse(raw: Option<&str>) -> MeetingNote {
        let o = crate::state::object(raw).unwrap_or_default();
        MeetingNote {
            ts: crate::state::n(&o, "ts", 0.0),
            live: crate::state::b(&o, "live", false),
            ok: crate::state::b(&o, "ok", false),
            obs: crate::state::s(&o, "obs", ""),
        }
    }

    /// Shown for two minutes after the read.
    pub fn fresh(&self, now_s: f64) -> bool {
        self.ts > 0.0 && now_s - self.ts <= NOTE_FRESH_S
    }

    /// Never read, or read more than 30 s ago.
    pub fn due(&self, now_s: f64) -> bool {
        self.ts <= 0.0 || now_s - self.ts > NOTE_DUE_S
    }

    /// What the phone gets: the note while it is fresh, else the empty one.
    pub fn public(&self, now_s: f64) -> Value {
        if self.fresh(now_s) {
            json!({ "live": self.live, "ok": self.ok, "ts": self.ts.floor() as i64, "obs": self.obs })
        } else {
            json!({ "live": false, "ok": false, "ts": 0, "obs": "" })
        }
    }

    /// The row as it is stored.
    pub fn row(&self) -> Value {
        json!({ "ts": self.ts, "live": self.live, "ok": self.ok, "obs": self.obs })
    }
}


#[cfg(test)]
mod tests {
    use super::testing::{ORGANIZER, OWN, TENANT, THREAD, delta, member, muted, waiting};
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_700_000_000;

    fn links_file() -> Value {
        serde_json::from_str(include_str!("links.json")).unwrap()
    }

    fn roster_file() -> Value {
        serde_json::from_str(include_str!("roster.json")).unwrap()
    }

    /// The text of a case: the literal one, or the template expanded, the prefix and the padding making `total_length`
    /// UTF-16 units and the suffix added after them.
    fn text_of(case: &Value) -> String {
        if let Some(t) = case.get("text").and_then(Value::as_str) {
            return t.to_string();
        }
        let t = &case["template"];
        let mut s = t["prefix"].as_str().unwrap().to_string();
        let pad = t["pad_char"].as_str().unwrap().chars().next().unwrap();
        let total = t["total_length"].as_u64().unwrap() as usize;
        while s.encode_utf16().count() < total {
            s.push(pad);
        }
        s.push_str(t.get("suffix").and_then(Value::as_str).unwrap_or(""));
        s
    }

    fn link_cases() -> Vec<Value> {
        let file = links_file();
        let mut cases = file["cases"].as_array().unwrap().clone();
        cases.extend(file["generated_cases"].as_array().unwrap().iter().cloned());
        cases
    }

    fn code(c: &str, p: Option<&str>) -> Target {
        Target::Code { code: c.to_string(), passcode: p.map(str::to_string) }
    }

    fn ids(data: Option<Value>) -> Target {
        Target::Ids { thread: THREAD.to_string(), tenant: TENANT.to_string(), organizer: ORGANIZER.to_string(), data }
    }

    /// A case of `roster.json` by the part of its id before the first hyphen.
    fn roster_case(id: &str) -> Value {
        roster_file()["cases"].as_array().unwrap().iter().find(|c| c["id"].as_str().unwrap().split('-').next() == Some(id)).unwrap().clone()
    }

    fn steps(case: &Value) -> Vec<Value> {
        case["steps"].as_array().unwrap().clone()
    }

    fn run(r: &mut Roster, step: &Value) -> bool {
        match step["op"].as_str().unwrap() {
            "apply" => r.apply(&step["body"]),
            "apply_snapshot" => r.apply_snapshot(&step["body"]),
            op => panic!("op {op}"),
        }
    }

    type Group = Vec<(String, bool)>;

    /// People as sets per group, so that first-seen order is not pinned here.
    fn groups(list: &[Person]) -> (Group, Group) {
        let mut inside: Group = list.iter().filter(|p| !p.lobby).map(|p| (p.name.clone(), p.muted)).collect();
        let mut lobby: Group = list.iter().filter(|p| p.lobby).map(|p| (p.name.clone(), p.muted)).collect();
        inside.sort();
        lobby.sort();
        (inside, lobby)
    }

    /// Every key the step expects, and no other.
    fn expect(r: &Roster, step: &Value, changed: bool, own: &str) {
        let want = &step["expect"]["roster"];
        let n = &step["n"];
        let view = r.view(own);
        if let Some(c) = want.get("changed") {
            assert_eq!(changed, c.as_bool().unwrap(), "changed, step {n}");
        }
        if let Some(c) = want.get("count") {
            assert_eq!(view.count as u64, c.as_u64().unwrap(), "count, step {n}");
        }
        if let Some(w) = want.get("waiting") {
            assert_eq!(view.waiting as u64, w.as_u64().unwrap(), "waiting, step {n}");
        }
        if let Some(l) = want.get("own_lobby") {
            assert_eq!(r.own_lobby(own), l.as_bool(), "own_lobby, step {n}");
        }
        if let Some(people) = want.get("people") {
            let expected: Vec<Person> = people
                .as_array()
                .unwrap()
                .iter()
                .map(|p| Person { name: p["name"].as_str().unwrap().to_string(), muted: p["muted"].as_bool().unwrap(), lobby: p["lobby"].as_bool().unwrap() })
                .collect();
            assert_eq!(view.list.len(), expected.len(), "people, step {n}");
            assert_eq!(groups(&view.list), groups(&expected), "people, step {n}");
        }
    }

    fn play(case: &str) -> Roster {
        let c = roster_case(case);
        let own = c["own"].as_str().unwrap().to_string();
        let mut r = Roster::default();
        for s in steps(&c) {
            let changed = run(&mut r, &s);
            expect(&r, &s, changed, &own);
        }
        r
    }

    #[test]
    fn a_modern_link_gives_the_code_and_the_passcode() {
        let t = parse_link("https://teams.microsoft.com/meet/123456789012?p=abc123").unwrap();
        assert_eq!(t, code("123456789012", Some("abc123")));
        assert_eq!(t.kind(), "code");
        assert!(t.validate());
        let t = parse_link("https://teams.microsoft.com/meet/123456789012").unwrap();
        assert_eq!(t, code("123456789012", None));
        assert_eq!(t.kind(), "code");
        let t = parse_link(" \t\r\n https://TEAMS.microsoft.com/meet/123456789?x=1&p=Zz9&y \n").unwrap();
        assert_eq!(t, code("123456789", Some("Zz9")));
    }

    #[test]
    fn a_legacy_link_gives_the_thread_the_tenant_and_the_organizer() {
        let context = "%7b%22Tid%22%3a%22AAAAAAAA-0000-4000-8000-000000000001%22%2c%22Oid%22%3a%2200000000-0000-4000-8000-000000000002%22%7d";
        let link = format!("https://teams.microsoft.com/l/meetup-join/19%3ameeting_ZmljdGl0aW91cw%40thread.v2/1700000000000?p=x&context={context}");
        let t = parse_link(&link).unwrap();
        assert_eq!(t.kind(), "ids");
        assert_eq!(
            t,
            Target::Ids {
                thread: THREAD.to_string(),
                tenant: "aaaaaaaa-0000-4000-8000-000000000001".to_string(),
                organizer: ORGANIZER.to_string(),
                data: None
            }
        );
        assert!(t.validate());
        let t = parse_link(&format!("https://teams.microsoft.com/l/meetup-join/19:meeting_ZmljdGl0aW91cw@thread.skype/0?context={context}")).unwrap();
        assert!(matches!(t, Target::Ids { ref thread, .. } if thread == "19:meeting_ZmljdGl0aW91cw@thread.skype"));
    }

    #[test]
    fn the_link_cases_file_is_the_contract() {
        let cases = link_cases();
        assert_eq!(cases.len(), 112);
        let mut accepted = 0;
        for case in &cases {
            let id = case["id"].as_str().unwrap();
            let want = case["kind"].as_str();
            let got = parse_link(&text_of(case));
            assert_eq!(got.as_ref().map(Target::kind), want, "{id}");
            let Some(got) = got else { continue };
            accepted += 1;
            assert!(got.validate(), "{id}");
            let parts = &case["parts"];
            match got {
                Target::Code { code, passcode } => {
                    assert_eq!(code, parts["code"].as_str().unwrap(), "{id}");
                    assert_eq!(passcode.as_deref(), parts["passcode"].as_str(), "{id}");
                }
                Target::Ids { thread, tenant, organizer, data } => {
                    assert_eq!(thread, parts["thread"].as_str().unwrap(), "{id}");
                    assert_eq!(tenant, parts["tenant"].as_str().unwrap(), "{id}");
                    assert_eq!(organizer, parts["organizer"].as_str().unwrap(), "{id}");
                    assert!(data.is_none(), "{id}");
                }
            }
        }
        assert_eq!(accepted, 36);
    }

    #[test]
    fn a_meeting_of_a_channel_is_subscribed_by_its_post() {
        let context = "%7b%22Tid%22%3a%2200000000-0000-4000-8000-000000000001%22%2c%22Oid%22%3a%2200000000-0000-4000-8000-000000000002%22%7d";
        let t = parse_link(&format!("https://teams.microsoft.com/l/meetup-join/19%3aabc%40thread.tacv2/1700000000000?context={context}")).unwrap();
        assert!(t.validate());
        let body = subscribe_body(&me(), ROSTER_LINK, &conversation_links(), &t);
        assert_eq!(body["groupChat"], json!({ "threadId": "19:abc@thread.tacv2", "messageId": "1700000000000" }));
    }

    #[test]
    fn a_meeting_thread_is_told_from_a_group_a_one_to_one_and_the_notes() {
        for yes in ["19:meeting_ZmljdGl0aW91cw@thread.v2", "19:meeting_a-b_C9@thread.skype", "19:meeting_x@thread.v2"] {
            assert!(is_meeting_thread(yes), "{yes}");
        }
        for no in [
            "",
            "19:aaaaaaaaaaaaaaaa@thread.v2",
            "19:abc_def@unq.gbl.spaces",
            "48:notes",
            "19:meeting_@thread.v2",
            "19:meeting_x@thread.v3",
            "19:meeting_x@thread.tacv2",
            "19:abc@thread.tacv2;messageid=1700000000000",
            "19:meeting_x@thread.v2\n",
            "19:meeting_x y@thread.v2",
            "19:meeting_é@thread.v2",
            "19:meeting_x@thread.v2@thread.v2",
            "0:19:meeting_x@thread.v2",
            "19:Meeting_x@thread.v2",
        ] {
            assert!(!is_meeting_thread(no), "{no:?}");
        }
    }

    fn state(status: &str, expiration: Option<Value>) -> Value {
        let mut s = json!({ "status": status });
        if let Some(e) = expiration {
            s["expiration"] = e;
        }
        s
    }

    fn with_state(s: Value) -> Value {
        json!({ "awareness_conversationLiveState": s })
    }

    #[test]
    fn a_live_state_is_active_and_unexpired_an_absent_expiration_is_live_and_a_malformed_one_is_not() {
        let live = |s: Value| is_live(&with_state(s), NOW);
        assert!(live(state("Active", None)));
        assert!(live(state("Active", Some(json!(null)))));
        assert!(live(state("Active", Some(json!(NOW + 60)))));
        assert!(live(state("Active", Some(json!((NOW + 60) * 1000)))));
        assert!(live(state("Active", Some(json!((NOW + 60).to_string())))));
        assert!(live(state("Active", Some(json!(((NOW + 60) * 1000).to_string())))));
        assert!(!live(state("Active", Some(json!(NOW - 60)))));
        assert!(!live(state("Active", Some(json!((NOW - 60) * 1000)))));
        assert!(!live(state("Active", Some(json!(NOW)))));
        assert!(!live(state("Active", Some(json!("soon")))));
        assert!(!live(state("Active", Some(json!("")))));
        assert!(!live(state("Active", Some(json!(true)))));
        assert!(!live(state("Active", Some(json!({ "at": NOW + 60 })))));
        assert!(!live(state("Active", Some(json!([NOW + 60])))));
        assert!(!live(state("Ended", None)));
        assert!(!live(state("active", None)));
        assert!(!live(json!({})));
        assert!(!live(json!({ "expiration": NOW + 60 })));
        // a string holding the state
        assert!(live(json!(state("Active", Some(json!(NOW + 60))).to_string())));
        assert!(!live(json!("not json")));
        assert!(!live(json!("[]")));
        assert!(!live(json!(state("Ended", None).to_string())));
        // the key is a prefix
        assert!(is_live(&json!({ "awareness_conversationLiveState:19:meeting_x": state("Active", None) }), NOW));
        assert!(!is_live(&json!({ "conversationLiveState": state("Active", None) }), NOW));
        assert!(!is_live(&json!({ "xawareness_conversationLiveState": state("Active", None) }), NOW));
        // a second state counts
        let two = json!({ "awareness_conversationLiveState": state("Ended", None), "awareness_conversationLiveState2": state("Active", None) });
        assert!(is_live(&two, NOW));
        let both_over = json!({
            "awareness_conversationLiveState": state("Ended", None),
            "awareness_conversationLiveState2": state("Active", Some(json!(NOW - 1))),
        });
        assert!(!is_live(&both_over, NOW));
        // the search stops at depth 6
        let nested = |levels: usize| {
            let mut v = with_state(state("Active", None));
            for _ in 0..levels {
                v = json!({ "properties": v });
            }
            v
        };
        assert!(is_live(&nested(6), NOW));
        assert!(!is_live(&nested(7), NOW));
        assert!(!is_live(&json!(null), NOW));
        assert!(!is_live(&json!([with_state(state("Active", None))]), NOW));
    }

    fn live_properties(info: Value) -> Value {
        let mut p = with_state(state("Active", Some(json!(NOW + 600))));
        p["meetingInfo"] = info;
        p
    }

    #[test]
    fn a_live_meeting_gives_a_target_only_with_the_thread_the_tenant_and_the_organizer() {
        let full = json!({ "tenantId": TENANT, "organizerId": ORGANIZER, "meetingCode": "123456789012", "passcode": "abc123" });
        let t = live_target(THREAD, &live_properties(full), NOW).unwrap();
        assert_eq!(t, ids(Some(json!({ "meetingCode": "123456789012", "passcode": "abc123" }))));
        assert_eq!(t.kind(), "ids");
        assert!(t.validate());
        let dump = format!("{t:?} {:?}", live_target(THREAD, &live_properties(json!({ "tenantId": TENANT, "organizerId": ORGANIZER })), NOW));
        for secret in [THREAD, TENANT, ORGANIZER, "123456789012", "abc123"] {
            assert!(!dump.contains(secret), "{secret}");
        }
        // no code and no passcode: no data
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": TENANT, "organizerId": ORGANIZER })), NOW), Some(ids(None)));
        // each missing piece
        assert_eq!(live_target(THREAD, &live_properties(json!({ "organizerId": ORGANIZER })), NOW), None);
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": TENANT })), NOW), None);
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": "", "organizerId": ORGANIZER })), NOW), None);
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": 1, "organizerId": ORGANIZER })), NOW), None);
        assert_eq!(live_target(THREAD, &with_state(state("Active", None)), NOW), None);
        // ids that are not GUIDs: the worker would refuse them, so no target
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": "tenant-1", "organizerId": ORGANIZER })), NOW), None);
        assert_eq!(live_target(THREAD, &live_properties(json!({ "tenantId": TENANT, "organizerId": "organizer-1" })), NOW), None);
        // the meeting property fills in what meetingInfo does not hold, as an object or as a string
        let mut p = live_properties(json!({ "tenantId": TENANT }));
        p["meeting"] = json!({ "tenantId": "other", "organizerId": ORGANIZER });
        assert_eq!(live_target(THREAD, &p, NOW), Some(ids(None)));
        let mut p = with_state(state("Active", None));
        p["meeting"] = json!(json!({ "tenantId": TENANT, "organizerId": ORGANIZER }).to_string());
        assert_eq!(live_target(THREAD, &p, NOW), Some(ids(None)));
        // not a meeting thread, not live
        let info = json!({ "tenantId": TENANT, "organizerId": ORGANIZER });
        assert_eq!(live_target("19:abc@thread.v2", &live_properties(info.clone()), NOW), None);
        assert_eq!(live_target("48:notes", &live_properties(info.clone()), NOW), None);
        let mut ended = live_properties(info);
        ended["awareness_conversationLiveState"] = state("Ended", None);
        assert_eq!(live_target(THREAD, &ended, NOW), None);
    }

    fn me() -> Value {
        json!({ "id": "8:orgid:synthetic-sam", "displayName": "Sam Self" })
    }

    fn conversation_links() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("conversationEnd".into(), json!("https://callback.invalid/tag/conversation/conversationEnd/"));
        m.insert("conversationUpdate".into(), json!("https://callback.invalid/tag/conversation/conversationUpdate/"));
        m
    }

    const ROSTER_LINK: &str = "https://callback.invalid/tag/conversation/rosterUpdate/";

    fn endpoint_state() -> Value {
        json!({
            "endpointStateSequenceNumber": 2,
            "endpointProperties": { "additionalEndpointProperties": { "infoShownInReportMode": "FullInformation" } },
        })
    }

    #[test]
    fn the_resolve_body_is_a_roster_only_request_by_code_with_its_endpoint_state() {
        let links = conversation_links();
        let body = resolve_body(&me(), ROSTER_LINK, &links, &code("123456789012", Some("abc123")));
        assert_eq!(body["meetingData"], json!({ "meetingCode": "123456789012", "passcode": "abc123" }));
        assert!(body["groupChat"].is_null());
        assert!(body["meetingInfo"].is_null());
        assert_eq!(body["shouldResurrect"], "resurrect");
        assert_eq!(body["conversationRequest"]["roster"], json!({ "type": "Delta", "rosterUpdate": ROSTER_LINK }));
        assert_eq!(body["conversationRequest"]["links"], Value::Object(links.clone()));
        assert_eq!(body["participants"]["from"], me());
        assert_eq!(body["participants"]["to"], json!([]));
        assert_eq!(body["endpointState"], endpoint_state());
        assert!(body.get("callInvitation").is_none());
        // no passcode, no key
        let body = resolve_body(&me(), ROSTER_LINK, &links, &code("123456789", None));
        assert_eq!(body["meetingData"], json!({ "meetingCode": "123456789" }));
        // a target that is not a code gives no body
        assert!(resolve_body(&me(), ROSTER_LINK, &links, &ids(None)).is_null());
    }

    #[test]
    fn the_subscribe_body_of_a_known_target_names_the_thread_the_meeting_info_and_the_endpoint_state() {
        let links = conversation_links();
        let body = subscribe_body(&me(), ROSTER_LINK, &links, &ids(Some(json!({ "meetingCode": "123456789012", "passcode": "abc123" }))));
        assert_eq!(body["groupChat"], json!({ "threadId": THREAD, "messageId": "0" }));
        assert_eq!(body["meetingInfo"], json!({ "organizerId": ORGANIZER, "tenantId": TENANT }));
        assert_eq!(body["conversationRequest"]["roster"]["rosterUpdate"], ROSTER_LINK);
        assert_eq!(body["conversationRequest"]["links"], Value::Object(links.clone()));
        assert_eq!(body["participants"]["from"], me());
        assert_eq!(body["endpointState"], endpoint_state());
        let text = body.to_string();
        assert!(!text.contains("meetingPreferences") && !text.contains("callInvitation"));
        assert!(!text.contains("123456789012") && !text.contains("abc123"));
        let by_code = code("123456789012", None);
        assert_eq!(subscribe_body(&me(), ROSTER_LINK, &links, &by_code), resolve_body(&me(), ROSTER_LINK, &links, &by_code));
    }

    #[test]
    fn the_resolved_target_needs_the_thread_the_tenant_and_the_organizer() {
        let target = code("123456789012", Some("abc123"));
        let answer = json!({
            "activeModalities": { "groupChat": { "threadId": THREAD } },
            "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER },
        });
        let r = resolved_of(&answer, &target).unwrap();
        assert_eq!((r.thread.as_deref(), r.tenant.as_str(), r.organizer.as_str()), (Some(THREAD), TENANT, ORGANIZER));
        assert_eq!(r.data, json!({ "meetingCode": "123456789012", "passcode": "abc123" }));
        assert_eq!(format!("{r:?}"), "Resolved");
        // the tenant at the top level
        let top = json!({ "activeModalities": { "groupChat": { "threadId": THREAD } }, "tenantId": TENANT, "meetingInfo": { "organizerId": ORGANIZER } });
        assert_eq!(resolved_of(&top, &target).unwrap().tenant, TENANT);
        // an empty tenant in meetingInfo falls back on the top level one
        let empty = json!({
            "activeModalities": { "groupChat": { "threadId": THREAD } },
            "tenantId": TENANT,
            "meetingInfo": { "tenantId": "", "organizerId": ORGANIZER },
        });
        assert_eq!(resolved_of(&empty, &target).unwrap().tenant, TENANT);
        // a thread that is not a meeting's, or none, as before a lobby: the code is what is left
        let group = json!({
            "activeModalities": { "groupChat": { "threadId": "19:abc@thread.v2" } },
            "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER },
        });
        assert!(resolved_of(&group, &target).unwrap().thread.is_none());
        let no_thread = json!({ "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER } });
        assert!(resolved_of(&no_thread, &target).unwrap().thread.is_none());
        // each missing piece
        let no_tenant = json!({ "activeModalities": { "groupChat": { "threadId": THREAD } }, "meetingInfo": { "organizerId": ORGANIZER } });
        assert!(resolved_of(&no_tenant, &target).is_none());
        let no_organizer = json!({ "activeModalities": { "groupChat": { "threadId": THREAD } }, "meetingInfo": { "tenantId": TENANT } });
        assert!(resolved_of(&no_organizer, &target).is_none());
        assert!(resolved_of(&Value::Null, &target).is_none());
        // a target that holds its ids needs nothing from the answer
        let known = resolved_of(&Value::Null, &ids(Some(json!({ "meetingCode": "1" })))).unwrap();
        assert_eq!((known.thread.as_deref(), known.tenant.as_str(), known.organizer.as_str()), (Some(THREAD), TENANT, ORGANIZER));
        assert_eq!(known.data, json!({ "meetingCode": "1" }));
        assert!(resolved_of(&Value::Null, &ids(None)).unwrap().data.is_null());
    }

    #[test]
    fn a_roster_adds_updates_removes_and_ignores_what_is_older() {
        // R1: removal at version 12, a stale update at 11, an update at the removal version 12, a re-add at 13 (A1)
        play("R1");
        // R5: a null participant, a missing version, a body with no state (A5)
        play("R5");
    }

    #[test]
    fn people_in_the_lobby_are_marked_and_admission_clears_the_mark() {
        // R3, steps 1 to 4: a person in the lobby only is not muted, a server mute counts as muted (A4)
        let mut r = play("R3");
        let own = roster_case("R3")["own"].as_str().unwrap().to_string();
        let cara = |r: &Roster| r.view(&own).list.into_iter().find(|p| p.name == "Cara Example").unwrap();
        assert_eq!(cara(&r), Person { name: "Cara Example".into(), muted: false, lobby: true });
        assert_eq!(r.view(&own).waiting, 1);
        // admitted: the lobby mark goes, the count and the waiting follow
        let before = r.view(&own).count;
        let admitted = delta(8, &[("8:orgid:synthetic-cara", member("Cara Example", 8))]);
        assert!(r.apply(&admitted));
        assert_eq!(cara(&r), Person { name: "Cara Example".into(), muted: false, lobby: false });
        let after = r.view(&own);
        assert_eq!((after.count, after.waiting), (before + 1, 1));
        assert_eq!(after.list.iter().filter(|p| p.lobby).count(), 0);
        // the service count follows in its own delta
        assert!(r.apply(&json!({ "participantCounts": { "lobbyParticipants": 0 } })));
        assert_eq!(r.view(&own).waiting, 0);
        // this client in the lobby, then admitted
        let mut r = Roster::default();
        r.apply(&delta(1, &[(OWN, waiting("Sam Self", 1))]));
        assert_eq!(r.own_lobby(OWN), Some(true));
        assert_eq!((r.view(OWN).count, r.view(OWN).waiting), (0, 1));
        r.apply(&delta(2, &[(OWN, muted("Sam Self", 2))]));
        assert_eq!(r.own_lobby(OWN), Some(false));
        assert_eq!((r.view(OWN).count, r.view(OWN).waiting), (1, 0));
        assert_eq!(r.own_lobby("8:orgid:synthetic-nobody"), None);
        assert_eq!(r.own_lobby(""), None);
        // this client listed with neither a call nor a lobby endpoint is not admitted and not counted
        let mut r = Roster::default();
        r.apply(&delta(1, &[(OWN, json!({ "version": 1, "state": "active", "endpoints": {} }))]));
        assert_eq!(r.own_lobby(OWN), None);
        assert_eq!(r.view(OWN).count, 0);
    }

    #[test]
    fn the_view_leaves_this_client_and_bots_out_cuts_names_and_caps_the_list() {
        // R3 step 1: this client and the bot are not in the list, the bot is not in the count (A3)
        let own = roster_case("R3")["own"].as_str().unwrap().to_string();
        let mut r = Roster::default();
        let first = steps(&roster_case("R3")).remove(0);
        run(&mut r, &first);
        let view = r.view(&own);
        assert!(view.list.iter().all(|p| p.name != "Sam Self" && p.name != "Recorder Bot"));
        assert_eq!(view.count, 3);
        play("R3");
        // R4: this client counts once it is in, waiting is the larger value (A2)
        play("R4");
        // the meeting before the lobby, in first-seen order inside each group
        let mut r = Roster::default();
        r.apply(&delta(
            5,
            &[
                ("8:orgid:synthetic-a", waiting("A", 5)),
                ("8:orgid:synthetic-b", member("B", 5)),
                ("8:orgid:synthetic-c", waiting("C", 5)),
                ("8:orgid:synthetic-d", member("D", 5)),
            ],
        ));
        let names = |r: &Roster| r.view(OWN).list.into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(names(&r), ["B", "D", "A", "C"]);
        // an update does not move a person (A12)
        r.apply(&delta(6, &[("8:orgid:synthetic-b", muted("B", 6))]));
        assert_eq!(names(&r), ["B", "D", "A", "C"]);
        assert!(r.view(OWN).list[0].muted);
        // names are cut, the list is capped, the count is not
        let mut r = Roster::default();
        let long = "n".repeat(NAME_MAX + 40);
        let many: Vec<(String, Value)> = (0..PEOPLE_MAX + 10).map(|i| (format!("8:orgid:synthetic-p{i:03}"), member(&long, 3))).collect();
        let entries: Vec<(&str, Value)> = many.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        r.apply(&delta(3, &entries));
        let view = r.view(OWN);
        assert_eq!(view.list.len(), PEOPLE_MAX);
        assert_eq!(view.count as usize, PEOPLE_MAX + 10);
        assert!(view.list.iter().all(|p| p.name.chars().count() == NAME_MAX));
        // a name of multibyte characters is cut on a character
        let mut r = Roster::default();
        r.apply(&delta(1, &[("8:orgid:synthetic-m", member(&"é".repeat(NAME_MAX + 5), 1))]));
        assert_eq!(r.view(OWN).list[0].name, "é".repeat(NAME_MAX));
        // a person with no name
        let mut r = Roster::default();
        r.apply(&delta(1, &[("8:orgid:synthetic-x", json!({ "version": 1, "state": "active" }))]));
        assert_eq!(r.view(OWN).list.len(), 1);
    }

    #[test]
    fn a_snapshot_drops_whoever_it_does_not_list_and_keeps_what_is_newer() {
        // R2: a delta at or below the snapshot floor for someone unlisted is ignored, a newer one is added (A6)
        play("R2");
        // a snapshot older than a member's version leaves that member as it is
        let mut r = Roster::default();
        r.apply(&delta(9, &[("8:orgid:synthetic-a", member("A new", 9))]));
        r.apply_snapshot(&delta(5, &[("8:orgid:synthetic-a", member("A old", 4))]));
        assert_eq!(r.view(OWN).list[0].name, "A new");
        // a member whose version equals the sequence of a snapshot that does not list them is dropped
        let mut r = Roster::default();
        r.apply(&delta(5, &[("8:orgid:synthetic-a", member("A", 5))]));
        assert!(r.apply_snapshot(&delta(5, &[])));
        assert!(r.view(OWN).list.is_empty());
        // a snapshot with no sequence removes nobody and sets no floor
        let mut r = Roster::default();
        r.apply(&delta(2, &[("8:orgid:synthetic-a", member("A", 2))]));
        r.apply_snapshot(&json!({ "participants": {} }));
        assert_eq!(r.view(OWN).list.len(), 1);
        assert!(r.apply(&delta(3, &[("8:orgid:synthetic-b", member("B", 1))])));
    }

    #[test]
    fn the_end_words_follow_the_reference_order() {
        use End::*;
        // 1: the room closed comes before everything
        for (code, sub, lobby) in [(0, 4097, true), (0, 4097, false), (0, 5030, true), (603, 5030, true), (410, 4097, false), (5, 5030, false)] {
            assert_eq!(end_of(code, sub, lobby), Ended, "{code} {sub} {lobby}");
        }
        // 2 and 3: removal only with code 0, denial when in the lobby
        assert_eq!(end_of(0, 5000, true), Denied);
        assert_eq!(end_of(0, 5300, true), Denied);
        assert_eq!(end_of(0, 5000, false), Removed);
        assert_eq!(end_of(0, 5300, false), Removed);
        assert_eq!(end_of(1, 5000, false), Error);
        assert_eq!(end_of(487, 5000, false), Ended);
        // 4: code 0
        assert_eq!(end_of(0, 0, false), Ended);
        assert_eq!(end_of(0, 0, true), Ended);
        assert_eq!(end_of(0, 1234, true), Ended);
        assert_eq!(end_of(0, 10603, true), Ended);
        // 5: 603 or 10603 in the lobby
        assert_eq!(end_of(603, 0, true), Denied);
        assert_eq!(end_of(1, 10603, true), Denied);
        // 6 and 7
        assert_eq!(end_of(410, 0, false), Media);
        assert_eq!(end_of(410, 0, true), Media);
        assert_eq!(end_of(487, 0, false), Ended);
        assert_eq!(end_of(487, 0, true), Ended);
        // 8: anything else, and 603 or 10603 outside the lobby
        assert_eq!(end_of(603, 0, false), Error);
        assert_eq!(end_of(1, 10603, false), Error);
        assert_eq!(end_of(500, 0, true), Error);
        assert_eq!(end_of(-1, -1, false), Error);
        // the words
        let all = [Left, Cancelled, Ended, Removed, Denied, NotFound, Mismatch, Refused, Media, Timeout, Error];
        let words: Vec<&str> = all.iter().map(|e| e.word()).collect();
        assert_eq!(words, END_WORDS);
        assert_eq!(END_WORDS.join(","), "left,cancelled,ended,removed,denied,not-found,mismatch,refused,media,timeout,error");
    }

    #[test]
    fn the_codes_of_an_end_the_lobby_of_an_acceptance_and_the_keepalive_interval_are_read_from_their_bodies() {
        let bodies = roster_file()["bodies"].clone();
        let lobby = &bodies["acceptance_lobby"];
        assert!(is_lobby_acceptance(lobby));
        assert_eq!(acceptance_keepalive(lobby), Some(2700));
        assert_eq!(lobby["callAcceptance"]["mediaContent"]["blob"], "v=0 synthetic lobby answer");
        let inside = &bodies["acceptance_in_meeting"];
        assert!(!is_lobby_acceptance(inside));
        assert_eq!(acceptance_keepalive(inside), None);
        assert_eq!(acceptance_keepalive(inside).unwrap_or(KEEPALIVE_DEFAULT_S), 2700);
        assert_eq!(inside["callAcceptance"]["mediaContent"]["blob"], "v=0 synthetic answer");
        // only a non-negative integer is an interval (A13)
        for v in [json!(null), json!(-1), json!("2700"), json!(27.5), json!(true), json!([])] {
            assert_eq!(acceptance_keepalive(&json!({ "callAcceptance": { "callKeepAliveInterval": v } })), None, "{v}");
        }
        assert_eq!(acceptance_keepalive(&json!({ "callAcceptance": { "callKeepAliveInterval": 0 } })), Some(0));
        assert_eq!(acceptance_keepalive(&json!({ "callAcceptance": { "callKeepAliveInterval": 600 } })), Some(600));
        assert!(!is_lobby_acceptance(&json!({ "callAcceptance": { "controllerName": "Lobby" } })));
        assert!(!is_lobby_acceptance(&json!({ "controllerName": "lobby" })));
        // the end
        let end = &bodies["end"];
        assert_eq!(end_info(end), (0, 5000));
        assert_eq!(end_of(end_info(end).0, end_info(end).1, true), End::Denied);
        assert_eq!(end_of(end_info(end).0, end_info(end).1, false), End::Removed);
        assert_eq!(end_info(&json!({ "callEnd": { "code": 603 } })), (603, 0));
        assert_eq!(end_info(&json!({ "callEnd": { "code": "603", "subCode": 1.5 } })), (0, 0));
        assert_eq!(end_info(&json!({})), (0, 0));
        assert_eq!(end_of(end_info(&json!({ "conversationEnd": {} })).0, 0, false), End::Ended);
    }

    #[test]
    fn an_observation_note_holds_no_identifier_and_is_fresh_for_two_minutes() {
        let empty = MeetingNote { ts: 0.0, live: false, ok: false, obs: String::new() };
        let broken = [
            None,
            Some(""),
            Some("not json"),
            Some("[]"),
            Some("null"),
            Some("{}"),
            Some(r#"{"ts":"1","live":1,"ok":"yes","obs":5}"#),
            Some(r#"{"ts":null,"live":null,"ok":[],"obs":{}}"#),
        ];
        for raw in broken {
            assert_eq!(MeetingNote::parse(raw), empty, "{raw:?}");
        }
        let n = MeetingNote::parse(Some(r#"{"ts":1700000000,"live":true,"ok":true,"obs":"0123456789abcdef"}"#));
        assert_eq!(n, MeetingNote { ts: 1_700_000_000.0, live: true, ok: true, obs: "0123456789abcdef".into() });
        // per field fallback
        let n = MeetingNote::parse(Some(r#"{"ts":1700000000,"live":"x","ok":true}"#));
        assert_eq!((n.ts, n.live, n.ok, n.obs.as_str()), (1_700_000_000.0, false, true, ""));
        // fresh for two minutes, due after thirty seconds
        let t = 1_700_000_000.0;
        let n = MeetingNote { ts: t, live: true, ok: true, obs: "0123456789abcdef".into() };
        assert!(n.fresh(t) && n.fresh(t + 120.0) && !n.fresh(t + 120.5));
        assert!(!n.due(t) && !n.due(t + 30.0) && n.due(t + 30.5));
        assert!(!empty.fresh(t) && empty.due(t));
        // what the phone gets: Unix seconds as a number, all empty when stale or never written
        assert_eq!(n.public(t + 5.0), json!({ "live": true, "ok": true, "ts": 1_700_000_000, "obs": "0123456789abcdef" }));
        assert!(n.public(t + 5.0)["ts"].is_u64() || n.public(t + 5.0)["ts"].is_i64());
        assert_eq!(n.public(t + 121.0), json!({ "live": false, "ok": false, "ts": 0, "obs": "" }));
        assert_eq!(empty.public(t), json!({ "live": false, "ok": false, "ts": 0, "obs": "" }));
        // the row holds the four fields and no identifier of the meeting
        let row = n.row();
        assert_eq!(row.as_object().unwrap().keys().collect::<Vec<_>>(), ["ts", "live", "ok", "obs"]);
        assert_eq!(MeetingNote::parse(Some(&row.to_string())), n);
        let text = format!("{row}{}", n.public(t));
        for secret in [THREAD, TENANT, ORGANIZER, "123456789012", "abc123"] {
            assert!(!text.contains(secret), "{secret}");
        }
        // the keys of the state
        assert_eq!(crate::state::meeting_key("Weekly sync"), "meeting:Weekly sync");
        assert_eq!(crate::state::key::MEETING_END, "meeting_end");
        assert_eq!(crate::state::key::CALL_JOIN, "call_join");
    }

    #[test]
    fn a_target_never_prints_its_secrets() {
        let secrets = ["123456789012", "abc123", THREAD, TENANT, ORGANIZER, "meetingCode"];
        let targets = [code("123456789012", Some("abc123")), ids(Some(json!({ "meetingCode": "123456789012", "passcode": "abc123" })))];
        for t in &targets {
            let dumps = [format!("{t:?}"), format!("{t:#?}"), format!("{:?}", Some(t)), format!("{:?}", Some(t.clone())), format!("{:?}", vec![t])];
            for d in dumps {
                for s in secrets {
                    assert!(!d.contains(s), "{d} holds {s}");
                }
            }
        }
        assert_eq!(format!("{:?}", targets[0]), "Target(code)");
        assert_eq!(format!("{:?}", targets[1]), "Target(ids)");
        // what a target produces holds the secrets only where they belong, and a resolved one prints none
        let answer = json!({ "activeModalities": { "groupChat": { "threadId": THREAD } }, "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER } });
        let r = resolved_of(&answer, &targets[0]);
        let shown = format!("{r:?} {:?}", resolved_of(&Value::Null, &targets[1]));
        for s in secrets {
            assert!(!shown.contains(s), "{shown} holds {s}");
        }
    }

    /// Values nested `levels` deep under each key a reader looks at, and in arrays.
    fn deep(levels: usize) -> Vec<Value> {
        let keys = ["awareness_conversationLiveState", "participants", "callEnd", "callAcceptance", "meetingInfo"];
        let mut nested: Vec<Value> = keys.iter().map(|_| json!(null)).collect();
        let mut array = json!(null);
        for _ in 0..levels {
            for (v, k) in nested.iter_mut().zip(keys) {
                *v = json!({ (k): v.clone() });
            }
            array = json!([array]);
        }
        nested.push(array);
        nested
    }

    #[test]
    fn every_function_is_total() {
        let long = "a".repeat(5000);
        let texts = [
            "",
            " ",
            "\0",
            "\u{b}",
            "%",
            "%zz",
            "https://",
            "https://teams.microsoft.com",
            "https://teams.microsoft.com/meet/",
            "https://teams.microsoft.com/l/meetup-join//",
            "https://teams.microsoft.com/l/meetup-join/%/%?context=%",
            "https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/1?context=%e9",
            "https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/1?context=",
            "https://teams.microsoft.com/meet/123456789012?p",
            "https://teams.microsoft.com/meet/１２３４５６７８９",
            "\u{feff}https://teams.microsoft.com/meet/123456789012",
            "é",
            "😀",
            long.as_str(),
            "19:meeting_@thread.v2",
        ];
        let long_link = format!("https://teams.microsoft.com/meet/123456789012?x={long}");
        let odd = Target::Ids { thread: String::new(), tenant: "\0".into(), organizer: "é".into(), data: Some(json!(1)) };
        let mut targets = vec![code("", None), code(&long, Some(long.as_str())), code("12", Some("")), ids(None), odd];
        for t in texts.iter().copied().chain([long_link.as_str()]) {
            let parsed = parse_link(t);
            if let Some(p) = &parsed {
                assert!(p.validate());
            }
            targets.extend(parsed);
            is_meeting_thread(t);
            live_target(t, &json!({}), 0);
            MeetingNote::parse(Some(t));
        }
        let mut values = vec![
            json!(null),
            json!(true),
            json!(-1),
            json!(1.5e300),
            json!(u64::MAX),
            json!(""),
            json!("x"),
            json!([]),
            json!({}),
            json!([null]),
            json!({ "participants": [] }),
            json!({ "participants": { "a": 1, "b": [], "c": "x" }, "sequenceNumber": "7" }),
        ];
        values.extend(texts.iter().map(|t| json!(t)));
        values.extend(deep(200));
        values.extend(deep(3));
        let links = Map::new();
        let mut roster = Roster::default();
        for v in &values {
            is_live(v, i64::MIN);
            is_live(v, i64::MAX);
            live_target(THREAD, v, 0);
            for t in &targets {
                t.validate();
                t.kind();
                resolve_body(v, "", &links, t);
                subscribe_body(v, &long, &links, t);
                resolved_of(v, t);
            }
            is_lobby_acceptance(v);
            end_info(v);
            acceptance_keepalive(v);
            roster.apply(v);
            roster.apply_snapshot(v);
            roster.view("");
            roster.view(OWN);
            roster.own_lobby(&long);
            let note = MeetingNote { ts: f64::MAX, live: true, ok: true, obs: v.to_string() };
            note.fresh(f64::NAN);
            note.due(f64::INFINITY);
            note.public(f64::MIN);
            note.row();
        }
        for (code, sub) in [(i64::MIN, i64::MAX), (i64::MAX, i64::MIN), (0, 0)] {
            end_of(code, sub, true).word();
            end_of(code, sub, false).word();
        }
        assert!(parse_link(&long).is_none());
        assert!(!is_meeting_thread(&long));
        assert!(live_target(&long, &json!({}), 0).is_none());
    }
}
