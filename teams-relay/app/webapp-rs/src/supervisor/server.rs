//! Control API for the web app (src/supervisor/server.ts), HTTP on a unix socket that only root opens:
//!   POST /accounts/N/start | signin | light[?shared=<account>&region=<region>] | stop | wipe | show     GET /accounts
//!   GET /directory   POST /directory   POST /directory/teams   POST /directory/connect

use super::accounts::{AccountError, Accounts};
use super::broker::{Directory, binding_of};
use super::light_host::{InputAck, InputOp};
use super::process::Lines;
use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use http_body_util::{BodyExt, Full, Limited};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::future::Future;
use std::rc::Rc;
use std::sync::LazyLock;

/// The body of a directory request: an account and its capabilities, or the report of the slots.
const MAX_BODY: usize = 64 * 1024;
/// The body of a link handoff: a link of at most 2048 characters and a few short fields.
const MAX_JOIN_BODY: usize = 8 * 1024;

static ACTION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("^/accounts/([^/]+)/(start|signin|light|stop|wipe|show|join-input)$").expect("fixed"));

pub struct Control {
    pub accounts: Rc<Accounts>,
    /// brings the desktop session up and resolves when it is: a browser started before it would find no display
    pub desktop: Rc<dyn Fn() -> LocalBoxFuture<'static, Result<(), String>>>,
    pub log: Lines,
    /// the list of shared Microsoft accounts of the OE calendar agent; None without a broker
    pub directory: Option<Rc<Directory>>,
}

type Reply = (u16, Option<Value>);

fn not_allowed() -> Result<Reply, AccountError> {
    Ok((405, Some(json!({ "detail": "Method not allowed" }))))
}

async fn read_json(body: hyper::body::Incoming, limit: usize) -> Result<Value, AccountError> {
    let bytes = match Limited::new(body, limit).collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => return Err(AccountError::new(413, "Request body too large")),
        Err(e) => return Err(AccountError::new(400, &e.to_string())),
    };
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|_| AccountError::new(400, "Request body is not JSON"))
}

/// The op of a handoff body: a put (link, owner, epoch), a probe (probe, owner, epoch) or a revoke (the id and the request
/// alone). Anything else, a mixed form included, is refused with a text that holds nothing of the body.
fn join_op(b: &Value) -> Result<InputOp, AccountError> {
    let bad = || AccountError::new(400, "Invalid join input");
    let o = b.as_object().ok_or_else(bad)?;
    let hex = |k: &str, n: usize| o.get(k).and_then(Value::as_str).filter(|s| s.len() == n && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
    let (Some(id), Some(req)) = (hex("id", 32), hex("req", 16)) else { return Err(bad()) };
    let link = match o.get("link") {
        None => None,
        Some(Value::String(s)) => {
            let text = s.trim_matches([' ', '\t', '\n', '\x0c', '\r']);
            crate::calling::meeting::parse_link(text).ok_or_else(bad)?;
            Some(text.to_string())
        }
        Some(_) => return Err(bad()),
    };
    let owner = match o.get("owner") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 200 => Some(s.clone()),
        Some(_) => return Err(bad()),
    };
    let epoch = match o.get("epoch") {
        None => None,
        Some(v) => Some(v.as_i64().ok_or_else(bad)?),
    };
    let probe = match o.get("probe") {
        None => false,
        Some(Value::Bool(p)) => *p,
        Some(_) => return Err(bad()),
    };
    let identity = owner.is_some() && epoch.is_some();
    let form = match (link.is_some(), probe, owner.is_some() || epoch.is_some()) {
        (true, false, _) | (false, true, _) => identity,
        (false, false, has) => !has,
        (true, true, _) => false,
    };
    if !form {
        return Err(bad());
    }
    Ok(InputOp { id: id.to_string(), req: req.to_string(), link, owner, epoch, probe })
}

impl Control {
    async fn desktop_up(&self) -> Result<(), AccountError> {
        (self.desktop)().await.map_err(|e| AccountError::new(500, &e))
    }

