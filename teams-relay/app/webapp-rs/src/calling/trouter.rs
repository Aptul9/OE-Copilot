//! Trouter, the push channel of Teams (cmd-trouter.js of Teams web): a socket.io 0.9 websocket that carries the
//! requests of the call controller to this client, and the registrar entry that tells Teams where this endpoint is.
//! Frames: "1::" connected, "2::" heartbeat (echoed), "5:id[+]::{name, args}" events (a + wants an ack "6:::id+[...]"),
//! "3:::{id, method, url, headers, body}" requests, answered with "3:::{id, status, headers, body}", "0::" close.
//! A supervisor task owns the socket and connects again, with the same epid, when it ends, goes silent or is refused.

use super::{Fail, R};
use futures_util::stream::SplitStream;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// The version the Teams web build of the pinned artifacts reports (tc of the connect URL).
const CLIENT_VERSION: &str = "2026.40.01.1";

/// A request of the service to this client, with what its answer needs.
#[derive(Clone, Debug)]
pub struct Request {
    pub id: u64,
    pub method: String,
    pub url: String,
    pub headers: Map<String, Value>,
    /// the body, gunzipped where X-Microsoft-Skype-Content-Encoding says gzip
    pub body: String,
    /// the socket that delivered it: an answer only goes out on that socket
    pub generation: u64,
    received: Instant,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v.as_str())
    }

    /// The last named segment of the path (progress, acceptance, rosterUpdate...).
    pub fn name(&self) -> &str {
        self.url.split('?').next().unwrap_or("").trim_end_matches('/').rsplit('/').next().unwrap_or("")
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
impl Request {
    /// A request of the socket `generation`, as the worker's tests have the service send one.
    pub(super) fn arriving(id: u64, generation: u64, url: &str, body: &str) -> Request {
        Request { id, method: "POST".into(), url: url.into(), headers: Map::new(), body: body.into(), generation, received: Instant::now() }
    }
}

/// The body of a request: base64 of gzip when the service says so.
pub fn decode_body(body: &str, gzip: bool) -> R<String> {
    if !gzip {
        return Ok(body.to_string());
    }
    use base64::Engine;
    use std::io::Read;
    let bytes = base64::engine::general_purpose::STANDARD.decode(body.trim()).map_err(|e| Fail::Other(format!("trouter body: {e}")))?;
    let mut out = String::new();
    flate2::read::GzDecoder::new(&bytes[..]).take(4 << 20).read_to_string(&mut out).map_err(|e| Fail::Other(format!("trouter body: {e}")))?;
    Ok(out)
}

/// The answer to a request: the request id, its status, MS-CV one level down, the trouter-request echoed, the time it
/// took (trouter-client cd, ms).
pub fn answer_frame(req: &Request, status: u16, body: &str) -> String {
    let mut headers = Map::new();
    if let Some(cv) = req.header("MS-CV") {
        headers.insert("MS-CV".into(), json!(format!("{cv}.0")));
    }
    if let Some(tr) = req.header("trouter-request") {
        headers.insert("trouter-request".into(), json!(tr));
    }
    headers.insert("trouter-client".into(), json!(json!({ "cd": req.received.elapsed().as_millis() as u64 }).to_string()));
    format!("3:::{}", json!({ "id": req.id, "status": status, "headers": headers, "body": body }))
}

/// What a frame of the socket is.
#[derive(Debug, PartialEq)]
pub enum Frame {
    Connect,
    Heartbeat,
    Close,
    /// an event: its id when it wants an ack, its name, its first argument
    Event {
        ack: Option<String>,
        name: String,
        arg: Value,
    },
    Request(Value),
    Ack,
    Other,
}

pub fn parse_frame(data: &str) -> Frame {
    let mut parts = data.splitn(4, ':');
    let kind = parts.next().unwrap_or("");
    let id = parts.next().unwrap_or("");
    let _endpoint = parts.next();
    let payload = parts.next().unwrap_or("");
    match kind {
        "0" => Frame::Close,
        "1" => Frame::Connect,
        "2" => Frame::Heartbeat,
        "3" => serde_json::from_str(payload).map(Frame::Request).unwrap_or(Frame::Other),
        "5" => {
            let v: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let name = v["name"].as_str().unwrap_or("").to_string();
            let arg = v["args"].as_array().and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
            Frame::Event { ack: id.strip_suffix('+').map(String::from), name, arg }
        }
        "6" => Frame::Ack,
        _ => Frame::Other,
    }
}

/// The clocks of the supervisor; a parameter so tests run in milliseconds.
#[derive(Clone, Debug)]
pub struct Timing {
    /// between two pings
    pub ping: Duration,
    /// without any frame for this long, counted from the last one whatever the ping, a socket is replaced
    pub silence: Duration,
    /// the wait before each new attempt, the last step repeating
    pub backoff: Vec<Duration>,
    /// the whole of one connect: socket, authentication, trouter.connected
    pub connect: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            ping: Duration::from_secs(30),
            silence: Duration::from_secs(100),
            backoff: [1, 2, 4, 8, 16, 30].map(Duration::from_secs).to_vec(),
            connect: Duration::from_secs(20),
        }
    }
}

/// A state change of the connection: a socket is up (again), or lost with the wait before the next attempt.
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Up { surl: String, reconnected: bool },
    Lost { reason: String, retry_in: Duration },
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Why a socket or an attempt ended; its reason never carries a token, a link or a body.
enum Failure {
    Closed,
    Silent,
    Unauthorized,
    Error(String),
}

impl Failure {
    fn reason(&self) -> String {
        match self {
            Failure::Closed => "closed".into(),
            Failure::Silent => "silent".into(),
            Failure::Unauthorized => "unauthorized".into(),
            Failure::Error(s) => format!("error: {}", s.chars().take(80).collect::<String>()),
        }
    }
}

