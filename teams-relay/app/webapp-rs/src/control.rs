//! The supervisor of the browsers container, reached only through its unix socket in the volume both containers share
//! (src/lib/control.ts): start, stop, wipe and show the accounts, and the directory of the shared Microsoft accounts.

use crate::web::{Error, Res, err};
#[cfg(unix)]
use bytes::Bytes;
#[cfg(unix)]
use http_body_util::{BodyExt, Full};
use serde_json::Value;
use std::time::Duration;

/// Windows has no supervisor to reach.
#[cfg(windows)]
pub async fn call(socket: &str, _method: &str, _path: &str, _body: Option<String>, _wait: Duration) -> Result<(u16, String), String> {
    Err(connect_text(socket, &std::io::ErrorKind::NotFound.into()))
}

/// A request on the socket: status and body, or the error text of the connection.
#[cfg(unix)]
pub async fn call(socket: &str, method: &str, path: &str, body: Option<String>, wait: Duration) -> Result<(u16, String), String> {
    let run = async {
        let stream = tokio::net::UnixStream::connect(socket).await.map_err(|e| connect_text(socket, &e))?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await.map_err(|e| e.to_string())?;
        tokio::task::spawn_local(async move {
            let _ = conn.await;
        });
        let mut b = hyper::Request::builder().method(method).uri(path).header("host", "localhost");
        let data = body.unwrap_or_default();
        if !data.is_empty() {
            b = b.header("content-type", "application/json").header("content-length", data.len().to_string());
        }
        let resp = send.send_request(b.body(Full::new(Bytes::from(data))).map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    };
    match tokio::time::timeout(wait, run).await {
        Ok(r) => r,
        Err(_) => Err(format!("no answer within {} s", wait.as_secs())),
    }
}

/// The text Node gives a failed connect, e.g. "connect ENOENT /run/teamsrelay/control.sock".
fn connect_text(socket: &str, e: &std::io::Error) -> String {
    let code = match e.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        _ => return format!("connect {e} {socket}"),
    };
    format!("connect {code} {socket}")
}

fn detail(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body).ok()?.get("detail")?.as_str().map(String::from)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Start,
    Signin,
    Light,
    Stop,
    Wipe,
    Show,
}

impl Action {
    fn path(self) -> &'static str {
        match self {
            Action::Start => "start",
            Action::Signin => "signin",
            Action::Light => "light",
            Action::Stop => "stop",
            Action::Wipe => "wipe",
            Action::Show => "show",
        }
    }
    fn verb(self) -> &'static str {
        match self {
            Action::Start => "Start",
            Action::Signin => "Open sign-in browser",
            Action::Light => "Start without browser",
            Action::Stop => "Stop",
            Action::Wipe => "Wipe",
            Action::Show => "Show",
        }
    }
}

/// One action on an account; the light start carries the shared account of the slot and its region.
pub async fn post(action: Action, n: i64) -> Res<String> {
    let mut query = String::new();
    if action == Action::Light
        && let Some((account, region)) = crate::appdb::shared_binding(n)?
    {
        query = format!("?{}", crate::js::search_params(&[("shared", &account), ("region", &region)]));
    }
    let socket = crate::config::control_socket();
    match call(&socket, "POST", &format!("/accounts/{n}/{}{query}", action.path()), None, Duration::from_secs(40)).await {
        Ok((status, body)) if (200..300).contains(&status) => Ok(body),
        Ok((status, body)) => {
            Err(err(502, format!("{} of account {n} failed: {}", action.verb(), detail(&body).unwrap_or_else(|| format!("status {status}")))))
        }
        Err(e) => Err(err(503, format!("Browsers container not reachable: {e}"))),
    }
}

pub async fn start(n: i64) -> Res<()> {
    post(Action::Start, n).await.map(drop)
}
pub async fn signin(n: i64) -> Res<()> {
    post(Action::Signin, n).await.map(drop)
}
pub async fn light(n: i64) -> Res<()> {
    post(Action::Light, n).await.map(drop)
}
pub async fn stop(n: i64) -> Res<()> {
    post(Action::Stop, n).await.map(drop)
}
pub async fn wipe(n: i64) -> Res<()> {
    post(Action::Wipe, n).await.map(drop)
}