    async fn handle(&self, method: &hyper::Method, url: &str, body: hyper::body::Incoming) -> Result<Reply, AccountError> {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let post = method == hyper::Method::POST;
        if path == "/accounts" {
            return if method == hyper::Method::GET { Ok((200, Some(self.accounts.status()))) } else { not_allowed() };
        }
        if path == "/directory" || path == "/directory/teams" || path == "/directory/connect" {
            let Some(d) = &self.directory else {
                return Ok((404, Some(json!({ "detail": "No shared Microsoft accounts: SHARED_BROKER_URL and SHARED_BROKER_KEY are not set" }))));
            };
            if path == "/directory" && method == hyper::Method::GET {
                return Ok((200, Some(d.list().await?)));
            }
            if !post {
                return not_allowed();
            }
            let b = read_json(body, MAX_BODY).await?;
            let answer = match path {
                "/directory/connect" => d.connect(&b).await?,
                "/directory" => d.set(&b).await?,
                _ => d.report(&b).await?,
            };
            return Ok((200, Some(answer)));
        }
        let Some(m) = ACTION.captures(path) else { return Ok((404, Some(json!({ "detail": "Not found" })))) };
        if !post {
            return not_allowed();
        }
        let raw = &m[1];
        let n = if raw.bytes().all(|b| b.is_ascii_digit()) { raw.parse::<i64>().ok() } else { None };
        let a = &self.accounts;
        match &m[2] {
            "signin" => {
                self.desktop_up().await?;
                a.signin(n).await?;
                Ok((204, None))
            }
            "start" => {
                self.desktop_up().await?;
                a.start(n).await?;
                Ok((204, None))
            }
            "light" => {
                a.light(n, binding_of(query)?).await?;
                Ok((204, None))
            }
            "join-input" => {
                let op = join_op(&read_json(body, MAX_JOIN_BODY).await?)?;
                Ok(match a.join_input(n, &op).await? {
                    InputAck::Accepted => (204, None),
                    InputAck::Refused(reason) => (409, Some(json!({ "reason": reason }))),
                    InputAck::Timeout => (409, Some(json!({ "reason": "timeout" }))),
                    InputAck::Gone => (409, Some(json!({ "reason": "gone" }))),
                })
            }
            "stop" => {
                a.stop(n).await?;
                Ok((204, None))
            }
            "wipe" => {
                a.wipe(n).await?;
                Ok((204, None))
            }
            _ => Ok((200, Some(json!({ "shown": a.show(n).await? })))),
        }
    }

    async fn respond(self: Rc<Self>, req: hyper::Request<hyper::body::Incoming>) -> hyper::Response<Full<Bytes>> {
        let (parts, body) = req.into_parts();
        let url = parts.uri.path_and_query().map_or("/", |p| p.as_str()).to_string();
        let (status, body) = match self.handle(&parts.method, &url, body).await {
            Ok(r) => r,
            Err(e) => {
                if e.status >= 500 {
                    (self.log)(&format!("control: {} {url} failed: {}", parts.method, e.message));
                }
                (e.status, Some(json!({ "detail": e.message })))
            }
        };
        let b = hyper::Response::builder().status(status);
        match body {
            Some(v) => b.header("content-type", "application/json").body(Full::new(Bytes::from(crate::js::stringify(&v)))),
            None => b.body(Full::new(Bytes::new())),
        }
        .expect("response")
    }
}

/// The socket, in place of one left by an earlier run, open to its user only.
pub fn listen(socket: &str) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(socket);
    let l = tokio::net::UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Serves until `stop`; requests in progress are dropped with the process.