/// A socket error as a fixed summary: the text of the library error is not passed on.
fn failure_of(e: &WsError) -> Failure {
    match e {
        WsError::ConnectionClosed | WsError::AlreadyClosed | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => Failure::Closed,
        WsError::Io(io) => Failure::Error(format!("io {:?}", io.kind())),
        WsError::Http(r) => Failure::Error(format!("http {}", r.status().as_u16())),
        WsError::Protocol(_) => Failure::Error("protocol".into()),
        _ => Failure::Error("websocket".into()),
    }
}

/// The URL of the socket: wss for https, ws for http, the port kept.
pub fn socket_url(base: &url::Url, epid: &str, now_ms: u128) -> String {
    let scheme = if base.scheme() == "http" { "ws" } else { "wss" };
    let host = base.host_str().unwrap_or("");
    let port = base.port().map(|p| format!(":{p}")).unwrap_or_default();
    let tc = json!({ "cv": CLIENT_VERSION, "ua": "SkypeSpaces", "hr": "", "v": CLIENT_VERSION }).to_string();
    format!(
        "{scheme}://{host}{port}/v4/c?tc={}&timeout=40&epid={epid}&ccid=&cor_id=undefined&con_num={now_ms}_1",
        tc.replace('"', "%22").replace(' ', "%20").replace('{', "%7B").replace('}', "%7D")
    )
}

/// One socket up to trouter.connected: 1:: first, then the authentication, then the surl.
async fn connect_once(base: &url::Url, epid: &str, token: &str, timing: &Timing) -> Result<(Socket, String), Failure> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let ws_url = socket_url(base, epid, now);
    let auth = json!({ "name": "user.authenticate", "args": [{ "headers": { "X-Skypetoken": token, "X-MS-Migration": "True" } }] });
    let attempt = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(ws_url.as_str()).await.map_err(|e| failure_of(&e))?;
        loop {
            let t = match socket.next().await {
                Some(Ok(Message::Text(t))) => t,
                Some(Ok(Message::Close(_))) | None => return Err(Failure::Closed),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(failure_of(&e)),
            };
            match parse_frame(t.as_str()) {
                Frame::Connect => socket.send(Message::Text(format!("5:::{auth}").into())).await.map_err(|e| failure_of(&e))?,
                Frame::Close => return Err(Failure::Closed),
                Frame::Event { name, arg, .. } if name == "trouter.connected" => {
                    let surl = arg["surl"].as_str().filter(|s| s.starts_with("https://")).ok_or_else(|| Failure::Error("connected without surl".into()))?;
                    return Ok((socket, surl.to_string()));
                }
                Frame::Event { name, .. } if name == "trouter.unauthorized" => return Err(Failure::Unauthorized),
                Frame::Event { name, .. } if name == "trouter.error" => return Err(Failure::Error("trouter.error".into())),
                _ => {}
            }
        }
    };
    tokio::time::timeout(timing.connect, attempt).await.unwrap_or_else(|_| Err(Failure::Error("connect timed out".into())))
}

fn read_token(token: &RwLock<String>) -> String {
    token.read().map(|t| t.clone()).unwrap_or_default()
}

/// Frames queued for the writer of one socket; a socket that lets more pile up is replaced.
const WRITE_BACKLOG: usize = 256;

/// A socket as the supervisor uses it, a trait so that tests can supply their own.
trait Wire: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send + 'static {}

impl<T> Wire for T where T: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send + 'static {}

/// What the supervisor and the handle share: the socket answers go to, and the ids of the frames sent.
struct Shared {
    current: Mutex<Current>,
    next: AtomicU64,
    ended: AtomicBool,
}

/// The socket now: its generation, its writer (none between two sockets), the signal that its queue overflowed, the surl it
/// connected with.
struct Current {
    generation: u64,
    out: Option<mpsc::Sender<String>>,
    backlog: Arc<Notify>,
    surl: String,
}

impl Shared {
    fn current(&self) -> std::sync::MutexGuard<'_, Current> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ping(&self) -> String {
        format!("5:{}+::{}", self.next.fetch_add(1, Ordering::Relaxed), json!({ "name": "ping" }))
    }
}

/// The connection to Trouter: a supervisor task owns the socket and connects again when it is lost.
pub struct Trouter {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
}

/// A socket that reached trouter.connected, with the token it authenticated with.
struct Ready<S> {
    socket: S,
    surl: String,
    token: String,
}

/// A socket in service: what the supervisor reads and writes.
struct Session<S> {
    read: SplitStream<S>,
    out: mpsc::Sender<String>,
    backlog: Arc<Notify>,
    writer: tokio::task::JoinHandle<Option<Failure>>,
}

enum End {
    Stopped,
    Lost(Failure),
}

struct Supervisor {
    base: url::Url,
    epid: String,
    token: Arc<RwLock<String>>,
    timing: Timing,
    shared: Arc<Shared>,
    requests: mpsc::UnboundedSender<Request>,
    links: mpsc::UnboundedSender<Link>,
    stop: watch::Receiver<bool>,
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|v| *v).await;
}

/// Queues a frame for the writer; a writer that is `WRITE_BACKLOG` frames behind ends the socket.
fn push(out: &mpsc::Sender<String>, frame: String) -> Result<(), Failure> {
    match out.try_send(frame) {
        Err(mpsc::error::TrySendError::Full(_)) => Err(Failure::Error("write backlog".into())),
        _ => Ok(()),
    }
}

/// Writes the queue to the socket; None at its end, the failure when a write fails or takes longer than `deadline`.
async fn writer<W: Sink<Message, Error = WsError> + Unpin>(mut write: W, mut queue: mpsc::Receiver<String>, deadline: Duration) -> Option<Failure> {
    while let Some(f) = queue.recv().await {
        let close = f == "0::";
        match tokio::time::timeout(deadline, write.send(Message::Text(f.into()))).await {
            Err(_) => return Some(Failure::Error("write stalled".into())),
            Ok(Err(e)) => return Some(failure_of(&e)),
            Ok(Ok(())) if close => break,
            Ok(Ok(())) => {}
        }
    }
    let _ = tokio::time::timeout(deadline, write.close()).await;
    None
}

