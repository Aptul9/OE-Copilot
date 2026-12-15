//! The signaling of a Teams call as the Teams web client does it (calling-pluginless.js, traced 2026-11-15): the
//! endpoint registered on Trouter, the relay of the tenant (ECS MDN_TRAP and its token service), a call created on the
//! conversation service with the offer, the call controller's callbacks on Trouter (progress, acceptance with the
//! answer, end), mute through updateEndpointState, hang-up through leave.

use super::trouter::{Link, Request, Timing, Trouter, registration};
use super::{Fail, R};
use serde_json::{Map, Value, json};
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
    let (udp_host, udp) = match allocating(&fqdn, port("udpPort", 3478)).await {
        Some(a) => (a.ip().to_string(), a.port()),
        None => (fqdn.clone(), port("udpPort", 3478)),
    };
    Ok(Relay {
        fqdn,
        udp_host,
        udp,
        tcp: port("tcpPort", 443),
        username: tok["username"].as_str().unwrap_or("").into(),
        credential: tok["password"].as_str().unwrap_or("").into(),
    })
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
        let e = Endpoint { http, account, registration, endpoint_id: uuid(), agent: uuid(), trouter, registrar, token, registered };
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
        let map =
            |kinds: &[&str], prefix: &str| -> Map<String, Value> { kinds.iter().map(|k| (k.to_string(), json!(e.link(&format!("{prefix}/{k}"))))).collect() };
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
        let links: Map<String, Value> =
            ["mediaRenegotiation", "transfer", "replacement", "balanceUpdate", "retargetCompletion", "controlVideoStreaming", "updateMediaDescriptions"]
                .iter()
                .map(|k| (k.to_string(), json!(e.link(&format!("call/{k}")))))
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
    sequence: std::sync::atomic::AtomicU64,
}

/// A copy for work that outlives the borrow, a keepalive in a task of its own.
impl Clone for Conversation {
    fn clone(&self) -> Self {
        let sequence = std::sync::atomic::AtomicU64::new(self.sequence.load(std::sync::atomic::Ordering::Relaxed));
        Conversation { chain: self.chain.clone(), participant: self.participant.clone(), links: self.links.clone(), sequence }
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
        let mut c = Conversation { chain: uuid(), participant: uuid(), links: Map::new(), sequence: std::sync::atomic::AtomicU64::new(1) };
        let leg = uuid().replace('-', "").to_uppercase();
        let body = create_body(e, links, &c.participant, to, offer, &leg);
        let r = c.headers(e, e.http.post(e.account.gtms("calling_conversationServiceUrl")?)).body(body.to_string()).send().await.map_err(other)?;
        let (status, text) = body_of(r).await;
        if status != 201 && status != 200 {
            return Err(other(format!("call create {status}: {}", crate::agent::cut(&text, 200))));
        }
        let v: Value = serde_json::from_str(&text).map_err(other)?;
        c.links = v["links"].as_object().cloned().unwrap_or_default();
        Ok(c)
    }

    fn link(&self, k: &str) -> R<String> {
        self.links.get(k).and_then(Value::as_str).filter(|u| u.starts_with("https://")).map(String::from).ok_or_else(|| other(format!("no {k} link")))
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
        if !link.starts_with("https://") {
            return Err(other("no mediaAcknowledgement link"));
        }
        // a POST without a body says so: Teams services answer 411 to one without a length
        let r = self.headers(e, e.http.post(link)).header(reqwest::header::CONTENT_LENGTH, "0").send().await.map_err(other)?;
        Ok(r.status().as_u16())
    }

    /// This client leaves the call (a local hang-up).
    pub async fn leave(&self, e: &Endpoint) -> R<()> {
        let body = json!({
            "participants": { "from": e.me(&self.participant) },
            "conversationTransactionEnd": { "reason": "noError", "code": 0, "phrase": "ConversationEndNoModalityConnected" },
            "callTransactionEnd": { "code": 0, "subCode": 0, "phrase": "CallEndReasonLocalUserInitiated", "resultCategories": ["Success"] },
        });
        let status = self.post(e, "leave", body).await?;
        if (200..300).contains(&status) { Ok(()) } else { Err(other(format!("leave {status}"))) }
    }
}

/// The links of the conversation of a call, for its keepalive: the roster link and those of `CallLinks`.
fn conversation_keepalive(e: &Endpoint, c: &Conversation, links: &CallLinks) -> Value {
    json!({ "participants": { "from": e.me(&c.participant) }, "roster": { "type": "Delta", "rosterUpdate": e.link("conversation/rosterUpdate") }, "links": links.conversation })
}

impl Conversation {
    /// A conversation joined from elsewhere (an incoming call): its links and the ids of this client in it.
    pub fn joined(chain: &str, participant: &str, links: Map<String, Value>) -> Conversation {
        Conversation { chain: chain.into(), participant: participant.into(), links, sequence: std::sync::atomic::AtomicU64::new(1) }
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
        self.links.get(k).and_then(Value::as_str).filter(|u| u.starts_with("https://")).map(String::from).ok_or_else(|| other(format!("no {k} link")))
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
        self.call.get(k).and_then(Value::as_str).filter(|u| u.starts_with("https://")).map(String::from).ok_or_else(|| other(format!("no {k} link")))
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
    Other(String),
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
    use super::*;
    use std::time::Instant;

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

    /// A relay server on 127.0.0.1 that answers each Allocate with `code`, naming `alternate` when given; the first
    /// `lost` requests get no answer, as datagrams lost on the way.
    async fn relay_server(code: u16, alternate: Option<std::net::SocketAddr>, lost: usize) -> std::net::SocketAddr {
        use webrtc::stun::addr::AlternateServer;
        use webrtc::stun::attributes::ATTR_ALTERNATE_SERVER;
        use webrtc::stun::error_code::{ErrorCode, ErrorCodeAttribute};
        use webrtc::stun::message::{CLASS_ERROR_RESPONSE, METHOD_ALLOCATE, Message, MessageType, Setter};
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let at = socket.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            let mut seen = 0;
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                seen += 1;
                if seen <= lost {
                    continue;
                }
                let mut req = Message::new();
                req.raw = buf[..n].to_vec();
                req.decode().expect("request");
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
        at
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
}
