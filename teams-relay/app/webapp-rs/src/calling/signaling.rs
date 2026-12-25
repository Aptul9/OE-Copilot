//! The signaling of a Teams call as the Teams web client does it (calling-pluginless.js, traced 2026-11-15): the
//! endpoint registered on Trouter, the relay of the tenant (ECS MDN_TRAP and its token service), a call created on the
//! conversation service with the offer, the call controller's callbacks on Trouter (progress, acceptance with the
//! answer, end), mute through updateEndpointState, hang-up through leave.

use super::meeting::{Resolved, Target, resolve_body, resolved_of, subscribe_body};
use super::trouter::{Link, Request, Timing, Trouter, registration};
use super::{Fail, R};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The client the calls say they come from (x-microsoft-skype-client of Teams web, the pinned calling build).
pub const CLIENT: &str = "SkypeSpaces/1415/26.1.0.0/os=windows; osVer=10; deviceType=computer; browser=chrome; browserVer=132.0.0.0/TsCallingVersion=2026.40.01.8/Ovb=1d7b6785828ef72ea1ae3da94082435119a87860";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36";
/// Microsoft's Teams test-call service (config-prod teamsEchoBotMri): records what it hears, then plays it back
pub const ECHO_BOT: &str = "28:cf28171e-fcfd-47e4-a1d6-79460b0b3ca0";

pub fn uuid() -> String {
    crate::agent::random_uuid()
}

fn hex8() -> String {
    uuid().replace('-', "")[..8].to_string()
}

fn other(e: impl std::fmt::Display) -> Fail {
    Fail::Other(e.to_string())
}

/// Whether a link the service handed over may be posted to: https; the tests of this module also reach their own
/// services on 127.0.0.1.
pub fn link_ok(url: &str) -> bool {
    let loopback = |rest: &str| rest.split(['/', '?', '#']).next().is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    url.starts_with("https://") || (cfg!(test) && url.strip_prefix("http://127.0.0.1:").is_some_and(loopback))
}

/// The segment after `callAgent/<agent>/` of a callback path: the tag of the link this client minted.
pub fn callback_tag(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let mut segments = path.split('/').skip_while(|s| *s != "callAgent").skip(1);
    let (agent, tag) = (segments.next()?, segments.next()?);
    (!agent.is_empty() && !tag.is_empty()).then(|| tag.to_string())
}

/// The scope and event of a callback path, the two segments after its tag: some paths go on with an id, which stays out.
pub fn callback_kind(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let mut segments = path.split('/').skip_while(|s| *s != "callAgent").skip(3);
    let (scope, event) = (segments.next()?, segments.next()?);
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic());
    (word(scope) && word(event)).then(|| format!("{scope}/{event}"))
}

/// The account a worker calls as: the Skype token and the service addresses of the discovery (authz of Teams).
#[derive(Clone, Debug)]
pub struct Account {
    pub token: String,
    pub oid: String,
    pub name: String,
    pub tenant: String,
    pub region: String,
    pub partition: String,
    pub gtms: Map<String, Value>,
}

impl Account {
    pub fn of(discovery: &Value, name: &str) -> R<Account> {
        let token = discovery["tokens"]["skypeToken"].as_str().filter(|t| t.len() > 100).ok_or_else(|| other("no Skype token"))?.to_string();
        let claims = crate::agent::claims(&token);
        let c = |k: &str| claims.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let oid = if c("oid").is_empty() { c("skypeid").rsplit(':').next().unwrap_or("").to_string() } else { c("oid") };
        let s = |k: &str| discovery[k].as_str().unwrap_or("").to_string();
        Ok(Account {
            token,
            oid,
            name: name.into(),
            tenant: c("tid"),
            region: s("region"),
            partition: s("partition"),
            gtms: discovery["regionGtms"].as_object().cloned().unwrap_or_default(),
        })
    }

    pub fn gtms(&self, key: &str) -> R<String> {
        self.gtms
            .get(key)
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("https://"))
            .map(String::from)
            .ok_or_else(|| other(format!("no {key} in the discovery")))
    }

    pub fn mri(&self) -> String {
        format!("8:orgid:{}", self.oid)
    }
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("HTTP client")
}

async fn body_of(r: reqwest::Response) -> (u16, String) {
    let status = r.status().as_u16();
    (status, r.text().await.unwrap_or_default())
}

/// The TURN relay of the tenant and its credentials: fqdn, UDP port, TCP port, username, password; `udp_host`, the
/// relay server that allocates over UDP (the gateway at `fqdn` sends every Allocate on to one, see `allocating`).
#[derive(Clone)]
pub struct Relay {
    pub fqdn: String,
    pub udp_host: String,
    pub udp: u16,
    pub tcp: u16,
    pub username: String,
    pub credential: String,
}

/// The relay server that takes an Allocate sent to `fqdn`:`port`. The Teams gateway answers every Allocate with 300
/// Try Alternate and the server to use (ALTERNATE-SERVER); libwebrtc follows it, the TURN client of webrtc-rs does not
/// and gathers no relay candidate (oe-vm, 2026-11-15). Without one the calls of Teams desktop and mobile, whose relays
/// forward only from the addresses they were told, connect no media. None: no redirect, or the gateway did not answer.
pub async fn allocating(fqdn: &str, port: u16) -> Option<std::net::SocketAddr> {
    use webrtc::stun::addr::AlternateServer;
    use webrtc::stun::agent::TransactionId;
    use webrtc::stun::attributes::ATTR_ALTERNATE_SERVER;
    use webrtc::stun::error_code::{CODE_TRY_ALTERNATE, ErrorCodeAttribute};
    use webrtc::stun::message::{CLASS_REQUEST, Getter, METHOD_ALLOCATE, Message, MessageType};
    use webrtc::turn::proto::PROTO_UDP;
    use webrtc::turn::proto::reqtrans::RequestedTransport;
    let mut to = tokio::net::lookup_host((fqdn, port)).await.ok()?.find(std::net::SocketAddr::is_ipv4)?;
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let mut redirected = None;
    // a redirect may lead to another one; three at most
    for _ in 0..3 {
        let mut m = Message::new();
        m.build(&[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport { protocol: PROTO_UDP }),
        ])
        .ok()?;
        let mut buf = [0u8; 1500];
        // sent again while no answer comes, as STUN retransmits over UDP: one lost datagram left a call without relay
        let mut n = None;
        for wait in [500, 1000, 2000] {
            socket.send_to(&m.raw, to).await.ok()?;
            if let Ok(Ok(len)) = tokio::time::timeout(Duration::from_millis(wait), socket.recv(&mut buf)).await {
                n = Some(len);
                break;
            }
        }
        let Some(n) = n else { return redirected };
        let mut r = Message::new();
        r.raw = buf[..n].to_vec();
        r.decode().ok()?;
        let mut code = ErrorCodeAttribute::default();
        let mut alternate = AlternateServer::default();
        // AlternateServer is MappedAddress: its get_from reads MAPPED-ADDRESS
        if code.get_from(&r).is_err() || code.code != CODE_TRY_ALTERNATE || alternate.get_from_as(&r, ATTR_ALTERNATE_SERVER).is_err() {
            return redirected;
        }
        to = std::net::SocketAddr::new(alternate.ip, alternate.port);
        redirected = Some(to);
    }
    redirected
}

/// Only the exact value `0` disables the TURN allocation probe.
pub fn probe_wanted(value: Option<&str>) -> bool {
    value != Some("0")
}

fn relay_from(fqdn: &str, alternate: Option<SocketAddr>, udp: u16, tcp: u16, username: &str, credential: &str) -> Relay {
    let (udp_host, udp) = match alternate {
        Some(a) => (a.ip().to_string(), a.port()),
        None => (fqdn.to_owned(), udp),
    };
    Relay { fqdn: fqdn.to_owned(), udp_host, udp, tcp, username: username.into(), credential: credential.into() }
}

/// The relay as Teams web finds it: the anonymous ECS settings (MDN_TRAP), then a token of its token service.
pub async fn relay(http: &reqwest::Client, a: &Account) -> R<Relay> {
    let ecs = format!(
        "https://config.teams.microsoft.com/config/v1/Skype/1415_1.0.0.0?tenantId={}&aadUserId={}&userId={}&region={}&agents=MDN_TRAP&ECSCanary=1",
        a.tenant, a.oid, a.oid, a.region
    );
    let r = http
        .get(&ecs)
        .header(
            "X-ECS-Client-Last-Telemetry-Events",
            "ecs_client_library_name=@1js/ecs-client,ecs_client_app_name=SkypeEcsConfigAdapter,ecs_client_version=1.2.0",
        )
        .send()
        .await
        .map_err(other)?;
    let (status, text) = body_of(r).await;
    if status != 200 {
        return Err(other(format!("ECS relay config {status}")));
    }
    let cfg: Value = serde_json::from_str(&text).map_err(other)?;
    let trap = &cfg["MDN_TRAP"];
    let token_url = trap["Service"]["tokenUrl"].as_str().filter(|u| u.starts_with("https://")).ok_or_else(|| other("no relay token service in ECS"))?;
    let turn = &trap["Relay"]["Turn"];
    let fqdn = turn["fqdns"][0].as_str().ok_or_else(|| other("no TURN relay in ECS"))?.to_string();
    let port = |k: &str, d: u16| turn[k].as_u64().map(|p| p as u16).unwrap_or(d);
    let r = http
        .get(token_url)
        .header("api-version", "2")
        .header("Content-Type", "application/json")
        .header("X-Skypetoken", &a.token)
        .header("X-MS-Migration", "True")
        .send()
        .await
        .map_err(other)?;
    let (status, text) = body_of(r).await;
    if status != 200 {
        return Err(other(format!("relay token {status}")));
    }
    let t: Value = serde_json::from_str(&text).map_err(other)?;
    let tok = &t["tokens"][0];
    let udp = port("udpPort", 3478);
    let alternate = if probe_wanted(std::env::var("CALLING_TURN_PROBE").ok().as_deref()) {
        allocating(&fqdn, udp).await
    } else {
        None
    };
    Ok(relay_from(
        &fqdn,
        alternate,
        udp,
        port("tcpPort", 443),
        tok["username"].as_str().unwrap_or(""),
        tok["password"].as_str().unwrap_or(""),
    ))
}

/// This client on Trouter and in the registrar: the callbacks of its calls arrive on `requests`.
pub struct Endpoint {
    pub http: reqwest::Client,
    pub account: Account,
    /// the registration on the registrar (epid of Trouter)
    pub registration: String,
    /// the endpoint of this client in its calls (endpointId of the participant)
    pub endpoint_id: String,
    /// the call agent of the callback URLs
    agent: String,
    pub trouter: Trouter,
    registrar: String,
    /// the Skype token now: a worker refreshes it while a call outlives it
    token: Arc<std::sync::RwLock<String>>,
    /// when the registrar last answered a registration, and when one was last tried
    registered: Mutex<Registered>,
    /// the links minted in a scope, by scope
    scopes: Mutex<HashMap<u64, Vec<Recorded>>>,
    next_scope: AtomicU64,
}

/// The links of one call: every link minted for it is recorded with its tag and kind, and only that scope accepts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope(u64);

/// A link minted in a scope: its tag and its kind (the last two path segments).
struct Recorded {
    tag: String,
    kind: String,
    /// minted for the resolve of a meeting code, whose callbacks belong to no call of the meeting
    resolver: bool,
}

/// Most links a scope records.
const SCOPE_MAX: usize = 256;

/// Room for one more link of `kind`: at the bound, the oldest of the same kind goes, never one of its newest two; with no
/// such link, the oldest link that is not among the newest two of its kind.
fn make_room(entries: &mut Vec<Recorded>, kind: &str) {
    if entries.len() < SCOPE_MAX {
        return;
    }
    let mut count: HashMap<&str, u8> = HashMap::new();
    let mut newest = vec![false; entries.len()];
    for (i, r) in entries.iter().enumerate().rev() {
        let n = count.entry(r.kind.as_str()).or_default();
        *n += 1;
        newest[i] = *n <= 2;
    }
    let pick = (0..entries.len()).find(|&i| !newest[i] && entries[i].kind == kind).or_else(|| (0..entries.len()).find(|&i| !newest[i])).unwrap_or(0);
    entries.remove(pick);
}

/// The registrar's side of an endpoint: `failed` while the last try did not succeed, so that it is repeated within a
/// minute whatever the age of the last success.
struct Registered {
    last_ok: Instant,
    last_try: Instant,
    failed: bool,
}

/// The registration is renewed this often (its ttl is an hour).
pub const REREGISTER_EVERY: Duration = Duration::from_secs(40 * 60);
/// A registration that did not succeed is tried again no sooner than this.
pub const REGISTER_RETRY: Duration = Duration::from_secs(60);

/// Whether the registration is to be sent again at `now`: the last success is older than 40 minutes and the last try
/// is older than a minute.
pub fn registration_due(last_ok: Instant, last_try: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_ok) > REREGISTER_EVERY && now.saturating_duration_since(last_try) > REGISTER_RETRY
}

impl Endpoint {
    /// Registers at once; the Link receiver reports the sockets that follow, and each reconnect needs `register` again.
    pub async fn start(account: Account) -> R<(Endpoint, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>)> {
        let (trouter_url, registrar) = (account.gtms("calling_trouterUrl")?, account.gtms("calling_registrarUrl")?);
        Endpoint::start_with(account, &trouter_url, registrar, Timing::default()).await
    }

    async fn start_with(
        account: Account,
        trouter_url: &str,
        registrar: String,
        timing: Timing,
    ) -> R<(Endpoint, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>)> {
        let http = http();
        let registration = uuid();
        let token = Arc::new(std::sync::RwLock::new(account.token.clone()));
        let (trouter, requests, links) = Trouter::start(trouter_url, &registration, token.clone(), timing).await?;
        let now = Instant::now();
        let registered = Mutex::new(Registered { last_ok: now, last_try: now, failed: true });
        let e = Endpoint {
            http,
            account,
            registration,
            endpoint_id: uuid(),
            agent: uuid(),
            trouter,
            registrar,
            token,
            registered,
            scopes: Mutex::new(HashMap::new()),
            next_scope: AtomicU64::new(1),
        };
        if let Err(err) = e.register().await {
            e.trouter.close();
            return Err(err);
        }
        Ok((e, requests, links))
    }

    /// Registers the current surl of Trouter; the try is recorded, and the success when the registrar answers 2xx.
    pub async fn register(&self) -> R<()> {
        self.register_at(Instant::now()).await
    }