impl Supervisor {
    async fn run(mut self, first: Ready<Socket>) {
        let mut pending = Some(first);
        let mut generation = 0u64;
        let mut step = 0usize;
        // the token the service refused: it is not sent again, the supervisor waits for another one
        let mut refused: Option<String> = None;
        loop {
            let (failure, used) = match pending.take() {
                Some(ready) => {
                    generation += 1;
                    step = 0;
                    refused = None;
                    let used = ready.token.clone();
                    let session = self.install(ready, generation);
                    if generation > 1 {
                        let surl = self.shared.current().surl.clone();
                        let _ = self.links.send(Link::Up { surl, reconnected: true });
                    }
                    match self.session(session, generation).await {
                        End::Stopped => break,
                        End::Lost(f) => (f, used),
                    }
                }
                None => {
                    let used = read_token(&self.token);
                    let attempt = tokio::select! {
                        r = connect_once(&self.base, &self.epid, &used, &self.timing) => r,
                        _ = stopped(&mut self.stop) => break,
                    };
                    match attempt {
                        Ok((socket, surl)) => {
                            pending = Some(Ready { socket, surl, token: used });
                            continue;
                        }
                        Err(f) => (f, used),
                    }
                }
            };
            if matches!(failure, Failure::Unauthorized) {
                refused = Some(used);
            }
            let wait = self.timing.backoff.get(step.min(self.timing.backoff.len().saturating_sub(1))).copied().unwrap_or(Duration::from_secs(1));
            step += 1;
            let _ = self.links.send(Link::Lost { reason: failure.reason(), retry_in: wait });
            if self.sleep(wait).await {
                break;
            }
            if let Some(r) = &refused {
                if self.token_changed(r).await {
                    break;
                }
                refused = None;
            }
        }
        self.shared.current().out = None;
        self.shared.ended.store(true, Ordering::Relaxed);
    }