pub async fn serve(listener: tokio::net::UnixListener, control: Rc<Control>, stop: impl Future<Output = ()>) {
    tokio::pin!(stop);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((s, _)) => s,
                Err(_) => continue,
            },
            _ = &mut stop => break,
        };
        let c = control.clone();
        tokio::task::spawn_local(async move {
            let service = hyper::service::service_fn(move |req| {
                let c = c.clone();
                async move { Ok::<_, Infallible>(c.respond(req).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(stream), service).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Net, run, temp_dir};
    use crate::supervisor::accounts::tests::{accounts_with, cfg};
    use std::cell::RefCell;
    use std::time::Duration;

    /// the socket, the calls of the processes, the switch of the desktop, how many times the desktop was asked for
    type Served = (String, Rc<RefCell<Vec<String>>>, tokio::sync::watch::Sender<bool>, Rc<std::cell::Cell<u32>>);

    /// A server on a temporary socket whose desktop comes up when the test says.
    fn serve_test(directory: Option<Rc<Directory>>, desktop_fails: bool) -> Served {
        let sock = temp_dir().join("control.sock").display().to_string();
        let (accounts, w) = accounts_with(cfg(), 0, None);
        let (up, rx) = tokio::sync::watch::channel(false);
        let asked = Rc::new(std::cell::Cell::new(0));
        let a = asked.clone();
        let control = Rc::new(Control {
            accounts,
            desktop: Rc::new(move || {
                a.set(a.get() + 1);
                let mut rx = rx.clone();
                Box::pin(async move {
                    if desktop_fails {
                        return Err("spawn failed".to_string());
                    }
                    let _ = rx.wait_for(|v| *v).await;
                    Ok(())
                })
            }),
            log: Rc::new(|_: &str| {}),
            directory,
        });
        let l = listen(&sock).expect("listen");
        tokio::task::spawn_local(serve(l, control, futures_util::future::pending()));
        (sock, w.calls, up, asked)
    }

    async fn request(sock: &str, method: &str, path: &str) -> (u16, Value) {
        let (s, body) = crate::control::call(sock, method, path, None, Duration::from_secs(10)).await.expect("answer");
        (s, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    #[test]
    fn starts_once_the_desktop_is_up_and_a_light_start_does_not_wait_for_it() {
        run(async {
            let (sock, calls, up, asked) = serve_test(None, false);
            let s = sock.clone();
            let reply = tokio::task::spawn_local(async move { request(&s, "POST", "/accounts/1/start").await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(calls.borrow().is_empty());
            assert_eq!(request(&sock, "POST", "/accounts/4/light").await.0, 204);
            assert_eq!(asked.get(), 1);
            up.send(true).expect("up");
            assert_eq!(reply.await.expect("task").0, 204);
            assert_eq!(*calls.borrow(), ["start light-4", "start browser-1", "start agent-1"]);
            assert_eq!(request(&sock, "POST", "/accounts/6/signin").await.0, 204);
            assert_eq!(asked.get(), 2);
        });
    }

    #[test]
    fn shows_stops_wipes_lists_and_answers_404_405_and_500() {
        run(async {
            let (sock, calls, up, _) = serve_test(None, false);
            up.send(true).expect("up");
            request(&sock, "POST", "/accounts/2/start").await;
            assert_eq!(request(&sock, "POST", "/accounts/2/show").await, (200, json!({"shown": true})));
            assert_eq!(request(&sock, "POST", "/accounts/2/wipe").await, (409, json!({"detail": "Account 2 is running: stop it first"})));
            assert_eq!(request(&sock, "POST", "/accounts/2/stop").await.0, 204);
            assert_eq!(request(&sock, "POST", "/accounts/2/wipe").await.0, 204);
            let (status, list) = request(&sock, "GET", "/accounts").await;
            assert_eq!((status, list[0]["account"].clone(), list[0]["browser"]["running"].clone()), (200, json!(2), json!(false)));
            calls.borrow_mut().clear();
            assert_eq!(request(&sock, "POST", "/accounts/0/start").await, (404, json!({"detail": "No account 0: accounts are numbered from 1"})));
            assert_eq!(request(&sock, "POST", "/accounts/x/start").await.0, 404);
            assert_eq!(request(&sock, "POST", "/elsewhere").await.0, 404);
            assert_eq!(request(&sock, "GET", "/accounts/1/start").await.0, 405);
            assert_eq!(request(&sock, "DELETE", "/accounts").await.0, 405);
            assert_eq!(request(&sock, "POST", "/accounts/2/light?shared=me&region=emea").await.0, 400);
            assert_eq!(request(&sock, "GET", "/directory").await.0, 404);
            assert!(calls.borrow().is_empty());
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&sock).expect("socket").permissions().mode() & 0o777, 0o600);

            let (sock, _, _, _) = serve_test(None, true);
            assert_eq!(request(&sock, "POST", "/accounts/1/start").await, (500, json!({"detail": "spawn failed"})));
        });
    }

    #[test]
    fn the_directory_goes_to_the_agent_and_a_body_too_large_is_refused() {
        run(async {
            let net = Net::new();
            net.answer(|_| (200, r#"{"ok":true,"accounts":[]}"#.into()));
            let d = Directory::new(crate::supervisor::broker::SharedBroker { url: "http://agent:8180".into(), key: "k".into() }, net.http(), None, None);
            let (sock, _, _, _) = serve_test(Some(Rc::new(d)), false);
            assert_eq!(request(&sock, "GET", "/directory").await, (200, json!({"ok": true, "accounts": []})));
            let body = json!({"account": "mario@example.com", "capabilities": ["chat"]}).to_string();
            let (s, _) = crate::control::call(&sock, "POST", "/directory", Some(body), Duration::from_secs(10)).await.expect("answer");
            assert_eq!(s, 200);
            let (s, b) = crate::control::call(&sock, "POST", "/directory/teams", Some("x".repeat(70 * 1024)), Duration::from_secs(10)).await.expect("answer");
            assert_eq!((s, b.as_str()), (413, r#"{"detail":"Request body too large"}"#));
            let (s, _) = crate::control::call(&sock, "POST", "/directory/teams", Some("{nope".into()), Duration::from_secs(10)).await.expect("answer");
            assert_eq!(s, 400);
            assert_eq!(net.requests().len(), 2);
        });
    }

    // ---- the handoff of a pasted meeting link

    use crate::supervisor::accounts::tests::ScriptedHost;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const REQ: &str = "fedcba9876543210";
    const MARKER: &str = "LeakMarker77Zq";
    const LINK: &str = "https://teams.microsoft.com/meet/123456789012?p=LeakMarker77Zq";

    /// A server whose slot 2 runs on a scripted light host; the lines of the control and of the accounts are kept.
    struct Joined {
        accounts: Rc<Accounts>,
        sock: String,
        host: Rc<ScriptedHost>,
        lines: Rc<RefCell<Vec<String>>>,
        accounts_lines: Rc<RefCell<Vec<String>>>,
    }

    async fn serve_joined() -> Joined {
        let sock = temp_dir().join("control.sock").display().to_string();
        let host = ScriptedHost::new(Rc::default(), Rc::default());
        let (accounts, w) = accounts_with(cfg(), 0, Some(host.clone()));
        accounts.light(Some(2), None).await.expect("light");
        let lines: Rc<RefCell<Vec<String>>> = Rc::default();
        let l = lines.clone();
        let control = Rc::new(Control {
            accounts: accounts.clone(),
            desktop: Rc::new(|| Box::pin(async { Ok::<(), String>(()) })),
            log: Rc::new(move |s: &str| l.borrow_mut().push(s.into())),
            directory: None,
        });
        tokio::task::spawn_local(serve(listen(&sock).expect("listen"), control, futures_util::future::pending()));
        Joined { accounts, sock, host, lines, accounts_lines: w.lines }
    }

    async fn post(sock: &str, path: &str, body: &str) -> (u16, Value) {
        let (s, text) = crate::control::call(sock, "POST", path, Some(body.into()), Duration::from_secs(10)).await.expect("answer");
        (s, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    fn put() -> String {
        json!({ "id": ID, "req": REQ, "link": LINK, "owner": "user-1", "epoch": 5 }).to_string()
    }

    fn probe() -> String {
        json!({ "id": ID, "req": REQ, "probe": true, "owner": "user-1", "epoch": 5 }).to_string()
    }

    fn ops(j: &Joined) -> Vec<(i64, &'static str)> {
        j.host.inputs.borrow().iter().map(|(n, m)| (*n, m.op())).collect()
    }

    #[test]
    fn the_control_route_answers_204_only_after_an_accepted_ack_and_409_with_the_reason_otherwise() {
        run(async {
            use crate::supervisor::light_host::InputAck;
            let j = serve_joined().await;
            let path = "/accounts/2/join-input";

            // accepted: 204, and the host got the put with the link, the owner and the epoch
            assert_eq!(post(&j.sock, path, &put()).await, (204, Value::String(String::new())));
            {
                let sent = j.host.inputs.borrow();
                let (n, m) = &sent[0];
                assert_eq!((*n, m.op(), m.id.as_str(), m.req.as_str()), (2, "put", ID, REQ));
                assert_eq!((m.link.as_deref(), m.owner.as_deref(), m.epoch), (Some(LINK), Some("user-1"), Some(5)));
            }
            assert_eq!(post(&j.sock, path, &json!({ "id": ID, "req": REQ }).to_string()).await.0, 204);
            assert_eq!(post(&j.sock, path, &probe()).await.0, 204);
            assert_eq!(ops(&j), [(2, "put"), (2, "revoke"), (2, "probe")]);

            // refused by the host: 409 with its reason
            for word in ["inactive", "cap", "rebound", "malformed", "unsupported"] {
                *j.host.script.borrow_mut() = Rc::new(move |_, _| (0, InputAck::Refused(word)));
                assert_eq!(post(&j.sock, path, &put()).await, (409, json!({ "reason": word })), "{word}");
                assert_eq!(post(&j.sock, path, &probe()).await, (409, json!({ "reason": word })), "{word}");
            }
            j.host.inputs.borrow_mut().clear();

            // no answer in time: one revoke after a put, none after a probe
            *j.host.script.borrow_mut() = Rc::new(|_, m| if m.op() == "revoke" { (10, InputAck::Accepted) } else { (30, InputAck::Timeout) });
            assert_eq!(post(&j.sock, path, &put()).await, (409, json!({ "reason": "timeout" })));
            assert_eq!(ops(&j), [(2, "put"), (2, "revoke")]);
            {
                let sent = j.host.inputs.borrow();
                assert_eq!((sent[1].1.id.as_str(), sent[1].1.req.as_str(), sent[1].1.link.is_none()), (ID, REQ, true));
            }
            j.host.inputs.borrow_mut().clear();
            assert_eq!(post(&j.sock, path, &probe()).await, (409, json!({ "reason": "timeout" })));
            assert_eq!(ops(&j), [(2, "probe")]);

            // the host exited or was replaced: gone
            j.host.inputs.borrow_mut().clear();
            *j.host.script.borrow_mut() = Rc::new(|_, _| (0, InputAck::Gone));
            assert_eq!(post(&j.sock, path, &put()).await, (409, json!({ "reason": "gone" })));
            assert_eq!(ops(&j), [(2, "put")], "a gone host is not asked to revoke");

            // a slot that is not wanted and running: nothing is sent
            j.host.inputs.borrow_mut().clear();
            assert_eq!(post(&j.sock, "/accounts/3/join-input", &put()).await, (409, json!({ "reason": "inactive" })));
            assert!(j.host.inputs.borrow().is_empty());
            assert_eq!(post(&j.sock, "/accounts/0/join-input", &put()).await.0, 404);

            // bad bodies: 400, nothing sent
            let with = |k: &str, v: Value| {
                let mut b: Value = serde_json::from_str(&put()).expect("body");
                b[k] = v;
                b.to_string()
            };
            let bad = [
                json!({ "id": ID, "req": REQ, "link": LINK, "probe": true, "owner": "user-1", "epoch": 5 }).to_string(),
                json!({ "id": ID, "req": REQ, "probe": true, "link": LINK }).to_string(),
                json!({ "id": ID, "req": REQ, "owner": "user-1" }).to_string(),
                json!({ "id": ID, "req": REQ, "probe": true }).to_string(),
                json!({ "id": ID, "req": REQ, "link": LINK, "owner": "user-1" }).to_string(),
                with("id", json!("0123")),
                with("id", json!(ID.to_uppercase())),
                with("req", json!("fedcba98765432100")),
                with("req", json!(7)),
                with("link", json!("https://evil.example/meet/123456789012")),
                with("link", json!(5)),
                with("owner", json!("")),
                with("epoch", json!("5")),
                with("probe", json!("yes")),
                "{nope".into(),
                "[]".into(),
                "\"text\"".into(),
            ];
            for body in &bad {
                assert_eq!(post(&j.sock, path, body).await.0, 400, "{body}");
            }
            assert!(j.host.inputs.borrow().is_empty());

            // the body limit and the method
            assert_eq!(post(&j.sock, path, &"x".repeat(9 * 1024)).await, (413, json!({ "detail": "Request body too large" })));
            assert_eq!(request(&j.sock, "GET", path).await.0, 405);
            assert!(j.host.inputs.borrow().is_empty());

            // a slot that stops while its put is awaited: the answer is not taken and the put is asked back; a probe is refused
            // the same way and not revoked
            *j.host.script.borrow_mut() = Rc::new(|_, m| if m.op() == "revoke" { (0, InputAck::Accepted) } else { (80, InputAck::Accepted) });
            for (body, expected) in [(put(), vec![(2, "put"), (2, "revoke")]), (probe(), vec![(2, "probe")])] {
                let sock = j.sock.clone();
                let posting = tokio::task::spawn_local(async move { post(&sock, "/accounts/2/join-input", &body).await });
                tokio::time::sleep(Duration::from_millis(20)).await;
                j.accounts.stop(Some(2)).await.expect("stop");
                assert_eq!(posting.await.expect("task"), (409, json!({ "reason": "gone" })));
                assert_eq!(ops(&j), expected);
                j.host.inputs.borrow_mut().clear();
                j.accounts.light(Some(2), None).await.expect("light");
            }
        });
    }

    #[test]
    fn a_forwarded_input_is_in_no_log_line_and_no_error_text() {
        run(async {
            use crate::supervisor::light_host::InputAck;
            let j = serve_joined().await;
            let path = "/accounts/2/join-input";
            let mut bodies: Vec<String> = Vec::new();
            let mut record = |r: (u16, Value)| bodies.push(r.1.to_string());
            // accepted, refused, timed out and gone
            record(post(&j.sock, path, &put()).await);
            for (delay, ack) in [(0, InputAck::Refused("cap")), (20, InputAck::Timeout), (0, InputAck::Gone)] {
                *j.host.script.borrow_mut() = Rc::new(move |_, m| if m.op() == "revoke" { (5, InputAck::Accepted) } else { (delay, ack) });
                record(post(&j.sock, path, &put()).await);
            }
            // the link where nothing should be: a bad id, another field, a broken body, a long one, a missing slot
            record(post(&j.sock, path, &json!({ "id": LINK, "req": REQ, "link": LINK, "owner": "user-1", "epoch": 5 }).to_string()).await);
            record(post(&j.sock, path, &json!({ "id": ID, "req": REQ, "link": format!("{LINK}%zz"), "owner": "user-1", "epoch": 5 }).to_string()).await);
            record(post(&j.sock, path, &json!({ "id": ID, "req": REQ, "link": LINK, "owner": LINK, "epoch": LINK }).to_string()).await);
            record(post(&j.sock, path, &format!("{{\"link\": \"{LINK}")).await);
            record(post(&j.sock, path, &LINK.repeat(400)).await);
            record(post(&j.sock, "/accounts/9/join-input", &put()).await);
            record(post(&j.sock, "/accounts/0/join-input", &put()).await);
            record(post(&j.sock, &format!("/accounts/2/join-input?link={LINK}"), &put()).await);
            record(request(&j.sock, "GET", path).await);
            assert!(bodies.len() >= 12);
            for text in bodies.iter().chain(j.lines.borrow().iter()).chain(j.accounts_lines.borrow().iter()) {
                assert!(!text.contains(MARKER), "{text}");
            }
        });
    }
}