    async fn register_at(&self, now: Instant) -> R<()> {
        if let Ok(mut s) = self.registered.lock() {
            s.last_try = now;
        }
        let sent = self
            .http
            .post(&self.registrar)
            .header("Accept", "application/json, text/javascript")
            .header("Content-Type", "application/json")
            .header("X-Skypetoken", self.token())
            .header("X-MS-Migration", "True")
            .body(registration_body(&self.registration, &self.trouter.surl()))
            .send()
            .await;
        let status = sent.map(|r| r.status());
        let ok = status.as_ref().is_ok_and(|s| s.is_success());
        if let Ok(mut s) = self.registered.lock() {
            s.failed = !ok;
            if ok {
                s.last_ok = now;
            }
        }
        match status {
            Ok(_) if ok => Ok(()),
            Ok(s) => Err(other(format!("registrar {}", s.as_u16()))),
            Err(_) => Err(other("registrar unreachable")),
        }
    }

    /// Whether `register` is due now: 40 minutes after the last success, or a minute after a try that failed.
    pub fn registration_due_now(&self) -> bool {
        self.registration_due_at(Instant::now())
    }

    fn registration_due_at(&self, now: Instant) -> bool {
        let Ok(s) = self.registered.lock() else { return true };
        if s.failed { now.saturating_duration_since(s.last_try) > REGISTER_RETRY } else { registration_due(s.last_ok, s.last_try, now) }
    }

    pub fn token(&self) -> String {
        self.token.read().map(|t| t.clone()).unwrap_or_default()
    }

    pub fn set_token(&self, token: &str) {
        if let Ok(mut t) = self.token.write() {
            *t = token.to_string();
        }
    }

    /// The registrar address, for the ownership marker of a worker.
    pub fn registrar(&self) -> &str {
        &self.registrar
    }

    /// A callback URL of this client for `kind` (call/progress, conversation/rosterUpdate...).
    pub fn link(&self, kind: &str) -> String {
        format!("{}callAgent/{}/{}/{kind}/", self.trouter.surl(), self.agent, hex8())
    }

    /// A new scope for the links of one call.
    pub fn new_scope(&self) -> Scope {
        let id = self.next_scope.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut scopes) = self.scopes.lock() {
            scopes.insert(id, Vec::new());
        }
        Scope(id)
    }

    /// A callback URL of `kind` minted in `scope`: its tag and kind are recorded there, unless the scope was retired.
    pub fn link_in(&self, scope: Scope, kind: &str) -> String {
        self.record(scope, kind, false)
    }

    /// A callback URL of `kind` minted in `scope` for the resolve of a meeting code, recorded as the resolver's.
    pub fn link_for_resolver(&self, scope: Scope, kind: &str) -> String {
        self.record(scope, kind, true)
    }

    fn record(&self, scope: Scope, kind: &str, resolver: bool) -> String {
        let url = self.link(kind);
        let (Some(tag), Ok(mut scopes)) = (callback_tag(&url), self.scopes.lock()) else { return url };
        if let Some(entries) = scopes.get_mut(&scope.0) {
            make_room(entries, kind);
            entries.push(Recorded { tag, kind: kind.to_string(), resolver });
        }
        url
    }

    /// Whether `url` is a link minted in `scope`: its tag is recorded there and its kind is the last two path segments.
    pub fn accepts(&self, scope: Scope, url: &str) -> bool {
        self.role_of(scope, url).is_some()
    }

    /// Whether `url` is a link minted in `scope` for the resolver of a meeting code.
    pub fn is_resolver(&self, scope: Scope, url: &str) -> bool {
        self.role_of(scope, url) == Some(true)
    }

    /// The role of the link `url` recorded in `scope` (true for the resolver's), none when it is not recorded there.
    fn role_of(&self, scope: Scope, url: &str) -> Option<bool> {
        let tag = callback_tag(url)?;
        let mut tail = url.split(['?', '#']).next().unwrap_or("").rsplit('/').filter(|s| !s.is_empty());
        let (name, prefix) = (tail.next()?, tail.next()?);
        let kind = format!("{prefix}/{name}");
        let scopes = self.scopes.lock().ok()?;
        scopes.get(&scope.0)?.iter().find(|r| r.tag == tag && r.kind == kind).map(|r| r.resolver)
    }

    /// Forgets the tags of `scope`.
    pub fn retire(&self, scope: Scope) {
        if let Ok(mut scopes) = self.scopes.lock() {
            scopes.remove(&scope.0);
        }
    }

    /// Off the registrar and off Trouter.
    pub async fn stop(&self) {
        let _ = self
            .http
            .delete(format!("{}/{}", self.registrar, self.registration))
            .header("Accept", "application/json")
            .header("X-Skypetoken", self.token())
            .header("X-MS-Migration", "True")
            .send()
            .await;
        self.trouter.close();
    }

    /// The participant this client is in a call.
    pub fn me(&self, participant: &str) -> Value {
        json!({ "id": self.account.mri(), "displayName": self.account.name, "endpointId": self.endpoint_id, "participantId": participant, "languageId": "en-US" })
    }
}

fn registration_body(id: &str, surl: &str) -> String {
    registration(id, surl).to_string()
}

/// The links a call answers on, by what the far end sends there.
#[derive(Clone)]
pub struct CallLinks {
    pub conversation: Map<String, Value>,
    pub invitation: Map<String, Value>,
    pub media_controller: Map<String, Value>,
}

impl CallLinks {
    pub fn new(e: &Endpoint) -> CallLinks {
        CallLinks::minted(&|kind| e.link(kind))
    }

    /// The links of `new`, each recorded in `scope`.
    pub fn in_scope(e: &Endpoint, scope: Scope) -> CallLinks {
        CallLinks::minted(&|kind| e.link_in(scope, kind))
    }

    /// The links of the resolve of a meeting code, each recorded in `scope` as the resolver's.
    pub fn for_resolver(e: &Endpoint, scope: Scope) -> CallLinks {
        CallLinks::minted(&|kind| e.link_for_resolver(scope, kind))
    }

    fn minted(mint: &dyn Fn(&str) -> String) -> CallLinks {
        let map = |kinds: &[&str], prefix: &str| -> Map<String, Value> { kinds.iter().map(|k| (k.to_string(), json!(mint(&format!("{prefix}/{k}"))))).collect() };
        CallLinks {
            conversation: map(
                &[
                    "conversationEnd",
                    "conversationUpdate",
                    "localParticipantUpdate",
                    "addParticipantSuccess",
                    "addParticipantFailure",
                    "addModalitySuccess",
                    "addModalityFailure",
                    "confirmUnmute",
                    "receiveMessage",
                ],
                "conversation",
            ),
            invitation: map(&["progress", "mediaAnswer", "acceptance", "redirection", "end"], "call"),
            media_controller: map(&["controlVideoStreaming", "csrcInfo"], "call"),
        }
    }

    /// The links the answer to an acceptance hands back (callAcceptanceAcknowledgement).
    pub fn acknowledgement(e: &Endpoint) -> Value {
        CallLinks::acknowledged(&|kind| e.link(kind))
    }

    /// The links of `acknowledgement`, each recorded in `scope`.
    pub fn acknowledgement_in(e: &Endpoint, scope: Scope) -> Value {
        CallLinks::acknowledged(&|kind| e.link_in(scope, kind))
    }

    fn acknowledged(mint: &dyn Fn(&str) -> String) -> Value {
        let links: Map<String, Value> =
            ["mediaRenegotiation", "transfer", "replacement", "balanceUpdate", "retargetCompletion", "controlVideoStreaming", "updateMediaDescriptions"]
                .iter()
                .map(|k| (k.to_string(), json!(mint(&format!("call/{k}")))))
                .collect();
        json!({ "callAcceptanceAcknowledgement": { "links": links } })
    }
}

/// The body of a call created on the conversation service: the people called, the offer, the links of this client.
/// suppressDialout false, as Teams web sends it calling a person: with true, Teams desktop rings but its Accept only
/// opens its prejoin screen (AcceptIncomingCallThroughPrejoin), so the call is never answered and goes to voicemail
/// after 30 s (2026-11-15).
pub fn create_body(e: &Endpoint, links: &CallLinks, participant: &str, to: &[Value], offer: &str, media_leg: &str) -> Value {
    let roster = e.link("conversation/rosterUpdate");
    json!({
        "conversationRequest": {
            "conversationType": null,
            "subject": null,
            "suppressDialout": false,
            "roster": { "type": "Delta", "rosterUpdate": roster },
            "properties": { "allowConversationWithoutHost": true, "enableGroupCallEventMessages": true, "enableGroupCallUpgradeMessage": false, "enableGroupCallMeetupGeneration": false },
            "links": links.conversation,
        },
        "participants": { "from": e.me(participant), "to": to },
        "contentSharing": null,
        "capabilities": null,
        "endpointCapabilities": 1255,
        "clientEndpointCapabilities": null,
        "endpointMetadata": {},
        "groupContext": null,
        "groupChat": null,
        "meetingInfo": null,
        "meetingData": null,
        "callInvitation": {
            "callModalities": ["Audio"],
            "replaces": null,
            "transferor": null,
            "clientTransferContext": null,
            "customContext": null,
            "links": links.invitation,
            "clientContentForMediaController": links.media_controller,
            "pstnContent": { "emergencyCallCountry": "", "platformName": CLIENT, "publicApiCall": false },
            "emergencyContent": null,
            "mediaContent": {
                "blob": offer,
                "contentType": "application/sdp-ngc-1.0",
                "requiredFeatures": "nonByPass",
                "applyChannelParameters": { "multiChannelParameter": { "mids": ["*"], "mediaParameter": "{\"sendSideBWSeed\":{\"seedValueBitsPerSec\":600000}}" } },
                "mediaLegId": media_leg,
            },
            "voicemailSettings": {},
            "locationContent": null,
            "networkContent": null,
            "areaContent": null,
        }
    })
}

/// A call of this client on the conversation service: its chain id, the links the service gave it.
pub struct Conversation {
    pub chain: String,
    pub participant: String,
    pub links: Map<String, Value>,
    /// the media leg of the call: the one its invitation carried, empty for a conversation joined from elsewhere
    pub media_leg: String,
    sequence: std::sync::atomic::AtomicU64,
    /// the scope the links this conversation mints go in (its keepalive's roster link)
    scope: Option<Scope>,
}

/// A copy for work that outlives the borrow, a keepalive in a task of its own.
impl Clone for Conversation {
    fn clone(&self) -> Self {
        let sequence = std::sync::atomic::AtomicU64::new(self.sequence.load(std::sync::atomic::Ordering::Relaxed));
        Conversation {
            chain: self.chain.clone(),
            participant: self.participant.clone(),
            links: self.links.clone(),
            media_leg: self.media_leg.clone(),
            sequence,
            scope: self.scope,
        }
    }
}

impl Conversation {
    fn headers(&self, e: &Endpoint, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.header("Content-Type", "application/json")
            .header("ms-teams-partition", &e.account.partition)
            .header("ms-teams-region", &e.account.region)
            .header("x-microsoft-skype-chain-id", &self.chain)
            .header("x-microsoft-skype-client", CLIENT)
            .header("x-microsoft-skype-message-id", uuid())
            .header("x-skypetoken", e.token())
            .header("User-Agent", USER_AGENT)
    }

    /// A call created with `to` (MRIs with their participant ids) and the offer: the conversation the service made.
    pub async fn create(e: &Endpoint, links: &CallLinks, to: &[Value], offer: &str) -> R<Conversation> {
        Conversation::create_at(e, &e.account.gtms("calling_conversationServiceUrl")?, links, to, offer).await
    }

    /// `create` on the conversation service at `url`; the media leg minted for the invitation stays on the conversation.
    pub(super) async fn create_at(e: &Endpoint, url: &str, links: &CallLinks, to: &[Value], offer: &str) -> R<Conversation> {
        let media_leg = uuid().replace('-', "").to_uppercase();
        let mut c = Conversation { chain: uuid(), participant: uuid(), links: Map::new(), media_leg, sequence: std::sync::atomic::AtomicU64::new(1), scope: None };
        let body = create_body(e, links, &c.participant, to, offer, &c.media_leg);
        let r = c.headers(e, e.http.post(url)).body(body.to_string()).send().await.map_err(other)?;
        let (status, text) = body_of(r).await;
        if status != 201 && status != 200 {
            return Err(other(format!("call create {status}: {}", crate::agent::cut(&text, 200))));
        }
        let v: Value = serde_json::from_str(&text).map_err(other)?;
        c.links = v["links"].as_object().cloned().unwrap_or_default();
        Ok(c)
    }

    fn link(&self, k: &str) -> R<String> {
        self.links.get(k).and_then(Value::as_str).filter(|u| link_ok(u)).map(String::from).ok_or_else(|| other(format!("no {k} link")))
    }

    async fn post(&self, e: &Endpoint, link: &str, body: Value) -> R<u16> {
        let r = self.headers(e, e.http.post(self.link(link)?)).body(body.to_string()).send().await.map_err(other)?;
        Ok(r.status().as_u16())
    }

    /// Muted or not, as the service shows it to the others (server mute).
    pub async fn set_muted(&self, e: &Endpoint, on: bool) -> R<()> {
        let n = self.sequence.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 2;
        let status = self
            .post(
                e,
                "updateEndpointState",
                json!({ "from": e.me(&self.participant), "endpointState": { "state": { "isMuted": on }, "endpointStateSequenceNumber": n } }),
            )
            .await?;
        if (200..300).contains(&status) { Ok(()) } else { Err(other(format!("mute {status}"))) }
    }

    /// The early answer of a device of the far end received (POST of its mediaAcknowledgement link, no body, as
    /// Teams web acknowledges it); the status of the service.
    pub async fn acknowledge_media(&self, e: &Endpoint, link: &str) -> R<u16> {
        if !link_ok(link) {
            return Err(other("no mediaAcknowledgement link"));
        }
        // a POST without a body says so: Teams services answer 411 to one without a length
        let r = self.headers(e, e.http.post(link)).header(reqwest::header::CONTENT_LENGTH, "0").send().await.map_err(other)?;
        Ok(r.status().as_u16())
    }

    /// This client leaves the call (a local hang-up).
    pub async fn leave(&self, e: &Endpoint) -> R<()> {
        self.leave_as(e, Leave::Hangup).await
    }