    /// True when the supervisor was stopped meanwhile.
    async fn sleep(&mut self, d: Duration) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(d) => false,
            _ = stopped(&mut self.stop) => true,
        }
    }

    /// Waits until the token is not the refused one any more; true when stopped first.
    async fn token_changed(&mut self, refused: &str) -> bool {
        let poll = self.timing.backoff.first().copied().unwrap_or(Duration::from_secs(1)).min(Duration::from_millis(250));
        while read_token(&self.token) == refused {
            if self.sleep(poll).await {
                return true;
            }
        }
        false
    }

    fn install<S: Wire>(&self, ready: Ready<S>, generation: u64) -> Session<S> {
        let (write, read) = ready.socket.split();
        let (out, queue) = mpsc::channel::<String>(WRITE_BACKLOG);
        let writer = tokio::spawn(writer(write, queue, self.timing.connect));
        let backlog = Arc::new(Notify::new());
        *self.shared.current() = Current { generation, out: Some(out.clone()), backlog: backlog.clone(), surl: ready.surl };
        Session { read, out, backlog, writer }
    }

    /// One socket until it is lost or the supervisor is stopped; a writer that fails or stalls ends it as well.
    async fn session<S: Wire>(&mut self, mut s: Session<S>, generation: u64) -> End {
        let mut tick = tokio::time::interval(self.timing.ping);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        let silence = tokio::time::sleep(self.timing.silence);
        tokio::pin!(silence);
        let end = loop {
            tokio::select! {
                biased;
                _ = stopped(&mut self.stop) => break End::Stopped,
                done = &mut s.writer => break End::Lost(done.ok().flatten().unwrap_or(Failure::Closed)),
                _ = s.backlog.notified() => break End::Lost(Failure::Error("write backlog".into())),
                _ = tick.tick() => {
                    if let Err(f) = push(&s.out, self.shared.ping()) {
                        break End::Lost(f);
                    }
                }
                m = s.read.next() => {
                    silence.as_mut().reset(tokio::time::Instant::now() + self.timing.silence);
                    match m {
                        None | Some(Ok(Message::Close(_))) => break End::Lost(Failure::Closed),
                        Some(Err(e)) => break End::Lost(failure_of(&e)),
                        Some(Ok(Message::Text(t))) => {
                            if let Err(f) = self.on_frame(&s.out, generation, t.as_str()) {
                                break End::Lost(f);
                            }
                        }
                        Some(Ok(_)) => {}
                    }
                }
                _ = &mut silence => break End::Lost(Failure::Silent),
            }
        };
        if matches!(end, End::Stopped) {
            let _ = s.out.try_send("0::".into());
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut s.writer).await;
        }
        self.shared.current().out = None;
        s.writer.abort();
        end
    }

    /// A frame of the socket: answered where it asks for it, a request passed on; Err when the socket is over.
    fn on_frame(&self, out: &mpsc::Sender<String>, generation: u64, text: &str) -> Result<(), Failure> {
        match parse_frame(text) {
            Frame::Heartbeat => push(out, "2::".into())?,
            Frame::Close => return Err(Failure::Closed),
            Frame::Event { ack, name, arg } => {
                if name == "trouter.unauthorized" {
                    return Err(Failure::Unauthorized);
                }
                if name == "trouter.message_loss" {
                    let id = self.shared.next.fetch_add(1, Ordering::Relaxed);
                    push(out, format!("5:{id}+::{}", json!({ "name": "trouter.processed_message_loss", "args": [arg] })))?;
                }
                if let Some(id) = ack {
                    push(out, format!("6:::{id}+[]"))?;
                }
            }
            Frame::Request(v) => {
                let headers = v["headers"].as_object().cloned().unwrap_or_default();
                let gzip = headers
                    .iter()
                    .any(|(k, h)| k.eq_ignore_ascii_case("X-Microsoft-Skype-Content-Encoding") && h.as_str().is_some_and(|s| s.eq_ignore_ascii_case("gzip")));
                let body = decode_body(v["body"].as_str().unwrap_or(""), gzip).unwrap_or_default();
                let _ = self.requests.send(Request {
                    id: v["id"].as_u64().unwrap_or(0),
                    method: v["method"].as_str().unwrap_or("").into(),
                    url: v["url"].as_str().unwrap_or("").into(),
                    headers,
                    body,
                    generation,
                    received: Instant::now(),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

impl Trouter {
    /// Connects as endpoint `epid` of the account of the Skype token, which is read again at every attempt; the first
    /// connect is made here and its failure returned. Requests of every socket come out of the first receiver, the
    /// state changes of the connection out of the second. trouter_url: calling_trouterUrl of the discovery
    /// (https://go-eu.trouter.../v4/a).
    pub async fn start(
        trouter_url: &str,
        epid: &str,
        token: Arc<RwLock<String>>,
        timing: Timing,
    ) -> R<(Trouter, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>)> {
        let base = url::Url::parse(trouter_url).map_err(|e| Fail::Other(e.to_string()))?;
        base.host_str().ok_or_else(|| Fail::Other("trouter host".into()))?;
        let used = read_token(&token);
        let (socket, surl) = connect_once(&base, epid, &used, &timing).await.map_err(|f| Fail::Other(format!("trouter: {}", f.reason())))?;
        let shared = Arc::new(Shared {
            current: Mutex::new(Current { generation: 0, out: None, backlog: Arc::new(Notify::new()), surl: surl.clone() }),
            next: AtomicU64::new(1),
            ended: AtomicBool::new(false),
        });
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let (links_tx, links) = mpsc::unbounded_channel();
        let (stop_tx, stop) = watch::channel(false);
        let supervisor = Supervisor { base, epid: epid.to_string(), token, timing, shared: shared.clone(), requests: requests_tx, links: links_tx, stop };
        tokio::spawn(supervisor.run(Ready { socket, surl, token: used }));
        Ok((Trouter { shared, stop: stop_tx }, requests, links))
    }

    /// The base of the callback URLs of this endpoint on the current socket.
    pub fn surl(&self) -> String {
        self.shared.current().surl.clone()
    }

    /// The answer to a request of the service, dropped when its socket is not the current one; a queue that is full
    /// ends that socket.
    pub fn answer(&self, req: &Request, status: u16, body: &str) {
        let current = self.shared.current();
        if current.generation != req.generation {
            return;
        }
        if let Some(out) = &current.out {
            let answer = out.try_send(answer_frame(req, status, body));
            let ping = out.try_send(self.shared.ping());
            if [answer, ping].iter().any(|r| matches!(r, Err(mpsc::error::TrySendError::Full(_)))) {
                current.backlog.notify_one();
            }
        }
    }

    /// Ends the supervisor; the socket gets 0::.
    pub fn close(&self) {
        self.stop.send_replace(true);
    }

    /// Whether the supervisor still runs: false after close.
    pub fn alive(&self) -> bool {
        !*self.stop.borrow() && !self.shared.ended.load(Ordering::Relaxed)
    }
}

impl Drop for Trouter {
    fn drop(&mut self) {
        self.close();
    }
}

/// The registrar entry of this endpoint: where the call controller finds it (the Trouter URL), for an hour.
pub fn registration(endpoint: &str, surl: &str) -> Value {
    json!({
        "clientDescription": { "appId": "SkypeSpacesWeb", "aesKey": "", "languageId": "en-US", "platform": "Chrome", "templateKey": "SkypeSpacesWeb_2.6", "platformUIVersion": "" },
        "registrationId": endpoint,
        "nodeId": "",
        "transports": { "TROUTER": [{ "context": "", "path": surl, "ttl": 3600 }] }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request as Req, Response as Resp};

    #[test]
    fn frames_of_the_socket() {
        assert_eq!(parse_frame("1::"), Frame::Connect);
        assert_eq!(parse_frame("2::"), Frame::Heartbeat);
        let e = parse_frame(r#"5:1::{"name":"trouter.connected","args":[{"surl":"https://x/v4/f/a/"}]}"#);
        assert_eq!(e, Frame::Event { ack: None, name: "trouter.connected".into(), arg: json!({ "surl": "https://x/v4/f/a/" }) });
        let e = parse_frame(r#"5:2+::{"name":"trouter.message_loss","args":[{"droppedIndicators":[]}]}"#);
        assert!(matches!(e, Frame::Event { ack: Some(ref id), .. } if id == "2"));
        assert_eq!(parse_frame(r#"6:::1+[]"#), Frame::Ack);
        assert!(matches!(parse_frame(r#"3:::{"id":7,"method":"POST","url":"/v4/f/a/x/call/progress/","headers":{},"body":"{}"}"#), Frame::Request(_)));
    }

    #[test]
    fn requests_answers_and_gzip_bodies() {
        use base64::Engine;
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(br#"{"callAcceptance":{}}"#).expect("gzip");
        let b64 = base64::engine::general_purpose::STANDARD.encode(gz.finish().expect("gzip"));
        assert_eq!(decode_body(&b64, true).expect("body"), r#"{"callAcceptance":{}}"#);
        let mut headers = Map::new();
        headers.insert("MS-CV".into(), json!("abc.1"));
        headers.insert("trouter-request".into(), json!(r#"{"id":"r"}"#));
        let req = Request {
            id: 9,
            method: "POST".into(),
            url: "/v4/f/a/callAgent/b/80ffddae/call/acceptance/".into(),
            headers,
            body: "{}".into(),
            generation: 0,
            received: Instant::now(),
        };
        assert_eq!(req.name(), "acceptance");
        let f: Value = serde_json::from_str(answer_frame(&req, 200, "x").strip_prefix("3:::").expect("frame")).expect("json");
        assert_eq!((f["id"].clone(), f["status"].clone(), f["body"].clone()), (json!(9), json!(200), json!("x")));
        assert_eq!(f["headers"]["MS-CV"], "abc.1.0");
        assert!(f["headers"]["trouter-client"].as_str().expect("cd").starts_with(r#"{"cd":"#));
        assert_eq!(registration("e", "https://s/")["transports"]["TROUTER"][0]["path"], "https://s/");
    }

    type Ws = WebSocketStream<TcpStream>;
    type Log = Arc<Mutex<Vec<String>>>;

    struct Fake {
        url: String,
        uris: Log,
        tokens: Log,
    }

    /// A local Trouter: `script` gets each connection with its number from 1 and the tokens it authenticated with.
    #[allow(clippy::result_large_err)]
    async fn fake<F, Fut>(script: F) -> Fake
    where
        F: Fn(u32, Ws, Log) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/v4/a", listener.local_addr().expect("addr"));
        let (uris, tokens): (Log, Log) = Default::default();
        let (u, t) = (uris.clone(), tokens.clone());
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((tcp, _)) = listener.accept().await {
                n += 1;
                let u = u.clone();
                let seen = move |req: &Req, resp: Resp| -> Result<Resp, ErrorResponse> {
                    u.lock().expect("uris").push(req.uri().to_string());
                    Ok(resp)
                };
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, seen).await else { continue };
                tokio::spawn(script(n, ws, t.clone()));
            }
        });
        Fake { url, uris, tokens }
    }

    async fn text(ws: &mut Ws) -> Option<String> {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return Some(t.as_str().to_string()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    /// 1::, then the authentication of the client, whose token is recorded.
    async fn handshake(ws: &mut Ws, tokens: &Log) -> bool {
        let _ = ws.send(Message::Text("1::".into())).await;
        let Some(auth) = text(ws).await else { return false };
        let Frame::Event { arg, .. } = parse_frame(&auth) else { return false };
        tokens.lock().expect("tokens").push(arg["headers"]["X-Skypetoken"].as_str().unwrap_or("").to_string());
        true
    }

    async fn connected(ws: &mut Ws, n: u32) {
        let f = format!(r#"5:1::{{"name":"trouter.connected","args":[{{"surl":"https://s/v4/f/{n}/"}}]}}"#);
        let _ = ws.send(Message::Text(f.into())).await;
    }

    /// Answers the pings of the client and records every frame until the socket ends.
    async fn hold(ws: &mut Ws, seen: &Log) {
        while let Some(t) = text(ws).await {
            if let Frame::Event { ack: Some(id), .. } = parse_frame(&t) {
                let _ = ws.send(Message::Text(format!("6:::{id}+[]").into())).await;
            }
            seen.lock().expect("seen").push(t);
        }
    }

    fn request_frame(id: u64) -> Message {
        Message::Text(format!(r#"3:::{{"id":{id},"method":"POST","url":"/v4/f/x/call/progress/","headers":{{}},"body":"{{}}"}}"#).into())
    }

    fn quick() -> Timing {
        Timing {
            ping: Duration::from_millis(100),
            silence: Duration::from_millis(300),
            backoff: vec![Duration::from_millis(10)],
            connect: Duration::from_secs(2),
        }
    }

    fn token(t: &str) -> Arc<RwLock<String>> {
        Arc::new(RwLock::new(t.to_string()))
    }

    async fn link(rx: &mut mpsc::UnboundedReceiver<Link>) -> Link {
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.expect("a link in time").expect("link channel")
    }

    async fn request(rx: &mut mpsc::UnboundedReceiver<Request>) -> Request {
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.expect("a request in time").expect("request channel")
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

    #[tokio::test]
    async fn a_closed_socket_reconnects_with_the_same_epid() {
        let fake = fake(|n, mut ws, tokens| async move {
            if !handshake(&mut ws, &tokens).await {
                return;
            }
            connected(&mut ws, n).await;
            if n == 1 {
                let _ = ws.close(None).await;
            } else {
                hold(&mut ws, &Log::default()).await;
            }
        })
        .await;
        let (t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", token("tok"), quick()).await.expect("start");
        assert_eq!(t.surl(), "https://s/v4/f/1/");
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "closed"));
        assert_eq!(link(&mut links).await, Link::Up { surl: "https://s/v4/f/2/".into(), reconnected: true });
        assert_eq!(t.surl(), "https://s/v4/f/2/");
        let uris = fake.uris.lock().expect("uris");
        assert_eq!(uris.len(), 2);
        assert!(uris.iter().all(|u| u.contains("epid=ep-1&")));
    }

    #[tokio::test]
    async fn a_silent_socket_is_replaced() {
        let fake = fake(|n, mut ws, tokens| async move {
            if !handshake(&mut ws, &tokens).await {
                return;
            }
            connected(&mut ws, n).await;
            if n == 1 {
                while text(&mut ws).await.is_some() {}
            } else {
                hold(&mut ws, &Log::default()).await;
            }
        })
        .await;
        let (_t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", token("tok"), quick()).await.expect("start");
        let t0 = Instant::now();
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "silent"));
        assert!(t0.elapsed() < Duration::from_secs(1), "silence found after {:?}", t0.elapsed());
        assert_eq!(link(&mut links).await, Link::Up { surl: "https://s/v4/f/2/".into(), reconnected: true });
    }

    #[tokio::test]
    async fn an_answer_to_a_request_of_an_old_socket_is_dropped() {
        let frames = Log::default();
        let seen = frames.clone();
        let fake = fake(move |n, mut ws, tokens| {
            let seen = seen.clone();
            async move {
                if !handshake(&mut ws, &tokens).await {
                    return;
                }
                connected(&mut ws, n).await;
                let _ = ws.send(request_frame(u64::from(n) * 11)).await;
                if n == 1 {
                    let _ = ws.close(None).await;
                } else {
                    hold(&mut ws, &seen).await;
                }
            }
        })
        .await;
        let (t, mut requests, mut links) = Trouter::start(&fake.url, "ep-1", token("tok"), quick()).await.expect("start");
        let old = request(&mut requests).await;
        assert_eq!((old.id, old.generation), (11, 1));
        assert!(matches!(link(&mut links).await, Link::Lost { .. }));
        assert!(matches!(link(&mut links).await, Link::Up { .. }));
        let new = request(&mut requests).await;
        assert_eq!((new.id, new.generation), (22, 2));
        t.answer(&old, 200, "old");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!frames.lock().expect("frames").iter().any(|f| f.starts_with("3:::")));
        t.answer(&new, 200, "new");
        until("the answer of the new socket", || frames.lock().expect("frames").iter().any(|f| f.starts_with("3:::"))).await;
        let sent = frames.lock().expect("frames").iter().find(|f| f.starts_with("3:::")).cloned().expect("answer");
        let v: Value = serde_json::from_str(&sent[4..]).expect("json");
        assert_eq!((v["id"].clone(), v["body"].clone()), (json!(22), json!("new")));
    }

    #[tokio::test]
    async fn unauthorized_is_reported_and_the_new_token_is_used() {
        let fake = fake(|n, mut ws, tokens| async move {
            if !handshake(&mut ws, &tokens).await {
                return;
            }
            match n {
                1 => {
                    connected(&mut ws, n).await;
                    let _ = ws.close(None).await;
                }
                2 => {
                    let _ = ws.send(Message::Text(r#"5:::{"name":"trouter.unauthorized"}"#.into())).await;
                    let _ = ws.close(None).await;
                }
                _ => {
                    connected(&mut ws, n).await;
                    hold(&mut ws, &Log::default()).await;
                }
            }
        })
        .await;
        let shared = token("old");
        let (_t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", shared.clone(), quick()).await.expect("start");
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "closed"));
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "unauthorized"));
        *shared.write().expect("token") = "new".into();
        assert!(matches!(link(&mut links).await, Link::Up { reconnected: true, .. }));
        assert_eq!(*fake.tokens.lock().expect("tokens"), ["old", "old", "new"]);
    }

    #[tokio::test]
    async fn the_first_connect_failure_is_returned() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/v4/a", listener.local_addr().expect("addr"));
        drop(listener);
        assert!(Trouter::start(&url, "ep-1", token("tok"), quick()).await.is_err());
    }

    #[tokio::test]
    async fn close_sends_the_close_frame_and_ends_the_supervisor() {
        let frames = Log::default();
        let seen = frames.clone();
        let fake = fake(move |n, mut ws, tokens| {
            let seen = seen.clone();
            async move {
                if handshake(&mut ws, &tokens).await {
                    connected(&mut ws, n).await;
                    hold(&mut ws, &seen).await;
                }
            }
        })
        .await;
        let (t, _requests, _links) = Trouter::start(&fake.url, "ep-1", token("tok"), quick()).await.expect("start");
        assert!(t.alive());
        t.close();
        until("0:: on the socket", || frames.lock().expect("frames").iter().any(|f| f == "0::")).await;
        until("the supervisor ended", || !t.alive()).await;
    }

    #[tokio::test]
    async fn close_during_the_backoff_stops_the_reconnect() {
        let fake = fake(|n, mut ws, tokens| async move {
            if handshake(&mut ws, &tokens).await {
                connected(&mut ws, n).await;
                let _ = ws.close(None).await;
            }
        })
        .await;
        let timing = Timing { backoff: vec![Duration::from_secs(5)], ..quick() };
        let (t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", token("tok"), timing).await.expect("start");
        assert!(matches!(link(&mut links).await, Link::Lost { retry_in, .. } if retry_in == Duration::from_secs(5)));
        t.close();
        until("the supervisor ended", || !t.alive()).await;
        assert_eq!(fake.uris.lock().expect("uris").len(), 1);
    }

    #[tokio::test]
    async fn a_dropped_link_receiver_does_not_stop_the_reconnect() {
        let fake = fake(|n, mut ws, tokens| async move {
            if handshake(&mut ws, &tokens).await {
                connected(&mut ws, n).await;
                if n == 1 {
                    let _ = ws.close(None).await;
                } else {
                    hold(&mut ws, &Log::default()).await;
                }
            }
        })
        .await;
        let (t, mut requests, links) = Trouter::start(&fake.url, "ep-1", token("tok"), quick()).await.expect("start");
        drop(links);
        until("the second connection", || fake.uris.lock().expect("uris").len() == 2).await;
        assert!(t.alive() && requests.try_recv().is_err());
    }

    /// A server that refuses the token of its second connection, closes the first and keeps the others.
    async fn refusing() -> Fake {
        fake(|n, mut ws, tokens| async move {
            if !handshake(&mut ws, &tokens).await {
                return;
            }
            match n {
                1 => {
                    connected(&mut ws, n).await;
                    let _ = ws.close(None).await;
                }
                2 => {
                    let _ = ws.send(Message::Text(r#"5:::{"name":"trouter.unauthorized"}"#.into())).await;
                    let _ = ws.close(None).await;
                }
                _ => {
                    connected(&mut ws, n).await;
                    hold(&mut ws, &Log::default()).await;
                }
            }
        })
        .await
    }

    #[tokio::test]
    async fn a_refused_token_waits_for_a_new_one_and_recovers_late() {
        let fake = refusing().await;
        let shared = token("old");
        let (_t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", shared.clone(), quick()).await.expect("start");
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "closed"));
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "unauthorized"));
        // many backoff steps and more than the silence limit: the refused token is neither sent nor reported again
        assert!(tokio::time::timeout(Duration::from_millis(700), links.recv()).await.is_err(), "a link event while the token is refused");
        assert_eq!(fake.uris.lock().expect("uris").len(), 2);
        *shared.write().expect("token") = "new".into();
        assert!(matches!(link(&mut links).await, Link::Up { reconnected: true, .. }));
        assert_eq!(*fake.tokens.lock().expect("tokens"), ["old", "old", "new"]);
    }

    #[tokio::test]
    async fn close_while_waiting_for_a_new_token_stops_the_supervisor() {
        let fake = refusing().await;
        let (t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", token("old"), quick()).await.expect("start");
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "closed"));
        assert!(matches!(link(&mut links).await, Link::Lost { reason, .. } if reason == "unauthorized"));
        t.close();
        until("the supervisor ended", || !t.alive()).await;
        assert_eq!(fake.uris.lock().expect("uris").len(), 2);
    }

    /// A socket the test drives: the peer's frames come from `peer`, and a stalled one never accepts a write.
    struct Pipe {
        peer: mpsc::UnboundedReceiver<Message>,
        stalled: bool,
    }

    impl Stream for Pipe {
        type Item = Result<Message, WsError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.peer.poll_recv(cx).map(|m| m.map(Ok))
        }
    }

    impl Sink<Message> for Pipe {
        type Error = WsError;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            if self.stalled { Poll::Pending } else { Poll::Ready(Ok(())) }
        }

        fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), WsError> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            Poll::Ready(Ok(()))
        }
    }

    fn supervisor(timing: Timing) -> (Supervisor, mpsc::UnboundedReceiver<Request>, watch::Sender<bool>) {
        let shared = Arc::new(Shared {
            current: Mutex::new(Current { generation: 0, out: None, backlog: Arc::new(Notify::new()), surl: String::new() }),
            next: AtomicU64::new(1),
            ended: AtomicBool::new(false),
        });
        let (requests, requests_rx) = mpsc::unbounded_channel();
        let (links, _) = mpsc::unbounded_channel();
        let (stop_tx, stop) = watch::channel(false);
        let base = url::Url::parse("http://127.0.0.1:1/v4/a").expect("url");
        (Supervisor { base, epid: "ep-1".into(), token: token("tok"), timing, shared, requests, links, stop }, requests_rx, stop_tx)
    }

    fn stalled(peer: mpsc::UnboundedReceiver<Message>) -> Ready<Pipe> {
        Ready { socket: Pipe { peer, stalled: true }, surl: "https://s/v4/f/1/".into(), token: "tok".into() }
    }

    /// The peer sends a heartbeat every 5 ms until the test is over.
    fn talker(peer: mpsc::UnboundedSender<Message>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while peer.send(Message::Text("2::".into())).is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }

    #[tokio::test]
    async fn a_stalled_writer_ends_the_socket_while_the_peer_keeps_sending() {
        let timing = Timing { connect: Duration::from_millis(150), silence: Duration::from_secs(60), ..quick() };
        let (mut sup, mut requests, _stop) = supervisor(timing);
        let (peer, rx) = mpsc::unbounded_channel();
        peer.send(request_frame(7)).expect("peer");
        let talking = talker(peer);
        let t0 = Instant::now();
        let session = sup.install(stalled(rx), 1);
        let end = tokio::time::timeout(Duration::from_secs(2), sup.session(session, 1)).await.expect("the session ends");
        assert!(matches!(end, End::Lost(f) if f.reason() == "error: write stalled"));
        assert!(t0.elapsed() < Duration::from_secs(1), "stall found after {:?}", t0.elapsed());
        assert_eq!(request(&mut requests).await.id, 7);
        talking.abort();
    }

    #[tokio::test]
    async fn a_backlog_for_a_stalled_writer_ends_the_socket() {
        let timing = Timing { connect: Duration::from_secs(5), silence: Duration::from_secs(60), ..quick() };
        let (mut sup, _requests, _stop) = supervisor(timing);
        let (peer, rx) = mpsc::unbounded_channel();
        for _ in 0..1000 {
            peer.send(Message::Text("2::".into())).expect("peer");
        }
        let t0 = Instant::now();
        let session = sup.install(stalled(rx), 1);
        let end = tokio::time::timeout(Duration::from_secs(2), sup.session(session, 1)).await.expect("the session ends");
        assert!(matches!(end, End::Lost(f) if f.reason() == "error: write backlog"));
        assert!(t0.elapsed() < Duration::from_secs(1), "backlog found after {:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn close_is_not_blocked_by_a_stalled_writer() {
        let timing = Timing { connect: Duration::from_secs(30), silence: Duration::from_secs(60), ..quick() };
        let (mut sup, _requests, stop) = supervisor(timing);
        let (peer, rx) = mpsc::unbounded_channel();
        let talking = talker(peer);
        let session = tokio::spawn(async move {
            let s = sup.install(stalled(rx), 1);
            sup.session(s, 1).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t0 = Instant::now();
        stop.send_replace(true);
        let end = tokio::time::timeout(Duration::from_secs(3), session).await.expect("the session ends").expect("task");
        assert!(matches!(end, End::Stopped));
        assert!(t0.elapsed() < Duration::from_secs(2), "stopped after {:?}", t0.elapsed());
        talking.abort();
    }

    fn request_of(id: u64, generation: u64) -> Request {
        Request {
            id,
            method: "POST".into(),
            url: "/v4/f/x/call/progress/".into(),
            headers: Map::new(),
            body: String::new(),
            generation,
            received: Instant::now(),
        }
    }

    /// A handle and a session on a stalled socket whose writer holds one frame; the peer stays silent.
    async fn serving(generation: u64) -> (Trouter, tokio::task::JoinHandle<End>, mpsc::UnboundedSender<Message>) {
        let timing = Timing { ping: Duration::from_secs(60), silence: Duration::from_secs(60), connect: Duration::from_secs(30), ..quick() };
        let (mut sup, _requests, stop) = supervisor(timing);
        let trouter = Trouter { shared: sup.shared.clone(), stop };
        let (peer, rx) = mpsc::unbounded_channel();
        let session = tokio::spawn(async move {
            let s = sup.install(stalled(rx), generation);
            sup.session(s, generation).await
        });
        until("the socket is installed", || trouter.shared.current().out.is_some()).await;
        let out = trouter.shared.current().out.clone().expect("writer");
        out.try_send("5:::{}".into()).expect("queue");
        until("the writer holds a frame", || out.capacity() == WRITE_BACKLOG).await;
        (trouter, session, peer)
    }

    /// Fills the queue of the current socket until `left` frames fit.
    fn fill(t: &Trouter, left: usize) {
        let out = t.shared.current().out.clone().expect("writer");
        while out.capacity() > left {
            out.try_send("5:::{}".into()).expect("queue");
        }
    }

    async fn ended_by_backlog(session: tokio::task::JoinHandle<End>) {
        let end = tokio::time::timeout(Duration::from_secs(1), session).await.expect("the session ends at once").expect("task");
        assert!(matches!(end, End::Lost(f) if f.reason() == "error: write backlog"));
    }

    #[tokio::test]
    async fn an_answer_that_does_not_fit_ends_the_socket_at_once() {
        let (t, session, _peer) = serving(1).await;
        fill(&t, 0);
        t.answer(&request_of(5, 1), 200, "x");
        ended_by_backlog(session).await;
    }

    #[tokio::test]
    async fn a_ping_that_does_not_fit_after_an_answer_ends_the_socket_at_once() {
        let (t, session, _peer) = serving(1).await;
        fill(&t, 1);
        t.answer(&request_of(5, 1), 200, "x");
        ended_by_backlog(session).await;
    }

    #[tokio::test]
    async fn an_old_socket_cannot_fill_or_end_the_current_writer() {
        let timing = Timing { ping: Duration::from_secs(60), silence: Duration::from_secs(60), connect: Duration::from_secs(30), ..quick() };
        let (mut sup, _requests, stop) = supervisor(timing);
        let t = Trouter { shared: sup.shared.clone(), stop };
        let (_peer1, rx1) = mpsc::unbounded_channel();
        let first = sup.install(stalled(rx1), 1);
        for _ in 0..WRITE_BACKLOG {
            t.answer(&request_of(1, 1), 200, "x");
        }
        let end = tokio::time::timeout(Duration::from_secs(1), sup.session(first, 1)).await.expect("the first socket ends at once");
        assert!(matches!(end, End::Lost(f) if f.reason() == "error: write backlog"));
        let (_peer2, rx2) = mpsc::unbounded_channel();
        let second = sup.install(stalled(rx2), 2);
        for _ in 0..1000 {
            t.answer(&request_of(1, 1), 200, "x");
        }
        let running = tokio::time::timeout(Duration::from_millis(300), sup.session(second, 2)).await;
        assert!(running.is_err(), "the old socket ended the new one");
        assert_eq!(t.shared.current().out.as_ref().expect("writer").capacity(), WRITE_BACKLOG);
    }

    #[test]
    fn the_default_timing_is_the_one_of_the_design() {
        let t = Timing::default();
        let secs = |d: &[Duration]| d.iter().map(Duration::as_secs).collect::<Vec<_>>();
        assert_eq!((t.ping, t.silence, t.connect), (Duration::from_secs(30), Duration::from_secs(100), Duration::from_secs(20)));
        assert_eq!(secs(&t.backoff), [1, 2, 4, 8, 16, 30]);
    }

    #[tokio::test]
    async fn the_wait_doubles_up_to_the_last_step_and_starts_again_after_a_socket_that_connected() {
        // connection 1 connects and closes, 2 to 4 end before trouter.connected, 5 connects and closes, 6 stays
        let fake = fake(|n, mut ws, tokens| async move {
            if (2..=4).contains(&n) {
                return;
            }
            if !handshake(&mut ws, &tokens).await {
                return;
            }
            connected(&mut ws, n).await;
            if n == 1 || n == 5 {
                let _ = ws.close(None).await;
            } else {
                hold(&mut ws, &Log::default()).await;
            }
        })
        .await;
        let backoff = [10, 20, 40].map(Duration::from_millis).to_vec();
        let timing = Timing { backoff: backoff.clone(), ..quick() };
        let (_t, _requests, mut links) = Trouter::start(&fake.url, "ep-1", token("tok"), timing).await.expect("start");
        let mut waits = vec![];
        let mut up = vec![];
        while up.len() < 2 {
            match link(&mut links).await {
                Link::Lost { retry_in, .. } => waits.push(retry_in),
                Link::Up { surl, reconnected } => up.push((surl, reconnected)),
            }
            if waits.len() > 8 {
                panic!("no second socket after {waits:?}");
            }
        }
        let ms = |n: u64| Duration::from_millis(n);
        // 1 closed: first step; 2, 3, 4 refused: second, third, third again; 5 connected, so 5 closed: first step again
        assert_eq!(waits, [ms(10), ms(20), ms(40), ms(40), ms(10)]);
        assert_eq!(up, [("https://s/v4/f/5/".to_string(), true), ("https://s/v4/f/6/".to_string(), true)]);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_is_counted_from_the_last_frame_and_not_from_the_next_ping() {
        let (mut sup, _requests, _stop) = supervisor(Timing::default());
        let (peer, rx) = mpsc::unbounded_channel();
        let ready = Ready { socket: Pipe { peer: rx, stalled: false }, surl: "https://s/v4/f/1/".into(), token: "tok".into() };
        let session = sup.install(ready, 1);
        let t0 = tokio::time::Instant::now();
        let frame = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(70)).await;
            let _ = peer.send(Message::Text("2::".into()));
            // the peer stays connected and says nothing more
            std::future::pending::<()>().await;
        });
        let end = sup.session(session, 1).await;
        frame.abort();
        assert!(matches!(end, End::Lost(f) if f.reason() == "silent"));
        // the frame at 70 s moves the limit to 170 s; the pings of 30 s would have found it at 180 s
        assert_eq!(t0.elapsed(), Duration::from_secs(170));
    }

    #[tokio::test(start_paused = true)]
    async fn a_socket_without_any_frame_is_silent_after_the_limit_whatever_the_ping() {
        let (mut sup, _requests, _stop) = supervisor(Timing::default());
        let (_peer, rx) = mpsc::unbounded_channel();
        let ready = Ready { socket: Pipe { peer: rx, stalled: false }, surl: "https://s/v4/f/1/".into(), token: "tok".into() };
        let session = sup.install(ready, 1);
        let t0 = tokio::time::Instant::now();
        let end = sup.session(session, 1).await;
        assert!(matches!(end, End::Lost(f) if f.reason() == "silent"));
        assert_eq!(t0.elapsed(), Duration::from_secs(100));
    }

    #[test]
    fn socket_url_keeps_scheme_port_and_epid() {
        let u = socket_url(&url::Url::parse("http://127.0.0.1:4567/v4/a").unwrap(), "ep-1", 42);
        assert!(u.starts_with("ws://127.0.0.1:4567/v4/c?tc="));
        assert!(u.contains("&epid=ep-1&") && u.contains("con_num=42_1"));
        assert!(
            socket_url(&url::Url::parse("https://go-eu.trouter.teams.microsoft.com/v4/a").unwrap(), "e", 1)
                .starts_with("wss://go-eu.trouter.teams.microsoft.com/v4/c?")
        );
    }
}