/// The window of the account to the front of the remote desktop.
pub async fn show(n: i64) -> Res<bool> {
    let body = post(Action::Show, n).await?;
    let text = if body.is_empty() { "{}" } else { &body };
    let v: Value = serde_json::from_str(text).map_err(|e| Error::Internal(format!("show: {e}")))?;
    Ok(v.get("shown") == Some(&Value::Bool(true)))
}

/// The directory of the shared Microsoft accounts of the OE calendar agent, through the supervisor: None for a 404 (no
/// broker, or a supervisor of an earlier release).
pub async fn directory(method: &str, path: &str, body: Option<&Value>) -> Res<Option<Value>> {
    let wait = if path == "/directory/connect" { 180 } else { 50 };
    let socket = crate::config::control_socket();
    match call(&socket, method, path, body.map(crate::js::stringify), Duration::from_secs(wait)).await {
        Ok((404, _)) => Ok(None),
        Ok((200, text)) => serde_json::from_str(&text).map(Some).map_err(|_| err(502, "Shared accounts not reached: not JSON")),
        Ok((status, text)) => Err(err(502, format!("Shared accounts not reached: {}", detail(&text).unwrap_or_else(|| format!("status {status}"))))),
        Err(e) => Err(err(503, format!("Browsers container not reachable: {}", e.replace("no answer within 180 s", "no answer within 50 s")))),
    }
}

pub async fn directory_list() -> Res<Option<Value>> {
    directory("GET", "/directory", None).await
}
pub async fn directory_set(body: &Value) -> Res<Option<Value>> {
    directory("POST", "/directory", Some(body)).await
}
pub async fn directory_report(body: &Value) -> Res<Option<Value>> {
    directory("POST", "/directory/teams", Some(body)).await
}
pub async fn directory_connect(body: &Value) -> Res<Option<Value>> {
    directory("POST", "/directory/connect", Some(body)).await
}

// ---- the one-time handoff of a pasted meeting link (supervisor action join-input)

/// Why a handoff did not go through: the reason word of a 409 (`inactive`, `cap`, `rebound`, `malformed`, `unsupported`,
/// `timeout`, `gone`), a refused body, or a fixed text for the transport. None of them holds anything of the body.
#[derive(Clone, Debug, PartialEq)]
pub enum InputError {
    Refused(&'static str),
    Malformed,
    Transport(&'static str),
}

/// The bounds of a put (the supervisor waits 3 s for the host, then 2 s for the revoke), a revoke and a probe, with the
/// socket IO inside them.
const PUT_BOUND: Duration = Duration::from_secs(6);
const REVOKE_BOUND: Duration = Duration::from_secs(3);
const PROBE_BOUND: Duration = Duration::from_secs(3);

fn reason_of(text: &str) -> &'static str {
    match serde_json::from_str::<Value>(text).ok().as_ref().and_then(|v| v.get("reason")).and_then(Value::as_str) {
        Some("inactive") => "inactive",
        Some("cap") => "cap",
        Some("rebound") => "rebound",
        Some("malformed") => "malformed",
        Some("timeout") => "timeout",
        Some("gone") => "gone",
        _ => "unsupported",
    }
}

/// The failure of the socket as a fixed text: the text of `call` names the socket, never the body.
fn transport_text(e: &str) -> &'static str {
    if e.starts_with("no answer within") {
        "join input not answered"
    } else if e.starts_with("connect") {
        "join input not delivered"
    } else {
        "join input failed"
    }
}

async fn input_call(socket: &str, n: i64, body: &Value, wait: Duration) -> Result<(), InputError> {
    match call(socket, "POST", &format!("/accounts/{n}/join-input"), Some(crate::js::stringify(body)), wait).await {
        Ok((204, _)) => Ok(()),
        Ok((409, text)) => Err(InputError::Refused(reason_of(&text))),
        Ok((400, _)) => Err(InputError::Malformed),
        Ok(_) => Err(InputError::Transport("join input refused")),
        Err(e) => Err(InputError::Transport(transport_text(&e))),
    }
}