    /// This client leaves the call as `how`: a cancel before the admission carries the cancel code.
    pub async fn leave_as(&self, e: &Endpoint, how: Leave) -> R<()> {
        let code = match how {
            Leave::Hangup => 0,
            Leave::Cancel => 487,
        };
        let body = json!({
            "participants": { "from": e.me(&self.participant) },
            "conversationTransactionEnd": { "reason": "noError", "code": 0, "phrase": "ConversationEndNoModalityConnected" },
            "callTransactionEnd": { "code": code, "subCode": 0, "phrase": "CallEndReasonLocalUserInitiated", "resultCategories": ["Success"] },
        });
        let status = self.post(e, "leave", body).await?;
        if (200..300).contains(&status) { Ok(()) } else { Err(other(format!("leave {status}"))) }
    }

    /// The same conversation, its keepalive's roster link minted in `scope`.
    pub fn with_scope(mut self, scope: Scope) -> Conversation {
        self.scope = Some(scope);
        self
    }
}

/// How a leave ends the call: a hang-up of a call in progress, or the cancel of one not yet admitted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Leave {
    Hangup,
    Cancel,
}

/// Why an offer of the far end is refused.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Failure {
    /// another negotiation is in progress
    Glare,
    /// the answer could not be made
    AnswerError,
}

impl Failure {
    fn parts(self) -> (u16, u16, &'static str) {
        match self {
            Failure::Glare => (491, 3118, "NegotiationIsInProgress"),
            Failure::AnswerError => (488, 3102, "CallEndReasonMediaAnswerError"),
        }
    }
}

/// The answer to an offer of the far end, with the link its acknowledgement comes back on.
pub fn renegotiation_answer_body(e: &Endpoint, c: &Conversation, ngc: &str, media_leg: &str, ack_link: &str) -> Value {
    let link = |kind: &str| c.scope.map_or_else(|| e.link(kind), |scope| e.link_in(scope, kind));
    json!({
        "mediaAnswer": {
            "callModalities": ["Audio"],
            "sender": e.me(&c.participant),
            "links": { "mediaAcknowledgement": ack_link },
            "clientContentForMediaController": { "controlVideoStreaming": link("call/controlVideoStreaming"), "csrcInfo": link("call/csrcInfo") },
            "mediaContent": { "blob": ngc, "contentType": "application/sdp-ngc-1.0", "mediaLegId": media_leg },
        }
    })
}

/// The refusal of an offer of the far end.
pub fn rejection_body(e: &Endpoint, c: &Conversation, failure: Failure) -> Value {
    let (code, sub_code, phrase) = failure.parts();
    json!({
        "mediaNegotiationFailure": { "sender": e.me(&c.participant), "code": code, "subCode": sub_code, "phrase": phrase },
        "debugContent": { "callId": c.chain, "endpointId": e.endpoint_id },
    })
}

impl Conversation {
    /// Answers an offer of the far end on its `mediaAnswer` link; the status of the service.
    pub async fn answer_renegotiation(&self, e: &Endpoint, link: &str, ngc: &str, media_leg: &str, ack_link: &str) -> R<u16> {
        self.post_reply(e, link, "mediaAnswer", renegotiation_answer_body(e, self, ngc, media_leg, ack_link)).await
    }

    /// Refuses an offer of the far end on its `rejection` link; the status of the service.
    pub async fn reject_renegotiation(&self, e: &Endpoint, link: &str, failure: Failure) -> R<u16> {
        self.post_reply(e, link, "rejection", rejection_body(e, self, failure)).await
    }

    /// A POST to a link a callback carried: it is posted only when `link_ok`, and no error names the link.
    async fn post_reply(&self, e: &Endpoint, link: &str, what: &str, body: Value) -> R<u16> {
        if !link_ok(link) {
            return Err(other(format!("no {what} link")));
        }
        let r = self.headers(e, e.http.post(link)).body(body.to_string()).send().await.map_err(|_| other(format!("{what} unreachable")))?;
        Ok(r.status().as_u16())
    }
}

/// The links of the conversation of a call, for its keepalive: the roster link and those of `CallLinks`.
fn conversation_keepalive(e: &Endpoint, c: &Conversation, links: &CallLinks) -> Value {
    let roster = match c.scope {
        Some(scope) => e.link_in(scope, "conversation/rosterUpdate"),
        None => e.link("conversation/rosterUpdate"),
    };
    json!({ "participants": { "from": e.me(&c.participant) }, "roster": { "type": "Delta", "rosterUpdate": roster }, "links": links.conversation })
}

impl Conversation {
    /// A conversation joined from elsewhere (an incoming call): its links and the ids of this client in it.
    pub fn joined(chain: &str, participant: &str, links: Map<String, Value>) -> Conversation {
        Conversation { chain: chain.into(), participant: participant.into(), links, media_leg: String::new(), sequence: std::sync::atomic::AtomicU64::new(1), scope: None }
    }

    /// The keepalives of a call, every 35 minutes (the service drops a call after 2700 s without them): the call leg
    /// (POST callParticipantUpdate) and the conversation (POST notificationLinks), each tried whatever the other did.
    /// What each of the two came to, which the callers report: a failure here does not end the call.
    pub async fn keep_alive(&self, e: &Endpoint, call_leg: Option<&str>, links: &CallLinks) -> Kept {
        let leg = match call_leg {
            Some(leg) => sent(self.headers(e, e.http.post(leg)).body(json!({ "callParticipantUpdate": {} }).to_string()).send().await),
            None => Sent::Absent,
        };
        let conversation = match self.link("notificationLinks") {
            Ok(url) => sent(self.headers(e, e.http.post(url)).body(conversation_keepalive(e, self, links).to_string()).send().await),
            Err(_) => Sent::Absent,
        };
        Kept { leg, conversation }
    }
}

/// What a request of a keepalive came to: the status of the service, no answer, or nothing to send it to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sent {
    Absent,
    Status(u16),
    Transport,
}

impl std::fmt::Display for Sent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Sent::Absent => f.write_str("absent"),
            Sent::Status(s) => write!(f, "{s}"),
            Sent::Transport => f.write_str("transport"),
        }
    }
}

/// The outcome of the keepalive on the call leg and on the conversation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kept {
    pub leg: Sent,
    pub conversation: Sent,
}

fn sent(r: Result<reqwest::Response, reqwest::Error>) -> Sent {
    r.map_or(Sent::Transport, |r| Sent::Status(r.status().as_u16()))
}

/// The event of Trouter that announces a call.
pub const EVT_CALL: i64 = 107;
/// The event of Trouter that announces a group video call.
pub const EVT_GROUP_VIDEO_CALL: i64 = 109;

/// A call that rings this client (event 107 or 109 of Trouter): who calls, the links of the call controller, the offer.
#[derive(Clone, Debug)]
pub struct Incoming {
    pub call_id: String,
    pub caller: String,
    pub caller_name: String,
    /// this client's participant id in the call (to.participantId)
    pub participant: String,
    pub links: Map<String, Value>,
    pub offer: String,
    pub media_leg: String,
    pub conversation: String,
    /// a call of several people (conversationInvitation.isMultiParty)
    pub group: bool,
    /// a call that carries video (event 109, or the Video modality)
    pub video: bool,
}

/// A compressed payload read as text, by the first of zlib, raw deflate and gzip that reads it; at most 1 MiB of it.
fn inflate(bytes: &[u8]) -> Option<String> {
    use std::io::Read;
    let mut decoders: [Box<dyn Read + '_>; 3] =
        [Box::new(flate2::read::ZlibDecoder::new(bytes)), Box::new(flate2::read::DeflateDecoder::new(bytes)), Box::new(flate2::read::GzDecoder::new(bytes))];
    decoders.iter_mut().find_map(|d| {
        let mut s = String::new();
        d.by_ref().take(1 << 20).read_to_string(&mut s).ok().map(|_| s)
    })
}

/// The payload of a call event, or why it cannot be read: one of a fixed few words, nothing of the event itself.
fn payload_of(body: &Value) -> Result<Value, &'static str> {
    use base64::Engine;
    if body["gp"].is_object() {
        return Ok(body["gp"].clone());
    }
    let (source, deflated) = match (body["gp"].as_str(), body["cp"].as_str()) {
        (Some(gp), _) => (gp, false),
        (None, Some(cp)) => (cp, true),
        _ => return Err("no call payload"),
    };
    if source.len() > 1_400_000 {
        return Err("call payload too large");
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(source).map_err(|_| "payload is not base64")?;
    let text = if deflated { inflate(&bytes).ok_or("payload does not inflate")? } else { String::from_utf8(bytes).map_err(|_| "payload is not text")? };
    serde_json::from_str(&text).map_err(|_| "payload is not json")
}

/// The payload of a call event: gp, base64 JSON or the object itself; cp, base64 zlib, raw deflate or gzip (decodeIncomingPayload).
pub fn notification_payload(body: &Value) -> R<Value> {
    payload_of(body).map_err(other)
}

impl Incoming {
    /// The call a 107 or 109 event announces; None for another event, and for a call event that cannot be read.
    pub fn of(body: &Value) -> Option<Incoming> {
        Incoming::read(body)?.ok()
    }

    /// None for an event that is not a call event; for one, the call or why it cannot be read, in a fixed phrase.
    pub fn read(body: &Value) -> Option<Result<Incoming, &'static str>> {
        let evt = body["evt"].as_i64()?;
        if evt != EVT_CALL && evt != EVT_GROUP_VIDEO_CALL {
            return None;
        }
        Some(Incoming::from_event(evt, body))
    }

    fn from_event(evt: i64, body: &Value) -> Result<Incoming, &'static str> {
        let p = payload_of(body)?;
        let n = &p["callNotification"];
        let s = |v: &Value| v.as_str().unwrap_or("").to_string();
        let links = n["links"].as_object().cloned().ok_or("payload has no call links")?;
        Ok(Incoming {
            call_id: s(&p["debugContent"]["callId"]),
            caller: s(&n["from"]["id"]),
            caller_name: s(&n["from"]["displayName"]),
            participant: s(&n["to"]["participantId"]),
            links,
            offer: s(&n["mediaContent"]["blob"]),
            media_leg: s(&n["mediaContent"]["mediaLegId"]),
            conversation: s(&p["conversationInvitation"]["conversationController"]),
            group: p["conversationInvitation"]["isMultiParty"].as_bool().unwrap_or(false),
            video: evt == EVT_GROUP_VIDEO_CALL || n["callModalities"].as_array().is_some_and(|m| m.iter().any(|x| x == "Video")),
        })
    }

    fn link(&self, k: &str) -> R<String> {
        self.links.get(k).and_then(Value::as_str).filter(|u| link_ok(u)).map(String::from).ok_or_else(|| other(format!("no {k} link")))
    }
}

/// An incoming call this client attached to: the links of the call controller for it, the conversation joined.
pub struct Attached {
    pub call: Map<String, Value>,
    pub conversation: Conversation,
    /// the offer the attach answer carries, for a push that came without one
    pub offer: Option<String>,
    /// the media leg that goes with that offer
    pub media_leg: Option<String>,
}

/// Whether the attach has to ask for the media content: the push carried no offer.
pub fn require_media(inc: &Incoming) -> bool {
    inc.offer.is_empty()
}

/// The links, the conversation and the media content of an attach answer.
pub fn attached_from(v: &Value, inc: &Incoming) -> Attached {
    let call = v["callInvitation"]["links"].as_object().cloned().unwrap_or_default();
    let joined = v["additionalActionResponses"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["output"]["links"].is_object()))
        .map(|x| x["output"]["links"].as_object().cloned().unwrap_or_default())
        .unwrap_or_default();
    let media = &v["callInvitation"]["mediaContent"];
    let text = |k: &str| media[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    Attached { call, conversation: Conversation::joined(&inc.call_id, &inc.participant, joined), offer: text("blob"), media_leg: text("mediaLegId") }
}

impl Attached {
    /// The offer to answer and its media leg: the attach answer's offer with its own leg (the push's when it names none),
    /// else the push's pair; None when neither has an offer.
    pub fn media_for(&self, inc: &Incoming) -> Option<(String, String)> {
        match (&self.offer, inc.offer.is_empty()) {
            (Some(o), _) => Some((o.clone(), self.media_leg.clone().unwrap_or_else(|| inc.media_leg.clone()))),
            (None, false) => Some((inc.offer.clone(), inc.media_leg.clone())),
            (None, true) => None,
        }
    }

    fn link(&self, k: &str) -> R<String> {
        self.call.get(k).and_then(Value::as_str).filter(|u| link_ok(u)).map(String::from).ok_or_else(|| other(format!("no {k} link")))
    }
}

/// Attaches to an incoming call and joins its conversation in the same request (additionalActions join), as Teams web
/// does on a 107: the call controller answers with the links of the call, the conversation with its own.
pub async fn attach(e: &Endpoint, inc: &Incoming, links: &CallLinks) -> R<Attached> {
    let conv = Conversation::joined(&inc.call_id, &inc.participant, Map::new());
    let body = json!({
        "attach": { "requireMediaContent": require_media(inc), "links": { "end": e.link("call/end") }, "locationContent": null, "networkContent": null, "areaContent": null },
        "capabilities": null,
        "endpointCapabilities": 1255,
        "additionalActions": [{
            "input": {
                "capabilities": null,
                "endpointCapabilities": 1255,
                "conversationRequest": { "roster": { "type": "Delta", "rosterUpdate": e.link("conversation/rosterUpdate") }, "links": links.conversation },
                "endpointMetadata": {},
                "participants": { "from": e.me(&inc.participant) },
            },
            "name": "join",
            "url": inc.conversation,
            "waitForResponse": true,
        }],
    });
    let r = conv.headers(e, e.http.post(inc.link("attach")?)).body(body.to_string()).send().await.map_err(other)?;
    let (status, text) = body_of(r).await;
    if status != 200 {
        return Err(other(format!("attach {status}: {}", crate::agent::cut(&text, 200))));
    }
    let v: Value = serde_json::from_str(&text).map_err(other)?;
    Ok(attached_from(&v, inc))
}

impl Attached {
    /// The call rings here (progress ringing).
    pub async fn ringing(&self, e: &Endpoint) -> R<()> {
        let c = &self.conversation;
        let body = json!({ "callProgress": { "sender": e.me(&c.participant), "status": "ringing", "phrase": "ringing" } });
        let r = c.headers(e, e.http.post(self.link("progress")?)).body(body.to_string()).send().await.map_err(other)?;
        if r.status().is_success() { Ok(()) } else { Err(other(format!("ringing {}", r.status().as_u16()))) }
    }