pub(crate) fn hex(bytes: usize) -> String {
    crate::agent::random_bytes(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Hands the link of a meeting, in the body of one request and never in a URL, to the light host of slot `n` for the
/// owner and the epoch it was pasted for. Ok only after the host accepted it.
pub async fn join_input(n: i64, id: &str, req: &str, link: &str, owner: &str, epoch: i64) -> Result<(), InputError> {
    join_input_on(&crate::config::control_socket(), n, id, req, link, owner, epoch).await
}

async fn join_input_on(socket: &str, n: i64, id: &str, req: &str, link: &str, owner: &str, epoch: i64) -> Result<(), InputError> {
    let body = serde_json::json!({ "id": id, "req": req, "link": link, "owner": owner, "epoch": epoch });
    input_call(socket, n, &body, PUT_BOUND).await
}

/// Takes the input back: asked after a failure of the caller, answered by nobody that matters.
pub async fn join_revoke(n: i64, id: &str, req: &str) {
    join_revoke_on(&crate::config::control_socket(), n, id, req, REVOKE_BOUND).await
}

async fn join_revoke_on(socket: &str, n: i64, id: &str, req: &str, wait: Duration) {
    let _ = input_call(socket, n, &serde_json::json!({ "id": id, "req": req }), wait).await;
}

type Probe = futures_util::future::Shared<futures_util::future::LocalBoxFuture<'static, bool>>;

/// by socket, slot, owner and epoch
type FlightKey = (String, i64, String, i64);

/// A probe in flight and how many callers wait for it.
struct Flight {
    probe: Probe,
    callers: std::rc::Rc<std::cell::Cell<usize>>,
}

thread_local! {
    static PROBES: std::cell::RefCell<std::collections::HashMap<FlightKey, Flight>> = std::cell::RefCell::default();
}

/// One caller of a flight. When the last one is gone before the flight ended (a bound of its own, a dropped request), the
/// flight is removed with it, so that the next call asks again instead of polling what nobody drives.
struct Caller {
    key: FlightKey,
    callers: std::rc::Rc<std::cell::Cell<usize>>,
}

impl Drop for Caller {
    fn drop(&mut self) {
        self.callers.set(self.callers.get() - 1);
        if self.callers.get() == 0 {
            PROBES.with(|p| {
                let mut flights = p.borrow_mut();
                if flights.get(&self.key).is_some_and(|f| std::rc::Rc::ptr_eq(&f.callers, &self.callers)) {
                    flights.remove(&self.key);
                }
            });
        }
    }
}

/// Whether the light host of slot `n` can join for this owner and epoch now: one request for all the callers that ask
/// while it is in flight, no link, nothing held, nothing revoked or retried.
pub async fn join_probe(n: i64, owner: &str, epoch: i64) -> bool {
    join_probe_on(&crate::config::control_socket(), n, owner, epoch, PROBE_BOUND).await
}

async fn join_probe_on(socket: &str, n: i64, owner: &str, epoch: i64, wait: Duration) -> bool {
    use futures_util::FutureExt;
    let key: FlightKey = (socket.to_string(), n, owner.to_string(), epoch);
    let existing = PROBES.with(|p| p.borrow().get(&key).map(|f| (f.probe.clone(), f.callers.clone())));
    let (probe, callers) = match existing {
        Some(f) => f,
        None => {
            let (k, socket, owner) = (key.clone(), socket.to_string(), owner.to_string());
            let flight: futures_util::future::LocalBoxFuture<'static, bool> = Box::pin(async move {
                let body = serde_json::json!({ "id": hex(16), "req": hex(8), "probe": true, "owner": owner, "epoch": epoch });
                let answer = input_call(&socket, n, &body, wait).await.is_ok();
                PROBES.with(|p| p.borrow_mut().remove(&k));
                answer
            });
            let f = Flight { probe: flight.shared(), callers: std::rc::Rc::default() };
            let made = (f.probe.clone(), f.callers.clone());
            PROBES.with(|p| p.borrow_mut().insert(key.clone(), f));
            made
        }
    };
    callers.set(callers.get() + 1);
    let _caller = Caller { key, callers };
    probe.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{run, temp_dir};
    use crate::supervisor::accounts::tests::{ScriptedHost, accounts_with, cfg};
    use crate::supervisor::light_host::InputAck;
    use crate::supervisor::server::{Control, listen, serve};
    use serde_json::json;
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const REQ: &str = "fedcba9876543210";
    const LINK: &str = "https://teams.microsoft.com/meet/123456789012?p=LeakMarker77Zq";
    const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    /// A unix socket that records each request as the client wrote it (line, headers and body) and answers `answer` after
    /// `wait`; never when `wait` is None.
    fn stand_in(sock: &Path, answer: &'static str, wait: Option<Duration>, seen: Rc<RefCell<Vec<String>>>) {
        let listener = tokio::net::UnixListener::bind(sock).expect("bind");
        tokio::task::spawn_local(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::task::spawn_local(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut raw: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").and_then(|n| n.trim().parse::<usize>().ok()))
                                .unwrap_or(0);
                            if body.len() >= length {
                                break;
                            }
                        }
                    }
                    seen.borrow_mut().push(String::from_utf8_lossy(&raw).into_owned());
                    match wait {
                        Some(w) => tokio::time::sleep(w).await,
                        None => std::future::pending::<()>().await,
                    }
                    let _ = stream.write_all(answer.as_bytes()).await;
                });
            }
        });
    }

    fn sock() -> std::path::PathBuf {
        temp_dir().join("control.sock")
    }

    fn split(raw: &str) -> (Vec<String>, Value) {
        let (head, body) = raw.split_once("\r\n\r\n").expect("a request");
        (head.lines().map(String::from).collect(), serde_json::from_str(body).unwrap_or(Value::Null))
    }

    #[test]
    fn the_input_goes_in_the_body_and_never_in_the_url() {
        run(async {
            let path = sock();
            let seen: Rc<RefCell<Vec<String>>> = Rc::default();
            stand_in(&path, NO_CONTENT, Some(Duration::from_millis(100)), seen.clone());
            let s = path.to_str().expect("path");
            assert_eq!(join_input_on(s, 3, ID, REQ, LINK, "user-1", 5).await, Ok(()));
            let raw = seen.borrow()[0].clone();
            let (head, body) = split(&raw);
            assert_eq!(head[0], "POST /accounts/3/join-input HTTP/1.1");
            assert!(head.iter().any(|h| h.eq_ignore_ascii_case("content-type: application/json")));
            assert!(!head.join("\n").contains("LeakMarker77Zq"), "nothing of the link outside the body");
            assert_eq!(body, json!({ "id": ID, "req": REQ, "link": LINK, "owner": "user-1", "epoch": 5 }));

            // a revoke and a probe carry no link
            join_revoke_on(s, 3, ID, REQ, Duration::from_secs(3)).await;
            assert!(join_probe_on(s, 3, "user-1", 5, Duration::from_secs(3)).await);
            let (_, revoke) = split(&seen.borrow()[1].clone());
            assert_eq!(revoke, json!({ "id": ID, "req": REQ }));
            let (_, probe) = split(&seen.borrow()[2].clone());
            assert_eq!((probe["probe"].clone(), probe["owner"].clone(), probe["epoch"].clone(), probe.get("link").is_none()), (json!(true), json!("user-1"), json!(5), true));
            assert!(probe["id"].as_str().is_some_and(|i| i.len() == 32) && probe["req"].as_str().is_some_and(|r| r.len() == 16));
            assert_eq!(seen.borrow().len(), 3);

            // two callers for one slot, owner and epoch share one request and both get its answer
            let (a, b) = tokio::join!(join_probe_on(s, 3, "user-1", 5, Duration::from_secs(3)), join_probe_on(s, 3, "user-1", 5, Duration::from_secs(3)));
            assert!(a && b);
            assert_eq!(seen.borrow().len(), 4);
            // an answer that completed is not reused by a later call, and another owner is another request
            assert!(join_probe_on(s, 3, "user-1", 5, Duration::from_secs(3)).await);
            assert_eq!(seen.borrow().len(), 5);
            let (c, d) = tokio::join!(join_probe_on(s, 3, "user-1", 5, Duration::from_secs(3)), join_probe_on(s, 3, "user-2", 5, Duration::from_secs(3)));
            assert!(c && d);
            assert_eq!(seen.borrow().len(), 7);

            // callers that are gone before the answer take their flight with them: the next call asks again
            let gone = tokio::join!(
                tokio::time::timeout(Duration::from_millis(30), join_probe_on(s, 3, "user-3", 5, Duration::from_secs(3))),
                tokio::time::timeout(Duration::from_millis(30), join_probe_on(s, 3, "user-3", 5, Duration::from_secs(3)))
            );
            assert!(gone.0.is_err() && gone.1.is_err());
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(seen.borrow().len(), 8, "one request for both");
            assert!(join_probe_on(s, 3, "user-3", 5, Duration::from_secs(3)).await);
            assert_eq!(seen.borrow().len(), 9, "a new request, not the flight nobody drove");
        });
    }

    #[test]
    fn a_transport_failure_says_so_without_the_link() {
        run(async {
            // no socket at all, and a socket nobody listens on
            let none = sock();
            let missing = join_input_on(none.to_str().expect("path"), 3, ID, REQ, LINK, "user-1", 5).await;
            assert_eq!(missing, Err(InputError::Transport("join input not delivered")));
            let refused = sock();
            drop(tokio::net::UnixListener::bind(&refused).expect("bind"));
            let r = join_input_on(refused.to_str().expect("path"), 3, ID, REQ, LINK, "user-1", 5).await;
            assert_eq!(r, Err(InputError::Transport("join input not delivered")));
            assert!(!format!("{missing:?} {r:?}").contains("LeakMarker77Zq"));
            // a socket that takes the request and never answers: the bound ends it, whatever the IO was doing
            let silent = sock();
            stand_in(&silent, NO_CONTENT, None, Rc::default());
            let body = json!({ "id": ID, "req": REQ, "link": LINK, "owner": "user-1", "epoch": 5 });
            let t0 = std::time::Instant::now();
            let r = input_call(silent.to_str().expect("path"), 3, &body, Duration::from_millis(150)).await;
            assert_eq!(r, Err(InputError::Transport("join input not answered")));
            assert!(t0.elapsed() >= Duration::from_millis(140) && t0.elapsed() < Duration::from_secs(2));
            assert!(!join_probe_on(silent.to_str().expect("path"), 3, "user-1", 5, Duration::from_millis(100)).await);
            for text in ["join input not answered", "join input not delivered", "join input failed", "join input refused"] {
                assert!(!text.contains("LeakMarker77Zq"));
            }

            // the bounds of the three calls: 6 s for a put (3 s of the host and 2 s of the revoke inside), 3 s and 3 s
            assert_eq!((PUT_BOUND, REVOKE_BOUND, PROBE_BOUND), (Duration::from_secs(6), Duration::from_secs(3), Duration::from_secs(3)));

            // the supervisor waits for the host and for the revoke inside the socket bound: its 409 timeout arrives, not a
            // transport timeout
            let host = ScriptedHost::new(Rc::default(), Rc::default());
            let (accounts, _w) = accounts_with(cfg(), 0, Some(host.clone()));
            accounts.light(Some(3), None).await.expect("light");
            *host.script.borrow_mut() = Rc::new(|_, m| if m.op() == "revoke" { (60, InputAck::Accepted) } else { (120, InputAck::Timeout) });
            let served = sock();
            let control = Rc::new(Control {
                accounts,
                desktop: Rc::new(|| Box::pin(async { Ok::<(), String>(()) })),
                log: Rc::new(|_: &str| {}),
                directory: None,
            });
            tokio::task::spawn_local(serve(listen(served.to_str().expect("path")).expect("listen"), control, futures_util::future::pending()));
            let t0 = std::time::Instant::now();
            let r = input_call(served.to_str().expect("path"), 3, &body, Duration::from_millis(1500)).await;
            assert_eq!(r, Err(InputError::Refused("timeout")));
            assert!(t0.elapsed() >= Duration::from_millis(170) && t0.elapsed() < Duration::from_millis(1400));
            let ops: Vec<&'static str> = host.inputs.borrow().iter().map(|(_, m)| m.op()).collect();
            assert_eq!(ops, ["put", "revoke"], "one revoke, waited for");
            assert!(!format!("{r:?}").contains("LeakMarker77Zq"));
        });
    }
}