    /// Accepts with this client's answer: the links of the active call (callLeg for the keepalive) come back.
    pub async fn accept(&self, e: &Endpoint, answer: &str, media_leg: &str) -> R<Map<String, Value>> {
        let c = &self.conversation;
        let ack = CallLinks::acknowledgement(e);
        let body = json!({
            "callAcceptance": {
                "acceptedBy": e.me(&c.participant),
                "acceptedCallModalities": ["Audio"],
                "capabilities": null,
                "endpointCapabilities": 1255,
                "links": ack["callAcceptanceAcknowledgement"]["links"],
                "clientContentForMediaController": { "controlVideoStreaming": e.link("call/controlVideoStreaming"), "csrcInfo": e.link("call/csrcInfo") },
                "mediaContent": {
                    "blob": answer,
                    "contentType": "application/sdp-ngc-1.0",
                    "applyChannelParameters": { "multiChannelParameter": { "mids": ["*"], "mediaParameter": "{\"sendSideBWSeed\":{\"seedValueBitsPerSec\":600000}}" } },
                    "mediaLegId": media_leg,
                },
                "pstnContent": { "emergencyCallCountry": "", "platformName": CLIENT, "publicApiCall": false },
                "callKeepAliveInterval": null,
            }
        });
        let r = c.headers(e, e.http.post(self.link("acceptance")?)).body(body.to_string()).send().await.map_err(other)?;
        let (status, text) = body_of(r).await;
        if status != 200 {
            return Err(other(format!("accept {status}: {}", crate::agent::cut(&text, 200))));
        }
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(v["callAcceptanceAcknowledgement"]["links"].as_object().cloned().unwrap_or_default())
    }

    /// Declines the call while it rings (DELETE of the call leg with LocalDecline, as Teams web rejects).
    pub async fn decline(&self, e: &Endpoint) -> R<()> {
        let c = &self.conversation;
        let body = json!({ "callEnd": { "code": 486, "subCode": 4508, "phrase": "LocalDecline", "resultCategories": ["Success"] } });
        let r = c.headers(e, e.http.delete(self.link("callLeg")?)).body(body.to_string()).send().await.map_err(other)?;
        if r.status().is_success() || r.status().as_u16() == 404 { Ok(()) } else { Err(other(format!("decline {}", r.status().as_u16()))) }
    }
}

/// What a resolve of a meeting code gives: the ids of the meeting and the conversation the resolve made, which holds a roster
/// and nothing else and is left on its own.
pub struct Resolution {
    pub target: Resolved,
    pub resolver: Conversation,
}

/// A subscription to the conversation of a meeting: the conversation, the controller a join is posted to, the roster
/// snapshot and the thread of the answer.
pub struct Subscribed {
    pub conversation: Conversation,
    pub controller: String,
    pub roster: Value,
    pub thread: Option<String>,
}

/// A joined meeting: the conversation with the links of the join and the roster snapshot of its answer (null when it has none).
/// `at` is the instant the join POST returned on the clock of the worker, stamped by the join task; `join_meeting` leaves it empty.
pub struct Joined {
    pub conversation: Conversation,
    pub roster: Value,
    pub at: Option<Instant>,
}

/// A POST of the meeting join to `url`: the answer of a 2xx, else an error that names the stage and the status and never the
/// body. `stage` is resolve, subscribe or join.
async fn meeting_post(e: &Endpoint, c: &Conversation, stage: &str, url: &str, body: Value) -> R<Value> {
    if !link_ok(url) {
        return Err(other("no meeting link"));
    }
    let r = c.headers(e, e.http.post(url)).body(body.to_string()).send().await.map_err(|_| other(format!("meeting {stage} unreachable")))?;
    let (status, text) = body_of(r).await;
    if !(200..300).contains(&status) {
        return Err(other(format!("meeting {stage} {status}")));
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn links_in(answer: &Value) -> Map<String, Value> {
    answer["links"].as_object().cloned().unwrap_or_default()
}

/// Reads the ids of a meeting from its code on the conversation service at `url`, which joins nothing. A target that
/// already holds its ids needs no answer and posts nothing.
pub async fn resolve_meeting(e: &Endpoint, url: &str, links: &CallLinks, roster_link: &str, chain: &str, participant: &str, target: &Target) -> R<Resolution> {
    let mut resolver = Conversation::joined(chain, participant, Map::new());
    let answer = if matches!(target, Target::Code { .. }) {
        let body = resolve_body(&e.me(participant), roster_link, &links.conversation, target);
        meeting_post(e, &resolver, "resolve", url, body).await?
    } else if link_ok(url) {
        Value::Null
    } else {
        return Err(other("no meeting link"));
    };
    resolver.links = links_in(&answer);
    let Some(found) = resolved_of(&answer, target) else {
        if resolver.links.contains_key("leave") {
            let _ = resolver.leave(e).await;
        }
        return Err(other("meeting not found"));
    };
    Ok(Resolution { target: found, resolver })
}

/// Subscribes to the conversation of a meeting whose ids are known, on the conversation service at `url`. The keys of the
/// answer read here are assumed, not yet confirmed on the wire: the controller at `conversationController` (a link that
/// passes `link_ok`), the links at `links`, the roster at `roster` when it is an object, the thread at
/// `activeModalities.groupChat.threadId`. An answer that names the controller otherwise ends as `meeting not found`.
pub async fn subscribe_meeting(e: &Endpoint, url: &str, links: &CallLinks, roster_link: &str, chain: &str, participant: &str, target: &Target) -> R<Subscribed> {
    let mut conversation = Conversation::joined(chain, participant, Map::new());
    let body = subscribe_body(&e.me(participant), roster_link, &links.conversation, target);
    if body.is_null() {
        return Err(other(if link_ok(url) { "meeting not found" } else { "no meeting link" }));
    }
    let answer = meeting_post(e, &conversation, "subscribe", url, body).await?;
    let controller = answer["conversationController"].as_str().filter(|c| link_ok(c)).ok_or_else(|| other("meeting not found"))?.to_string();
    conversation.links = links_in(&answer);
    Ok(Subscribed {
        conversation,
        controller,
        roster: if answer["roster"].is_object() { answer["roster"].clone() } else { Value::Null },
        thread: answer["activeModalities"]["groupChat"]["threadId"].as_str().map(String::from),
    })
}

/// The create body of a call with no one called, for the meeting: `suppressDialout`, the thread and organizer of the
/// meeting, its code and passcode, `endpointState`, and the roster link of the caller, which the scope of the call recorded.
pub fn join_body(e: &Endpoint, links: &CallLinks, roster_link: &str, participant: &str, resolved: &Resolved, offer: &str, media_leg: &str) -> Value {
    let mut body = create_body(e, links, participant, &[], offer, media_leg);
    let ids =
        Target::Ids { thread: resolved.thread.clone().unwrap_or_default(), tenant: resolved.tenant.clone(), organizer: resolved.organizer.clone(), data: None };
    let meeting = subscribe_body(&e.me(participant), roster_link, &links.conversation, &ids);
    for field in ["meetingInfo", "endpointState"] {
        body[field] = meeting[field].clone();
    }
    if resolved.thread.is_some() {
        body["groupChat"] = meeting["groupChat"].clone();
    }
    body["meetingData"] = resolved.data.clone();
    body["conversationRequest"]["suppressDialout"] = json!(true);
    body["conversationRequest"]["roster"]["rosterUpdate"] = json!(roster_link);
    body
}

/// Joins the meeting on the controller of its subscription. The links of the answer replace those of the subscription.
pub async fn join_meeting(e: &Endpoint, sub: &Subscribed, links: &CallLinks, roster_link: &str, resolved: &Resolved, offer: &str, media_leg: &str) -> R<Joined> {
    let body = join_body(e, links, roster_link, &sub.conversation.participant, resolved, offer, media_leg);
    let answer = meeting_post(e, &sub.conversation, "join", &sub.controller, body).await?;
    let mut conversation = sub.conversation.clone();
    conversation.links.extend(links_in(&answer));
    conversation.media_leg = media_leg.to_string();
    Ok(Joined { conversation, roster: if answer["roster"].is_object() { answer["roster"].clone() } else { Value::Null }, at: None })
}

/// What a callback of the call controller says about the call.
#[derive(Debug, PartialEq)]
pub enum Event {
    Progress(String),
    /// the answer of one device of the far end while it rings, to acknowledge on `ack` (Teams desktop and mobile send
    /// one; the acceptance that follows may come without its own answer)
    MediaAnswer {
        endpoint: String,
        answer: String,
        ack: String,
    },
    /// accepted by a device of the far end, with its answer (empty when it gave it in its mediaAnswer)
    Accepted {
        by: String,
        endpoint: String,
        answer: String,
    },
    Ended(String),
    /// an offer of the far end (hold, resume, escalation), with the reply links of its callback
    MediaRenegotiation {
        sdp: String,
        new_offer: bool,
        escalation: bool,
        links: BTreeMap<String, String>,
    },
    /// the far end finished a retarget; `code` is absent or not a number when the body says nothing usable
    Retarget {
        code: Option<i64>,
    },
    /// the acknowledgement of an answer of this client, by the tag of the link it came on
    MediaAcknowledgement {
        tag: String,
        links: BTreeMap<String, String>,
    },
    /// a roster update of the conversation, with its body
    Roster(Value),
    Other(String),
}

/// The links of a callback that are strings.
fn links_of(v: &Value) -> BTreeMap<String, String> {
    v.as_object().map(|m| m.iter().filter_map(|(k, u)| u.as_str().map(|u| (k.clone(), u.to_string()))).collect()).unwrap_or_default()
}

/// The offer of a mediaRenegotiation: the first object that holds `mediaContent`, the body itself included.
fn renegotiation_of(v: &Value) -> Option<Event> {
    let holder = std::iter::once(v).chain(v.as_object().into_iter().flat_map(|m| m.values())).find(|h| h["mediaContent"].is_object())?;
    let m = &holder["mediaContent"];
    let flag = |k: &str| m[k].as_bool().unwrap_or(false);
    Some(Event::MediaRenegotiation {
        sdp: m["blob"].as_str().unwrap_or("").to_string(),
        new_offer: flag("newOffer"),
        escalation: flag("escalationOccurring") || flag("isTwoPartyToMultiPartyEscalation"),
        links: links_of(&holder["links"]),
    })
}

pub fn event_of(req: &Request) -> Event {
    let v = req.json();
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    match req.name() {
        "progress" => Event::Progress(v["callProgress"]["status"].as_str().unwrap_or("").into()),
        "mediaAnswer" => {
            let m = &v["mediaAnswer"];
            Event::MediaAnswer { endpoint: s(&m["sender"]["endpointId"]), answer: s(&m["mediaContent"]["blob"]), ack: s(&m["links"]["mediaAcknowledgement"]) }
        }
        "acceptance" => {
            let a = &v["callAcceptance"];
            Event::Accepted { by: s(&a["acceptedBy"]["id"]), endpoint: s(&a["acceptedBy"]["endpointId"]), answer: s(&a["mediaContent"]["blob"]) }
        }
        "end" | "conversationEnd" => {
            let reason = v["callEnd"]["phrase"].as_str().or(v["conversationEnd"]["reason"].as_str()).unwrap_or("ended");
            Event::Ended(reason.into())
        }
        "mediaRenegotiation" => renegotiation_of(&v).unwrap_or_else(|| Event::Other("mediaRenegotiation".into())),
        "rosterUpdate" => Event::Roster(v),
        "retargetCompletion" => Event::Retarget { code: v["retargetCompleted"]["code"].as_i64() },
        "mediaAcknowledgement" => match callback_tag(&req.url) {
            Some(tag) => Event::MediaAcknowledgement { tag, links: links_of(&v["links"]) },
            None => Event::Other("mediaAcknowledgement".into()),
        },
        other => Event::Other(other.into()),
    }
}

/// The answers the devices of the far end gave while it rang (mediaAnswer), by endpoint. A peer connection of
/// webrtc-rs takes one answer (no pranswer), and the device that accepts, or the voicemail service after 30 s of
/// ringing, may not be the first that answered: none is applied before the acceptance.
#[derive(Default)]
pub struct EarlyAnswers(Vec<(String, String)>);

impl EarlyAnswers {
    pub fn add(&mut self, endpoint: &str, answer: &str) {
        if !answer.is_empty() {
            self.0.retain(|(e, _)| e != endpoint);
            self.0.push((endpoint.into(), answer.into()));
        }
    }

    /// The answer of an acceptance: its own, else the early answer of the device that accepted, else the latest one.
    pub fn of_acceptance(&self, endpoint: &str, answer: &str) -> String {
        if !answer.is_empty() {
            return answer.into();
        }
        let own = self.0.iter().find(|(e, _)| !e.is_empty() && e == endpoint);
        own.or(self.0.last()).map(|(_, a)| a.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::trouter::{Frame, Link, parse_frame};
    use super::super::meeting::testing::{MeetingService, ORGANIZER, OWN, TENANT, THREAD, delta, member};
    use super::super::meeting::{Resolved, Target, resolve_body, subscribe_body};
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn the_kind_of_a_callback_leaves_out_what_follows_it() {
        assert_eq!(callback_kind("https://s/callAgent/c/ab12cd34/call/csrcInfo/0zhWLlAez0Kpdd8Y").as_deref(), Some("call/csrcInfo"));
        assert_eq!(callback_kind("https://s/callAgent/c/ab12cd34/conversation/rosterUpdate/?x=1").as_deref(), Some("conversation/rosterUpdate"));
        assert_eq!(callback_kind("https://s/callAgent/c/ab12cd34/call/9f8e"), None);
        assert_eq!(callback_kind("https://s/other"), None);
    }

    #[test]
    fn the_account_of_a_discovery() {
        use base64::Engine;
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"oid":"51f9","tid":"3d43"}"#);
        let token = format!("eyJhbGciOiJub25lIn0.{claims}.{}", "s".repeat(120));
        let d = json!({ "tokens": { "skypeToken": token }, "region": "emea", "partition": "emea03", "regionGtms": { "calling_trouterUrl": "https://go-eu.trouter.teams.microsoft.com/v3/c" } });
        let a = Account::of(&d, "Me").expect("account");
        assert_eq!((a.oid.as_str(), a.tenant.as_str(), a.partition.as_str()), ("51f9", "3d43", "emea03"));
        assert_eq!(a.mri(), "8:orgid:51f9");
        assert!(a.gtms("calling_trouterUrl").is_ok() && a.gtms("calling_registrarUrl").is_err());
    }

    async fn relay_server(code: u16, alternate: Option<SocketAddr>, lost: usize) -> SocketAddr {
        relay_server_on(Ipv4Addr::LOCALHOST.into(), code, alternate, lost).await.0
    }

    /// Counts Allocate requests on `ip` and answers with `code`, naming `alternate` when given; the first
    /// `lost` requests get no answer, as datagrams lost on the way.
    pub(crate) async fn relay_server_on(ip: IpAddr, code: u16, alternate: Option<SocketAddr>, lost: usize) -> (SocketAddr, Arc<AtomicUsize>) {
        use webrtc::stun::addr::AlternateServer;
        use webrtc::stun::attributes::ATTR_ALTERNATE_SERVER;
        use webrtc::stun::error_code::{ErrorCode, ErrorCodeAttribute};
        use webrtc::stun::message::{CLASS_ERROR_RESPONSE, CLASS_REQUEST, METHOD_ALLOCATE, Message, MessageType, Setter};
        let socket = tokio::net::UdpSocket::bind(SocketAddr::new(ip, 0)).await.expect("bind");
        let at = socket.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&hits);
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                let mut req = Message::new();
                req.raw = buf[..n].to_vec();
                if req.decode().is_err() || req.typ != MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST) {
                    continue;
                }
                if requests.fetch_add(1, Ordering::Relaxed) < lost {
                    continue;
                }
                let mut r = Message::new();
                r.transaction_id = req.transaction_id;
                r.set_type(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE));
                r.write_header();
                ErrorCodeAttribute { code: ErrorCode(code), reason: b"x".to_vec() }.add_to(&mut r).expect("code");
                if let Some(a) = alternate {
                    AlternateServer { ip: a.ip(), port: a.port() }.add_to_as(&mut r, ATTR_ALTERNATE_SERVER).expect("alternate");
                }
                let _ = socket.send_to(&r.raw, from).await;
            }
        });
        (at, hits)
    }

    #[tokio::test]
    async fn an_allocation_goes_to_the_server_the_gateway_names() {
        let server = relay_server(401, None, 0).await;
        let gateway = relay_server(300, Some(server), 0).await;
        assert_eq!(allocating("127.0.0.1", gateway.port()).await, Some(server));
        assert_eq!(allocating("127.0.0.1", server.port()).await, None, "no redirect: the fqdn stays");
        let lossy = relay_server(300, Some(server), 2).await;
        assert_eq!(allocating("127.0.0.1", lossy.port()).await, Some(server), "sent again until the gateway answers");
    }

    #[test]
    fn the_probe_is_on_unless_the_setting_is_zero() {
        assert!(probe_wanted(None) && probe_wanted(Some("")) && probe_wanted(Some("1")) && probe_wanted(Some("no")));
        assert!(!probe_wanted(Some("0")));
    }

    #[test]
    fn without_the_probe_the_relay_names_the_gateway_and_its_configured_port() {
        let r = relay_from("turn.example", None, 3478, 443, "u", "c");
        assert_eq!((r.udp_host.as_str(), r.udp, r.tcp), ("turn.example", 3478, 443));
        let r = relay_from("turn.example", Some("52.1.1.1:3479".parse().unwrap()), 3478, 443, "u", "c");
        assert_eq!((r.udp_host.as_str(), r.udp), ("52.1.1.1", 3479));
    }

    fn payload() -> Value {
        json!({
            "callNotification": {
                "from": { "id": "8:orgid:caller", "displayName": "Caller" },
                "to": { "participantId": "part-1" },
                "links": { "attach": "https://calls.example/attach" },
            },
            "conversationInvitation": { "conversationController": "https://conv.example/join" },
            "debugContent": { "callId": "call-1" },
        })
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn compressed(mut w: impl std::io::Write, v: &Value) {
        w.write_all(v.to_string().as_bytes()).expect("write");
    }

    fn zlib(v: &Value) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        compressed(&mut e, v);
        e.finish().expect("finish")
    }

    fn deflate(v: &Value) -> Vec<u8> {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        compressed(&mut e, v);
        e.finish().expect("finish")
    }

    fn gzip(v: &Value) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        compressed(&mut e, v);
        e.finish().expect("finish")
    }

    fn incoming() -> Incoming {
        Incoming::of(&json!({ "evt": 107, "gp": b64(payload().to_string().as_bytes()) })).expect("rings")
    }

    #[test]
    fn an_offerless_push_asks_attach_for_the_offer() {
        let mut inc = incoming();
        inc.offer = String::new();
        assert!(require_media(&inc));
        inc.offer = "v=0\r\n".into();
        assert!(!require_media(&inc));
    }

    #[test]
    fn the_offer_of_the_attach_answer_is_kept() {
        let answer = json!({ "callInvitation": { "links": { "progress": "https://cc/p" }, "mediaContent": { "blob": "v=0\r\n" } },
            "additionalActionResponses": [{ "output": { "links": { "leave": "https://conv/l" } } }] });
        let a = attached_from(&answer, &incoming());
        assert_eq!(a.offer.as_deref(), Some("v=0\r\n"));
        assert_eq!(a.call["progress"], "https://cc/p");
        assert_eq!(a.conversation.links["leave"], "https://conv/l");
        assert_eq!(attached_from(&json!({ "callInvitation": { "links": {} } }), &incoming()).offer, None);
    }

    #[test]
    fn the_offer_goes_with_its_own_media_leg() {
        let mut inc = incoming();
        inc.media_leg = "push-leg".into();
        let with_leg = json!({ "callInvitation": { "mediaContent": { "blob": "attach-sdp", "mediaLegId": "attach-leg" } } });
        assert_eq!(attached_from(&with_leg, &inc).media_for(&inc), Some(("attach-sdp".into(), "attach-leg".into())));
        let no_leg = json!({ "callInvitation": { "mediaContent": { "blob": "attach-sdp" } } });
        assert_eq!(attached_from(&no_leg, &inc).media_for(&inc), Some(("attach-sdp".into(), "push-leg".into())));
        let none = json!({ "callInvitation": { "links": {} } });
        assert_eq!(attached_from(&none, &inc).media_for(&inc), None);
        inc.offer = "push-sdp".into();
        assert_eq!(attached_from(&none, &inc).media_for(&inc), Some(("push-sdp".into(), "push-leg".into())));
    }

    #[test]
    fn a_group_video_push_rings() {
        let mut p = payload();
        p["conversationInvitation"]["isMultiParty"] = json!(true);
        let inc = Incoming::of(&json!({ "evt": 109, "gp": b64(p.to_string().as_bytes()) })).expect("rings");
        assert!(inc.group && inc.video);
        assert_eq!(inc.call_id, "call-1");
    }

    #[test]
    fn a_video_modality_marks_the_call_video() {
        let mut p = payload();
        p["callNotification"]["callModalities"] = json!(["Audio", "Video"]);
        let inc = Incoming::of(&json!({ "evt": 107, "gp": b64(p.to_string().as_bytes()) })).expect("rings");
        assert!(inc.video && !inc.group);
    }

    #[test]
    fn cp_decodes_as_zlib_raw_deflate_and_gzip() {
        for packed in [zlib(&payload()), deflate(&payload()), gzip(&payload())] {
            let inc = Incoming::of(&json!({ "evt": 107, "cp": b64(&packed) })).expect("rings");
            assert_eq!(inc.call_id, "call-1");
        }
    }

    #[test]
    fn other_events_do_not_ring() {
        assert!(Incoming::of(&json!({ "evt": 115, "gp": b64(payload().to_string().as_bytes()) })).is_none());
        assert!(Incoming::read(&json!({ "evt": 115, "gp": b64(payload().to_string().as_bytes()) })).is_none());
        assert!(Incoming::read(&json!({ "gp": "x" })).is_none());
    }

    #[test]
    fn a_call_event_that_cannot_be_read_says_why_in_a_fixed_phrase() {
        let hostile = "https://evil.example/?token=abc";
        let mut no_links = payload();
        no_links["callNotification"].as_object_mut().expect("notification").remove("links");
        let over_limit = json!({ "callNotification": { "links": {}, "pad": "x".repeat(2 << 20) } });
        let cases = [
            (json!({ "evt": 107 }), "no call payload"),
            (json!({ "evt": 109, "gp": "x".repeat(1_400_001) }), "call payload too large"),
            (json!({ "evt": 107, "gp": hostile }), "payload is not base64"),
            (json!({ "evt": 107, "gp": b64(&[0xff, 0xfe, 0xfd]) }), "payload is not text"),
            (json!({ "evt": 109, "gp": b64(hostile.as_bytes()) }), "payload is not json"),
            (json!({ "evt": 107, "cp": b64(&[0xff; 16]) }), "payload does not inflate"),
            (json!({ "evt": 107, "cp": b64(&zlib(&over_limit)) }), "payload is not json"),
            (json!({ "evt": 107, "gp": b64(no_links.to_string().as_bytes()) }), "payload has no call links"),
        ];
        for (body, why) in cases {
            assert_eq!(Incoming::read(&body).expect("a call event").err(), Some(why), "{why}");
            assert!(Incoming::of(&body).is_none());
        }
    }

    #[test]
    fn a_compressed_payload_is_read_up_to_one_mebibyte_and_not_beyond() {
        let padded = |n: usize| {
            let mut p = payload();
            p["pad"] = json!("x".repeat(n));
            p
        };
        for pack in [zlib, deflate, gzip] {
            let inside = pack(&padded(900_000));
            let beyond = pack(&padded(1_100_000));
            assert!(Incoming::of(&json!({ "evt": 107, "cp": b64(&inside) })).is_some());
            assert!(Incoming::of(&json!({ "evt": 107, "cp": b64(&beyond) })).is_none());
        }
        assert!(notification_payload(&json!({ "evt": 107, "cp": b64(&[1, 2, 3]) })).is_err());
    }

    #[test]
    fn the_answer_of_the_device_that_accepted() {
        let mut early = EarlyAnswers::default();
        assert_eq!(early.of_acceptance("phone", ""), "");
        early.add("desktop", "sdp desktop");
        early.add("phone", "sdp phone");
        assert_eq!(early.of_acceptance("desktop", ""), "sdp desktop");
        assert_eq!(early.of_acceptance("server", "sdp server"), "sdp server", "its own answer first");
        assert_eq!(early.of_acceptance("unknown", ""), "sdp phone", "else the latest");
    }

    #[test]
    fn registration_is_due_after_forty_minutes_and_not_again_within_a_minute_of_a_try() {
        let t0 = Instant::now();
        assert!(!registration_due(t0, t0, t0 + Duration::from_secs(39 * 60)));
        assert!(registration_due(t0, t0, t0 + Duration::from_secs(40 * 60 + 1)));
        let tried = t0 + Duration::from_secs(41 * 60);
        assert!(!registration_due(t0, tried, tried + Duration::from_secs(59)));
        assert!(registration_due(t0, tried, tried + Duration::from_secs(61)));
    }

    type Seen = Arc<std::sync::Mutex<Vec<String>>>;

    /// A local Trouter: every connection is told `https://s/v4/f/<n>/` as its surl; `kill` drops the current one.
    pub(crate) struct LocalTrouter {
        url: String,
        uris: Seen,
        pub(crate) frames: Seen,
        kill: Arc<tokio::sync::Notify>,
    }

    async fn next_text(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Option<String> {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return Some(t.as_str().to_string()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    #[allow(clippy::result_large_err)]
    pub(crate) async fn local_trouter() -> LocalTrouter {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request as Req, Response as Resp};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/v4/a", listener.local_addr().expect("addr"));
        let (uris, frames): (Seen, Seen) = Default::default();
        let kill = Arc::new(tokio::sync::Notify::new());
        let (u, f, k) = (uris.clone(), frames.clone(), kill.clone());
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((tcp, _)) = listener.accept().await {
                n += 1;
                let u = u.clone();
                let seen = move |req: &Req, resp: Resp| -> Result<Resp, ErrorResponse> {
                    u.lock().expect("uris").push(req.uri().to_string());
                    Ok(resp)
                };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, seen).await else { continue };
                let (frames, kill) = (f.clone(), k.clone());
                tokio::spawn(async move {
                    let _ = ws.send(Message::Text("1::".into())).await;
                    if next_text(&mut ws).await.is_none() {
                        return;
                    }
                    let connected = format!(r#"5:1::{{"name":"trouter.connected","args":[{{"surl":"https://s/v4/f/{n}/"}}]}}"#);
                    let _ = ws.send(Message::Text(connected.into())).await;
                    loop {
                        tokio::select! {
                            _ = kill.notified() => return,
                            t = next_text(&mut ws) => {
                                let Some(t) = t else { return };
                                if let Frame::Event { ack: Some(id), .. } = parse_frame(&t) {
                                    let _ = ws.send(Message::Text(format!("6:::{id}+[]").into())).await;
                                }
                                frames.lock().expect("frames").push(t);
                            }
                        }
                    }
                });
            }
        });
        LocalTrouter { url, uris, frames, kill }
    }

    /// A local registrar: answers every POST with `status` (0: closes the connection without an answer, a registrar that
    /// is down) and keeps the Skype token header and the JSON body of each. While `hold`, a request is kept and not
    /// answered until `release`.
    pub(crate) struct LocalRegistrar {
        pub(crate) url: String,
        status: Arc<std::sync::atomic::AtomicU16>,
        seen: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        gate: Arc<tokio::sync::watch::Sender<bool>>,
    }

    impl LocalRegistrar {
        pub(crate) fn count(&self) -> usize {
            self.seen.lock().expect("seen").len()
        }

        pub(crate) fn hold(&self) {
            self.gate.send_replace(false);
        }

        pub(crate) fn release(&self) {
            self.gate.send_replace(true);
        }

        pub(crate) fn set(&self, status: u16) {
            self.status.store(status, std::sync::atomic::Ordering::SeqCst);
        }

        fn last(&self) -> (String, Value) {
            self.seen.lock().expect("seen").last().cloned().expect("a registration")
        }
    }

    pub(crate) async fn local_registrar(status: u16) -> LocalRegistrar {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/v1/registrar", listener.local_addr().expect("addr"));
        let status = Arc::new(std::sync::atomic::AtomicU16::new(status));
        let seen: Arc<std::sync::Mutex<Vec<(String, Value)>>> = Default::default();
        let gate = Arc::new(tokio::sync::watch::channel(true).0);
        let (st, sn, gt) = (status.clone(), seen.clone(), gate.clone());
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let (st, sn, gt) = (st.clone(), sn.clone(), gt.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = tcp.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let header = |name: &str| {
                        head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
                    };
                    let length: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                    while buf.len() < head_end + length {
                        let Ok(n) = tcp.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
                    sn.lock().expect("seen").push((header("x-skypetoken").unwrap_or_default(), body));
                    let _ = gt.subscribe().wait_for(|open| *open).await;
                    let code = st.load(std::sync::atomic::Ordering::SeqCst);
                    if code == 0 {
                        return;
                    }
                    let _ = tcp.write_all(format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await;
                });
            }
        });
        LocalRegistrar { url, status, seen, gate }
    }

    fn quick() -> Timing {
        Timing {
            ping: Duration::from_millis(100),
            silence: Duration::from_millis(300),
            backoff: vec![Duration::from_millis(10)],
            connect: Duration::from_secs(2),
        }
    }

    fn local_account() -> Account {
        Account {
            token: "tok-1".into(),
            oid: "o".into(),
            name: "Test".into(),
            tenant: "t".into(),
            region: "emea".into(),
            partition: "emea03".into(),
            gtms: Map::new(),
        }
    }

    pub(crate) type Started = (Endpoint, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>);

    pub(crate) async fn started(t: &LocalTrouter, r: &LocalRegistrar) -> R<Started> {
        Endpoint::start_with(local_account(), &t.url, r.url.clone(), quick()).await
    }

    /// `started` on a socket that is declared silent after a minute, not after 300 ms: for the tests of the worker, which are not
    /// about silence or a reconnect and must not meet one because the host starved the runtime for a moment. The tests of the
    /// socket itself (`trouter.rs`, this file) keep `quick`.
    pub(crate) async fn started_calm(t: &LocalTrouter, r: &LocalRegistrar) -> R<Started> {
        Endpoint::start_with(local_account(), &t.url, r.url.clone(), Timing { silence: Duration::from_secs(60), ..quick() }).await
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..80 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("not in 2 s: {what}");
    }

    /// One look of a worker's tick at `now` (a simulated clock): registers when due; whether it did.
    async fn tick(e: &Endpoint, now: Instant) -> bool {
        let due = e.registration_due_at(now);
        if due {
            let _ = e.register_at(now).await;
        }
        due
    }

    async fn reconnected(links: &mut mpsc::UnboundedReceiver<Link>) {
        loop {
            let link = tokio::time::timeout(Duration::from_secs(2), links.recv()).await.expect("a link in time").expect("link channel");
            if matches!(link, Link::Up { reconnected: true, .. }) {
                return;
            }
        }
    }

    #[tokio::test]
    async fn the_endpoint_registers_at_once_with_the_surl_of_its_socket() {
        let (t, r) = (local_trouter().await, local_registrar(200).await);
        let (e, _requests, _links) = started(&t, &r).await.expect("started");
        assert_eq!(r.count(), 1);
        let (token, body) = r.last();
        assert_eq!(token, "tok-1");
        assert_eq!(body["transports"]["TROUTER"][0]["path"], "https://s/v4/f/1/");
        assert_eq!(body["transports"]["TROUTER"][0]["ttl"], 3600);
        assert_eq!(body["registrationId"], e.registration.as_str());
        assert!(t.uris.lock().expect("uris")[0].contains(&format!("epid={}", e.registration)));
        assert!(!e.registration_due_now());
    }

    #[tokio::test]
    async fn a_failed_first_registration_closes_the_trouter_and_keeps_epid_and_ttl() {
        let (t, r) = (local_trouter().await, local_registrar(500).await);
        let err = started(&t, &r).await.err().expect("start fails");
        assert!(crate::agent::text_of(&err).contains("registrar 500"));
        until("the socket got 0::", || t.frames.lock().expect("frames").iter().any(|f| f == "0::")).await;
        let (_, body) = r.last();
        assert_eq!(body["transports"]["TROUTER"][0]["ttl"], 3600);
        let epid = body["registrationId"].as_str().expect("registration id").to_string();
        assert!(t.uris.lock().expect("uris")[0].contains(&format!("epid={epid}")));
    }

    #[tokio::test]
    async fn a_reconnect_registers_the_new_surl_and_a_failure_retries_in_a_minute_though_the_last_success_is_recent() {
        let (t, r) = (local_trouter().await, local_registrar(200).await);
        let (e, _requests, mut links) = started(&t, &r).await.expect("started");
        let registration = e.registration.clone();
        t.kill.notify_one();
        reconnected(&mut links).await;
        assert_eq!(e.trouter.surl(), "https://s/v4/f/2/");
        let base = Instant::now();
        let at = |s: u64| base + Duration::from_secs(s);
        r.set(500);
        assert!(e.register_at(base).await.is_err());
        assert_eq!(r.count(), 2);
        for s in 1..=59 {
            assert!(!tick(&e, at(s)).await, "no request {s} s after a failure");
        }
        assert_eq!(r.count(), 2);
        assert!(tick(&e, at(61)).await, "retried after a minute");
        assert_eq!(r.count(), 3);
        for s in 62..=120 {
            assert!(!tick(&e, at(s)).await, "no request {s} s, 59 s after the second failure");
        }
        assert_eq!(r.count(), 3);
        r.set(200);
        assert!(tick(&e, at(122)).await);
        assert_eq!(r.count(), 4);
        let (token, body) = r.last();
        assert_eq!(token, "tok-1");
        assert_eq!(body["transports"]["TROUTER"][0]["path"], "https://s/v4/f/2/");
        assert_eq!((body["transports"]["TROUTER"][0]["ttl"].clone(), body["registrationId"].clone()), (json!(3600), json!(registration)));
        assert_eq!(e.registration, registration);
        assert!(!tick(&e, at(123)).await);
        assert!(!e.registration_due_at(at(122 + 39 * 60)));
        assert!(e.registration_due_at(at(122 + 40 * 60 + 1)));
    }

    #[tokio::test]
    async fn a_failed_renewal_is_retried_after_a_minute_and_the_current_token_is_sent() {
        let (t, r) = (local_trouter().await, local_registrar(200).await);
        let (e, _requests, _links) = started(&t, &r).await.expect("started");
        e.set_token("tok-2");
        let base = Instant::now();
        let at = |s: u64| base + Duration::from_secs(s);
        assert!(!tick(&e, at(39 * 60)).await);
        r.set(500);
        let due = 40 * 60 + 1;
        assert!(tick(&e, at(due)).await);
        assert_eq!(r.count(), 2);
        assert_eq!(r.last().0, "tok-2");
        for s in due + 1..=due + 59 {
            assert!(!tick(&e, at(s)).await);
        }
        assert_eq!(r.count(), 2);
        r.set(200);
        assert!(tick(&e, at(due + 61)).await);
        assert_eq!(r.count(), 3);
        assert!(!e.registration_due_at(at(due + 61 + 39 * 60)));
    }

    #[tokio::test]
    async fn an_unreachable_registrar_is_retried_after_a_minute_though_the_last_success_is_recent() {
        let (t, r) = (local_trouter().await, local_registrar(200).await);
        let (e, _requests, _links) = started(&t, &r).await.expect("started");
        let base = Instant::now();
        let at = |s: u64| base + Duration::from_secs(s);
        r.set(0);
        let err = e.register_at(base).await.expect_err("no answer");
        assert_eq!(crate::agent::text_of(&err), "registrar unreachable");
        assert_eq!(r.count(), 2);
        for s in 1..=59 {
            assert!(!tick(&e, at(s)).await, "no request {s} s after a failure");
        }
        assert_eq!(r.count(), 2);
        assert!(tick(&e, at(61)).await, "retried after a minute");
        assert_eq!(r.count(), 3);
        r.set(200);
        assert!(tick(&e, at(122)).await);
        assert_eq!(r.count(), 4);
        assert!(!tick(&e, at(123)).await);
        assert!(!e.registration_due_at(at(122 + 39 * 60)));
        assert!(e.registration_due_at(at(122 + 40 * 60 + 1)));
    }

    #[test]
    fn a_media_renegotiation_is_read_wherever_the_offer_sits() {
        let url = "https://s/callAgent/c/ab12cd34/call/mediaRenegotiation/";
        let body = json!({ "mediaRenegotiation": { "mediaContent": { "blob": "v=0\r\n", "newOffer": true, "isTwoPartyToMultiPartyEscalation": true }, "links": { "mediaAnswer": "https://c/a", "rejection": "https://c/r" } } });
        let expected = Event::MediaRenegotiation {
            sdp: "v=0\r\n".into(),
            new_offer: true,
            escalation: true,
            links: [("mediaAnswer".into(), "https://c/a".into()), ("rejection".into(), "https://c/r".into())].into(),
        };
        assert!(event_of(&Request::arriving(1, 0, url, &body.to_string())) == expected, "the offer under its usual key");
        let elsewhere = json!({ "other": { "mediaContent": { "blob": "v=0\r\n", "newOffer": true, "escalationOccurring": true }, "links": { "mediaAnswer": "https://c/a", "rejection": "https://c/r" } } });
        assert!(event_of(&Request::arriving(1, 0, url, &elsewhere.to_string())) == expected, "the offer under another key");
        let flags = |m: Value| match event_of(&Request::arriving(1, 0, url, &json!({ "k": { "mediaContent": m } }).to_string())) {
            Event::MediaRenegotiation { new_offer, escalation, links, .. } => (new_offer, escalation, links.is_empty()),
            _ => panic!("not a renegotiation"),
        };
        assert_eq!(flags(json!({ "newOffer": true })), (true, false, true), "a new offer alone");
        assert_eq!(flags(json!({ "escalationOccurring": true })), (false, true, true), "an escalation alone");
        assert_eq!(flags(json!({ "isTwoPartyToMultiPartyEscalation": true })), (false, true, true), "the other escalation key alone");
        assert_eq!(flags(json!({ "newOffer": "true", "escalationOccurring": 1 })), (false, false, true), "flags that are not booleans are off");
        assert!(event_of(&Request::arriving(1, 0, url, r#"{"k":{"links":{"mediaAnswer":"https://c/a"}}}"#)) == Event::Other("mediaRenegotiation".into()), "no offer");
    }

    #[test]
    fn the_retarget_completion_and_the_acknowledgement_are_events_and_the_acknowledgement_names_its_tag() {
        let completion = |body: &str| event_of(&Request::arriving(2, 0, "https://s/callAgent/c/ab12cd34/call/retargetCompletion/", body));
        assert_eq!(completion(r#"{"retargetCompleted":{"code":0}}"#), Event::Retarget { code: Some(0) });
        assert_eq!(completion(r#"{"retargetCompleted":{"code":1}}"#), Event::Retarget { code: Some(1) });
        for body in [r#"{"retargetCompleted":{}}"#, r#"{"retargetCompleted":{"code":"0"}}"#, r#"{"retargetCompleted":{"code":0.5}}"#, r#"{"retargetCompleted":{"code":null}}"#, "{}", "not json"] {
            assert_eq!(completion(body), Event::Retarget { code: None }, "no usable code");
        }
        let a = Request::arriving(3, 0, "https://s/callAgent/c/ab12cd34/call/mediaAcknowledgement/", r#"{"links":{"callLeg":"https://l"}}"#);
        assert_eq!(event_of(&a), Event::MediaAcknowledgement { tag: "ab12cd34".into(), links: [("callLeg".into(), "https://l".into())].into() });
        let other_tag = Request::arriving(4, 0, "https://s/callAgent/c/ef56ab78/call/mediaAcknowledgement/", "{}");
        assert_eq!(event_of(&other_tag), Event::MediaAcknowledgement { tag: "ef56ab78".into(), links: BTreeMap::new() }, "the tag is the one of its own callback");
        assert_eq!(event_of(&Request::arriving(5, 0, "https://s/call/mediaAcknowledgement/", "{}")), Event::Other("mediaAcknowledgement".into()));
        assert_eq!(callback_tag("https://s/v4/f/1/callAgent/c/ab12cd34/call/x/"), Some("ab12cd34".into()));
        assert_eq!(callback_tag("https://s/v4/f/1/callAgent/c/ab12cd34/call/x/?a=b"), Some("ab12cd34".into()));
        assert_eq!((callback_tag("https://s/other/"), callback_tag("https://s/callAgent/c"), callback_tag("https://s/callAgent//t/x")), (None, None, None));
    }

    #[test]
    fn links_must_be_https_and_only_tests_reach_loopback() {
        assert!(link_ok("https://x.example/y") && !link_ok("http://evil.example/y") && !link_ok("ftp://x/y") && !link_ok(""));
        assert!(link_ok("http://127.0.0.1:4567/y"), "the test services of this module");
        for hostile in ["http://127.0.0.1/y", "http://127.0.0.1:/y", "http://127.0.0.1:45x7/y", "http://127.0.0.1:4567@evil.example/y", "http://localhost:4567/y", "http://127.0.0.2:4567/y"] {
            assert!(!link_ok(hostile), "not a loopback test service");
        }
    }

    /// A local listener that reads one request, answers `200 {}` and returns its head and body text.
    async fn capture_post() -> (String, tokio::task::JoinHandle<(String, String)>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/reply", listener.local_addr().expect("addr"));
        let seen = tokio::spawn(async move {
            let (mut tcp, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.expect("a request in time").expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let n = tcp.read(&mut chunk).await.expect("read");
                assert!(n > 0, "request closed");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let length: usize = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok())).unwrap_or(0);
            while buf.len() < head_end + length {
                let n = tcp.read(&mut chunk).await.expect("read");
                assert!(n > 0, "request closed");
                buf.extend_from_slice(&chunk[..n]);
            }
            let _ = tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
            (head, String::from_utf8_lossy(&buf[head_end..head_end + length]).to_string())
        });
        (url, seen)
    }

    fn header_of(head: &str, name: &str) -> Option<String> {
        head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
    }

    #[tokio::test]
    async fn the_answer_and_the_rejection_are_posted_with_their_reply_links_and_no_token() {
        let (t, r) = (local_trouter().await, local_registrar(200).await);
        let (e, _requests, _links) = started(&t, &r).await.expect("started");
        let c = Conversation::joined("chain-1", "part-1", Map::new());
        let (url, seen) = capture_post().await;
        let ack = e.link("call/mediaAcknowledgement");
        assert_eq!(c.answer_renegotiation(&e, &url, "v=0\r\n", "LEG1", &ack).await.expect("posted"), 200);
        let (head, body) = seen.await.expect("captured");
        let v: Value = serde_json::from_str(&body).expect("json");
        let content = &v["mediaAnswer"]["mediaContent"];
        assert!(content["blob"] == "v=0\r\n", "the answer is the blob");
        assert_eq!((content["contentType"].as_str(), content["mediaLegId"].as_str()), (Some("application/sdp-ngc-1.0"), Some("LEG1")));
        assert!(v["mediaAnswer"]["links"]["mediaAcknowledgement"] == ack.as_str() && ack.ends_with("/call/mediaAcknowledgement/"), "the minted acknowledgement link");
        assert!(v["mediaAnswer"]["sender"]["endpointId"] == e.endpoint_id.as_str(), "the endpoint of this client");
        assert!(v["mediaAnswer"]["sender"]["participantId"] == "part-1" && v["mediaAnswer"]["callModalities"] == json!(["Audio"]), "participant and modality");
        assert_eq!(header_of(&head, "x-microsoft-skype-chain-id").as_deref(), Some("chain-1"));
        assert!(header_of(&head, "content-type").is_some_and(|h| h.contains("application/json")), "json content type");
        assert!(!body.contains(&e.token()), "no token in the body");
        for failure in [Failure::Glare, Failure::AnswerError] {
            let (url, seen) = capture_post().await;
            assert_eq!(c.reject_renegotiation(&e, &url, failure).await.expect("posted"), 200);
            let (head, body) = seen.await.expect("captured");
            let v: Value = serde_json::from_str(&body).expect("json");
            let f = &v["mediaNegotiationFailure"];
            let expected = match failure {
                Failure::Glare => (491, 3118, "NegotiationIsInProgress"),
                Failure::AnswerError => (488, 3102, "CallEndReasonMediaAnswerError"),
            };
            assert_eq!((f["code"].as_i64(), f["subCode"].as_i64(), f["phrase"].as_str()), (Some(expected.0), Some(expected.1), Some(expected.2)));
            assert!(f["sender"]["endpointId"] == e.endpoint_id.as_str(), "the endpoint of this client");
            assert!(v["debugContent"]["callId"] == "chain-1" && v["debugContent"]["endpointId"] == e.endpoint_id.as_str(), "the ids of the call");
            assert_eq!(header_of(&head, "x-microsoft-skype-chain-id").as_deref(), Some("chain-1"));
            assert!(!body.contains(&e.token()), "no token in the body");
        }
        assert!(c.answer_renegotiation(&e, "http://evil.example/a", "v=0\r\n", "LEG1", &ack).await.is_err(), "no answer to a link that is not https");
        assert!(c.reject_renegotiation(&e, "", Failure::Glare).await.is_err(), "no rejection without a link");
        let mut kinds: Vec<_> = CallLinks::new(&e).invitation.keys().cloned().collect();
        kinds.sort();
        assert_eq!(kinds, ["acceptance", "end", "mediaAnswer", "progress", "redirection"], "the invitation links of create_body do not change");
    }

    const ROSTER: &str = "https://s/roster/1/";

    /// An endpoint on a local Trouter and registrar, and a local conversation service to call.
    struct Rig {
        e: Endpoint,
        svc: MeetingService,
        trouter: LocalTrouter,
        links: mpsc::UnboundedReceiver<Link>,
        _requests: mpsc::UnboundedReceiver<Request>,
        _registrar: LocalRegistrar,
    }

    async fn rig() -> Rig {
        let (trouter, registrar) = (local_trouter().await, local_registrar(200).await);
        let (e, requests, links) = started(&trouter, &registrar).await.expect("started");
        Rig { e, svc: MeetingService::start().await, trouter, links, _requests: requests, _registrar: registrar }
    }

    fn ids() -> Target {
        Target::Ids { thread: THREAD.into(), tenant: TENANT.into(), organizer: ORGANIZER.into(), data: None }
    }

    fn code() -> Target {
        Target::Code { code: "123456789012".into(), passcode: Some("abc123".into()) }
    }

    fn resolved() -> Resolved {
        Resolved { thread: Some(THREAD.into()), tenant: TENANT.into(), organizer: ORGANIZER.into(), data: json!({ "meetingCode": "123456789012", "passcode": "abc123" }) }
    }

    fn subscribed(controller: &str) -> Subscribed {
        Subscribed { conversation: Conversation::joined("chain-1", "part-1", Map::new()), controller: controller.into(), roster: Value::Null, thread: None }
    }

    #[test]
    fn a_roster_update_is_an_event_with_its_body() {
        let body = delta(3, &[(OWN, member("Sam", 1))]);
        let url = "https://s/callAgent/c/ab12cd34/conversation/rosterUpdate/";
        assert_eq!(event_of(&Request::arriving(1, 0, url, &body.to_string())), Event::Roster(body));
        assert_eq!(event_of(&Request::arriving(2, 0, url, "not json")), Event::Roster(Value::Null), "an unreadable body is a null roster");
    }

    #[tokio::test]
    async fn the_join_body_is_the_create_body_of_a_call_with_the_meeting_and_the_endpoint_state_in_it_and_the_create_body_is_unchanged() {
        let r = rig().await;
        let links = CallLinks::new(&r.e);
        let join = join_body(&r.e, &links, ROSTER, "part-1", &resolved(), "OFFER", "LEG1");
        let create = create_body(&r.e, &links, "part-1", &[], "OFFER", "LEG1");
        assert_eq!((join["conversationRequest"]["suppressDialout"].clone(), join["participants"]["to"].clone()), (json!(true), json!([])));
        assert_eq!(create["conversationRequest"]["suppressDialout"], false);
        assert_eq!(join["groupChat"], json!({ "threadId": THREAD, "messageId": "0" }));
        assert_eq!(join["meetingInfo"], json!({ "organizerId": ORGANIZER, "tenantId": TENANT }));
        assert_eq!(join["meetingData"], resolved().data);
        assert_eq!(join["endpointState"]["endpointStateSequenceNumber"], 2);
        assert_eq!((join["callInvitation"]["mediaContent"]["blob"].as_str(), join["callInvitation"]["mediaContent"]["mediaLegId"].as_str()), (Some("OFFER"), Some("LEG1")));
        assert_eq!(join["callInvitation"]["links"], json!(links.invitation));
        assert_eq!(join["conversationRequest"]["links"], json!(links.conversation));
        assert_eq!(join["conversationRequest"]["roster"]["rosterUpdate"], ROSTER, "the roster link of the caller");
        assert_eq!((create["groupChat"].clone(), create["meetingInfo"].clone(), create["meetingData"].clone()), (Value::Null, Value::Null, Value::Null));
        assert!(create.get("endpointState").is_none(), "the create body has no endpoint state");
        assert!(create["conversationRequest"]["roster"]["rosterUpdate"].as_str().is_some_and(|l| l.ends_with("/conversation/rosterUpdate/")));
        let mut patched = join.clone();
        patched["conversationRequest"]["suppressDialout"] = json!(false);
        patched["conversationRequest"]["roster"]["rosterUpdate"] = create["conversationRequest"]["roster"]["rosterUpdate"].clone();
        for field in ["groupChat", "meetingInfo", "meetingData"] {
            patched[field] = Value::Null;
        }
        patched.as_object_mut().expect("body").remove("endpointState");
        assert_eq!(patched, create, "nothing else of the create body is touched");
    }

    #[tokio::test]
    async fn resolve_returns_the_target_and_the_roster_only_conversation() {
        let r = rig().await;
        r.svc.answer("/conversations#resolve", 201, &r.svc.conversation_answer());
        let links = CallLinks::new(&r.e);
        let found = resolve_meeting(&r.e, &r.svc.url("/conversations"), &links, ROSTER, "chain-1", "part-1", &code()).await.unwrap_or_else(|e| panic!("resolved: {e}"));
        assert_eq!((found.target.thread.as_deref(), found.target.tenant.as_str(), found.target.organizer.as_str()), (Some(THREAD), TENANT, ORGANIZER));
        assert_eq!(found.target.data["meetingCode"], "123456789012");
        assert_eq!((found.resolver.chain.as_str(), found.resolver.participant.as_str()), ("chain-1", "part-1"));
        assert_eq!(found.resolver.links["leave"], r.svc.url("/resolver/leave").as_str());
        let seen = r.svc.seen("/conversations");
        assert_eq!(seen.len(), 1);
        assert_eq!(header_of(&seen[0].head, "x-microsoft-skype-chain-id").as_deref(), Some("chain-1"));
        assert_eq!(header_of(&seen[0].head, "x-microsoft-skype-client").as_deref(), Some(CLIENT));
        assert_eq!(header_of(&seen[0].head, "ms-teams-partition").as_deref(), Some("emea03"));
        assert_eq!(header_of(&seen[0].head, "x-skypetoken").as_deref(), Some("tok-1"));
        let body: Value = serde_json::from_str(&seen[0].body).expect("json");
        assert_eq!((body["meetingData"]["meetingCode"].as_str(), body["groupChat"].clone()), (Some("123456789012"), Value::Null));
        assert_eq!(body["conversationRequest"]["roster"]["rosterUpdate"], ROSTER);
        assert!(!seen[0].body.contains("tok-1"), "no token in the body");
    }

    #[tokio::test]
    async fn subscribe_returns_the_controller_the_links_the_roster_and_the_thread_of_the_answer() {
        let r = rig().await;
        r.svc.answer("/conversations#subscribe", 201, &r.svc.subscribed_answer());
        let links = CallLinks::new(&r.e);
        let sub = subscribe_meeting(&r.e, &r.svc.url("/conversations"), &links, ROSTER, "chain-1", "part-1", &ids()).await.unwrap_or_else(|e| panic!("subscribed: {e}"));
        assert_eq!(sub.controller, r.svc.url("/controller"));
        assert_eq!((sub.conversation.chain.as_str(), sub.conversation.participant.as_str()), ("chain-1", "part-1"));
        assert_eq!(sub.conversation.links["leave"], r.svc.url("/subscription/leave").as_str());
        assert_eq!(sub.conversation.links["notificationLinks"], r.svc.url("/subscription/notify").as_str());
        assert_eq!(sub.roster, r.svc.subscribed_answer()["roster"]);
        assert_eq!(sub.thread.as_deref(), Some(THREAD));
        let body: Value = serde_json::from_str(&r.svc.seen("/conversations")[0].body).expect("json");
        assert_eq!(body["groupChat"], json!({ "threadId": THREAD, "messageId": "0" }));
        assert_eq!(body["meetingInfo"], json!({ "organizerId": ORGANIZER, "tenantId": TENANT }));
    }

    #[tokio::test]
    async fn a_meeting_with_a_lobby_in_front_hides_its_thread_and_is_joined_by_its_code() {
        let r = rig().await;
        let mut answer = r.svc.conversation_answer();
        answer["activeModalities"] = Value::Null;
        r.svc.answer("/conversations#resolve", 200, &answer);
        let links = CallLinks::new(&r.e);
        let found = resolve_meeting(&r.e, &r.svc.url("/conversations"), &links, ROSTER, "chain-1", "part-1", &code()).await.unwrap_or_else(|e| panic!("resolved: {e}"));
        assert!(found.target.thread.is_none());
        let body = join_body(&r.e, &links, ROSTER, "part-1", &found.target, "OFFER", "LEG1");
        assert!(body["groupChat"].is_null());
        assert_eq!(body["meetingData"], json!({ "meetingCode": "123456789012", "passcode": "abc123" }));
        assert_eq!(body["meetingInfo"], json!({ "organizerId": ORGANIZER, "tenantId": TENANT }));
        assert_eq!(body["endpointState"], subscribe_body(&r.e.me("part-1"), ROSTER, &links.conversation, &ids())["endpointState"]);
    }

    #[tokio::test]
    async fn join_merges_the_links_of_the_answer_over_the_subscribed_ones() {
        let r = rig().await;
        r.svc.answer("/conversations#subscribe", 201, &r.svc.subscribed_answer());
        r.svc.answer("/controller", 200, &r.svc.joined_answer(true));
        let links = CallLinks::new(&r.e);
        let sub = subscribe_meeting(&r.e, &r.svc.url("/conversations"), &links, ROSTER, "chain-1", "part-sub-5", &ids()).await.unwrap_or_else(|e| panic!("subscribed: {e}"));
        let joined = join_meeting(&r.e, &sub, &links, ROSTER, &resolved(), "OFFER", "LEG1").await.unwrap_or_else(|e| panic!("joined: {e}"));
        assert_eq!(joined.conversation.links["leave"], r.svc.url("/joined/leave").as_str(), "an answer link replaces");
        assert_eq!(joined.conversation.links["notificationLinks"], r.svc.url("/subscription/notify").as_str(), "a link only the subscription had stays");
        assert_eq!(joined.conversation.links["updateEndpointState"], r.svc.url("/joined/state").as_str());
        assert_eq!((joined.conversation.chain.as_str(), joined.conversation.participant.as_str()), ("chain-1", "part-sub-5"));
        assert_eq!(joined.conversation.media_leg, "LEG1", "the leg of the join body");
        assert_eq!(joined.roster, r.svc.joined_answer(true)["roster"]);
        let seen = r.svc.seen("/controller");
        assert_eq!(seen.len(), 1);
        let body: Value = serde_json::from_str(&seen[0].body).expect("json");
        assert_eq!(body["callInvitation"]["mediaContent"]["mediaLegId"], "LEG1");
        assert_eq!(body["conversationRequest"]["roster"]["rosterUpdate"], ROSTER);
        assert_eq!(header_of(&seen[0].head, "x-microsoft-skype-chain-id").as_deref(), Some("chain-1"));
        assert_eq!(body["participants"]["from"]["participantId"], "part-sub-5", "the participant of the subscription");
    }

    #[tokio::test]
    async fn failures_say_why_in_a_known_stage_and_never_with_the_body() {
        let r = rig().await;
        let links = CallLinks::new(&r.e);
        let (conversations, controller) = (r.svc.url("/conversations"), r.svc.url("/controller"));
        let sub = subscribed(&controller);
        let secret = json!({ "error": "SECRET-BODY token=abc" });
        let refused = |what: &str, stage: &str, text: String| {
            assert_eq!(text, what, "{stage}");
            assert!(!text.contains("SECRET"), "{stage}: no body in an error");
        };
        for status in [404u16, 403, 500] {
            for key in ["/conversations", "/controller"] {
                r.svc.answer(key, status, &secret);
            }
            let text = resolve_meeting(&r.e, &conversations, &links, ROSTER, "c", "p", &code()).await.err().expect("refused").to_string();
            refused(&format!("meeting resolve {status}"), "resolve", text);
            let text = subscribe_meeting(&r.e, &conversations, &links, ROSTER, "c", "p", &ids()).await.err().expect("refused").to_string();
            refused(&format!("meeting subscribe {status}"), "subscribe", text);
            let text = join_meeting(&r.e, &sub, &links, ROSTER, &resolved(), "OFFER", "LEG1").await.err().expect("refused").to_string();
            refused(&format!("meeting join {status}"), "join", text);
        }
        r.svc.answer("/conversations", 200, &json!({}));
        let text = resolve_meeting(&r.e, &conversations, &links, ROSTER, "c", "p", &code()).await.err().expect("no target").to_string();
        assert_eq!(text, "meeting not found");
        let text = subscribe_meeting(&r.e, &conversations, &links, ROSTER, "c", "p", &ids()).await.err().expect("no controller").to_string();
        assert_eq!(text, "meeting not found");
        let gone = "http://127.0.0.1:1/x";
        let text = resolve_meeting(&r.e, gone, &links, ROSTER, "c", "p", &code()).await.err().expect("unreachable").to_string();
        assert_eq!(text, "meeting resolve unreachable");
        let text = subscribe_meeting(&r.e, gone, &links, ROSTER, "c", "p", &ids()).await.err().expect("unreachable").to_string();
        assert_eq!(text, "meeting subscribe unreachable");
        let text = join_meeting(&r.e, &subscribed(gone), &links, ROSTER, &resolved(), "OFFER", "LEG1").await.err().expect("unreachable").to_string();
        assert_eq!(text, "meeting join unreachable");
        let plain = "http://evil.example/x";
        let text = resolve_meeting(&r.e, plain, &links, ROSTER, "c", "p", &code()).await.err().expect("no link").to_string();
        assert_eq!(text, "no meeting link");
        let text = subscribe_meeting(&r.e, plain, &links, ROSTER, "c", "p", &ids()).await.err().expect("no link").to_string();
        assert_eq!(text, "no meeting link");
        let text = join_meeting(&r.e, &subscribed(plain), &links, ROSTER, &resolved(), "OFFER", "LEG1").await.err().expect("no link").to_string();
        assert_eq!(text, "no meeting link");
    }

    #[tokio::test]
    async fn a_leave_before_the_admission_carries_the_cancel_code_and_leave_is_the_ordinary_leave() {
        let r = rig().await;
        r.svc.answer("/leave", 200, &json!({}));
        let c = Conversation::joined("chain-1", "part-1", [("leave".to_string(), json!(r.svc.url("/leave")))].into_iter().collect());
        c.leave(&r.e).await.expect("leave");
        c.leave_as(&r.e, Leave::Hangup).await.expect("hangup");
        c.leave_as(&r.e, Leave::Cancel).await.expect("cancel");
        let seen = r.svc.seen("/leave");
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].body, seen[1].body, "leave_as(Hangup) is leave, byte for byte");
        let (ordinary, cancel): (Value, Value) = (serde_json::from_str(&seen[0].body).expect("json"), serde_json::from_str(&seen[2].body).expect("json"));
        assert_eq!((ordinary["callTransactionEnd"]["code"].as_i64(), ordinary["callTransactionEnd"]["subCode"].as_i64()), (Some(0), Some(0)));
        assert_eq!((cancel["callTransactionEnd"]["code"].as_i64(), cancel["callTransactionEnd"]["subCode"].as_i64()), (Some(487), Some(0)));
        assert_eq!(cancel["callTransactionEnd"]["phrase"], "CallEndReasonLocalUserInitiated");
        let mut same = cancel.clone();
        same["callTransactionEnd"]["code"] = json!(0);
        assert_eq!(same, ordinary, "only the code differs");
        assert_ne!(Leave::Hangup, Leave::Cancel);
    }

    #[tokio::test]
    async fn the_local_service_answers_records_by_path_and_holds_a_path_until_it_is_released() {
        let r = rig().await;
        r.svc.answer("/a", 202, &json!({ "k": 1 }));
        let sent = r.e.http.post(r.svc.url("/a")).body(r#"{"x":1}"#).send().await.expect("answered");
        assert_eq!(sent.status().as_u16(), 202);
        assert_eq!(serde_json::from_str::<Value>(&sent.text().await.expect("text")).expect("json"), json!({ "k": 1 }));
        let unknown = r.e.http.post(r.svc.url("/nothing")).send().await.expect("answered");
        assert_eq!(unknown.status().as_u16(), 404, "a path nobody answers");
        let seen = r.svc.seen("/a");
        assert_eq!((seen.len(), seen[0].body.as_str()), (1, r#"{"x":1}"#));
        assert_eq!(r.svc.seen("/nothing").len(), 1, "an unanswered path is recorded too");
        r.svc.answer("/held", 201, &json!({}));
        r.svc.hold("/held");
        let http = r.e.http.clone();
        let url = r.svc.url("/held");
        let parked = tokio::spawn(async move { http.post(url).send().await.expect("answered").status().as_u16() });
        until("the held request arrived", || !r.svc.seen("/held").is_empty()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!parked.is_finished(), "kept while held");
        r.svc.release("/held");
        assert_eq!(parked.await.expect("task"), 201);
    }

    #[tokio::test]
    async fn the_service_tells_a_resolve_from_a_subscribe_by_the_body_and_a_join_by_its_path() {
        let r = rig().await;
        for (key, which) in [("/conversations#resolve", "resolve"), ("/conversations#subscribe", "subscribe"), ("/controller", "join")] {
            r.svc.answer(key, 200, &json!({ "which": which }));
        }
        let me = r.e.me("p");
        let links = CallLinks::new(&r.e);
        let asked = |url: String, body: Value| {
            let http = r.e.http.clone();
            async move {
                let text = http.post(url).body(body.to_string()).send().await.expect("answered").text().await.unwrap_or_default();
                serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
            }
        };
        let conversations = r.svc.url("/conversations");
        assert_eq!(asked(conversations.clone(), resolve_body(&me, ROSTER, &links.conversation, &code())).await["which"], "resolve");
        assert_eq!(asked(conversations.clone(), subscribe_body(&me, ROSTER, &links.conversation, &ids())).await["which"], "subscribe");
        let join = join_body(&r.e, &links, ROSTER, "p", &resolved(), "OFFER", "LEG1");
        assert_eq!(asked(r.svc.url("/controller"), join.clone()).await["which"], "join");
        assert_eq!(asked(conversations, join).await, Value::Null, "a join body on the conversation path is neither");
    }

    #[tokio::test]
    async fn links_minted_in_a_scope_are_recorded_with_kind_and_scope_and_only_that_scope_accepts_them() {
        let mut r = rig().await;
        let (scope, other) = (r.e.new_scope(), r.e.new_scope());
        let urls = |links: &CallLinks| -> Vec<String> {
            [&links.conversation, &links.invitation, &links.media_controller].iter().flat_map(|m| m.values()).map(|u| u.as_str().expect("url").to_string()).collect()
        };
        let all = urls(&CallLinks::in_scope(&r.e, scope));
        assert_eq!(all.len(), 16);
        let acknowledgement = CallLinks::acknowledgement_in(&r.e, scope);
        let acknowledged: Vec<String> = acknowledgement["callAcceptanceAcknowledgement"]["links"].as_object().expect("links").values().map(|u| u.as_str().expect("url").to_string()).collect();
        assert_eq!(acknowledged.len(), 7);
        for url in all.iter().chain(&acknowledged) {
            assert!(r.e.accepts(scope, url), "{url}");
            assert!(!r.e.accepts(other, url), "another scope: {url}");
        }
        r.svc.answer("/notify", 200, &json!({}));
        let links = CallLinks::in_scope(&r.e, scope);
        let c = Conversation::joined("chain-1", "part-1", [("notificationLinks".to_string(), json!(r.svc.url("/notify")))].into_iter().collect()).with_scope(scope);
        c.keep_alive(&r.e, None, &links).await;
        c.keep_alive(&r.e, None, &links).await;
        let rosters: Vec<String> = r
            .svc
            .seen("/notify")
            .iter()
            .map(|s| serde_json::from_str::<Value>(&s.body).expect("json")["roster"]["rosterUpdate"].as_str().expect("roster link").to_string())
            .collect();
        assert_eq!(rosters.len(), 2);
        assert_ne!(rosters[0], rosters[1], "a new roster link each time");
        assert!(rosters.iter().all(|l| r.e.accepts(scope, l) && !r.e.accepts(other, l)));
        r.trouter.kill.notify_one();
        reconnected(&mut r.links).await;
        assert_eq!(r.e.trouter.surl(), "https://s/v4/f/2/");
        let again = urls(&CallLinks::in_scope(&r.e, scope));
        assert!(again.iter().all(|u| u.starts_with("https://s/v4/f/2/") && r.e.accepts(scope, u)), "the links of a second in_scope after a reconnect");
        assert!(all.iter().all(|u| r.e.accepts(scope, u)), "the first ones are still known");
        let elsewhere = r.e.link_in(other, "call/end");
        assert!(r.e.accepts(other, &elsewhere) && !r.e.accepts(scope, &elsewhere), "the tag of a link of another scope is not accepted");
    }

    #[tokio::test]
    async fn a_link_minted_without_a_scope_is_unchanged_and_unrecorded() {
        let r = rig().await;
        let scopes = [r.e.new_scope(), r.e.new_scope()];
        let prefix = format!("{}callAgent/{}/", r.e.trouter.surl(), r.e.agent);
        let plain = r.e.link("call/end");
        let tag = plain.strip_prefix(&prefix).and_then(|rest| rest.strip_suffix("/call/end/")).expect("the shape of a link");
        assert!(tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_hexdigit()), "{tag}");
        let links = CallLinks::new(&r.e);
        let mut kinds: Vec<_> = links.conversation.keys().chain(links.invitation.keys()).chain(links.media_controller.keys()).cloned().collect();
        kinds.sort();
        assert_eq!(kinds.len(), 16);
        let acknowledgement = CallLinks::acknowledgement(&r.e);
        let all: Vec<String> = [&links.conversation, &links.invitation, &links.media_controller]
            .iter()
            .flat_map(|m| m.values())
            .chain(acknowledgement["callAcceptanceAcknowledgement"]["links"].as_object().expect("links").values())
            .map(|u| u.as_str().expect("url").to_string())
            .chain(std::iter::once(plain))
            .collect();
        for url in &all {
            assert!(url.starts_with(&prefix), "{url}");
            for scope in scopes {
                assert!(!r.e.accepts(scope, url), "unrecorded: {url}");
            }
        }
        assert_eq!(links.conversation["conversationEnd"].as_str().map(|u| u.ends_with("/conversation/conversationEnd/")), Some(true));
        assert_eq!(links.invitation["acceptance"].as_str().map(|u| u.ends_with("/call/acceptance/")), Some(true));
    }

    #[tokio::test]
    async fn retiring_a_scope_forgets_its_tags() {
        let r = rig().await;
        let (scope, other) = (r.e.new_scope(), r.e.new_scope());
        let (mine, theirs) = (r.e.link_in(scope, "call/end"), r.e.link_in(other, "call/end"));
        assert!(r.e.accepts(scope, &mine) && r.e.accepts(other, &theirs));
        r.e.retire(scope);
        assert!(!r.e.accepts(scope, &mine), "forgotten");
        assert!(r.e.accepts(other, &theirs), "another scope is untouched");
        r.e.retire(scope);
        assert!(!r.e.accepts(scope, &r.e.link_in(scope, "call/end")), "a link minted after the retire is not recorded");
        let bound = r.e.new_scope();
        let first = r.e.link_in(bound, "conversation/rosterUpdate");
        let end = r.e.link_in(bound, "call/end");
        let rosters: Vec<String> = (0..300).map(|_| r.e.link_in(bound, "conversation/rosterUpdate")).collect();
        assert!(!r.e.accepts(bound, &first), "the oldest of the kind goes first");
        assert!(r.e.accepts(bound, &end), "a kind with one link keeps it");
        assert!(rosters[298..].iter().all(|l| r.e.accepts(bound, l)), "the newest two stay");
        assert_eq!(rosters.iter().filter(|l| r.e.accepts(bound, l)).count(), 255, "256 entries in a scope, the other kind included");
        let full = r.e.new_scope();
        let progress: Vec<String> = (0..2).map(|_| r.e.link_in(full, "call/progress")).collect();
        let ends: Vec<String> = (0..254).map(|_| r.e.link_in(full, "call/end")).collect();
        let newest = r.e.link_in(full, "call/progress");
        assert!(progress.iter().chain(&ends[1..]).chain([&newest]).all(|l| r.e.accepts(full, l)), "a kind with two links keeps both when the scope is full of others");
        assert!(!r.e.accepts(full, &ends[0]), "the oldest link of another kind goes instead");
        let kept = |links: &[String]| links.iter().filter(|l| r.e.accepts(full, l)).count();
        assert_eq!(kept(&progress) + kept(&ends) + usize::from(r.e.accepts(full, &newest)), 256, "the scope still holds 256 entries");
    }

    #[tokio::test]
    async fn the_kind_of_a_callback_is_its_last_two_segments_and_a_wrong_kind_is_refused() {
        let r = rig().await;
        let scope = r.e.new_scope();
        let roster = r.e.link_in(scope, "conversation/rosterUpdate");
        let tag = callback_tag(&roster).expect("a tag");
        let prefix = format!("{}callAgent/{}/{tag}/", r.e.trouter.surl(), r.e.agent);
        assert!(r.e.accepts(scope, &roster));
        assert!(r.e.accepts(scope, &format!("{roster}?a=b")), "the query is not part of the kind");
        assert!(!r.e.accepts(scope, &format!("{prefix}call/end/")), "the tag of a conversation/rosterUpdate link on a call/end URL");
        assert!(!r.e.accepts(scope, &format!("{prefix}rosterUpdate/")), "one segment is not a kind");
        assert!(!r.e.accepts(scope, &format!("{}conversation/rosterUpdate/", r.e.trouter.surl())), "a URL without a tag");
        assert!(!r.e.accepts(scope, "https://s/callAgent/c/"), "a URL with an agent only");
        assert!(!r.e.accepts(scope, ""));
    }
}
