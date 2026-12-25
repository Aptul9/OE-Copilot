//! Mailboxes served by the computer of a Teams relay (src/relayed.rs), the whole server over HTTP: a fake OE Copilot
//! agent, a fake TeamsRelay whose /api/mail/request answers as Outlook would, and an Outlook for the broker's mailbox.

use bytes::Bytes;
use communication_mcp::communication::Communication;
use communication_mcp::gateway::Gateway;
use communication_mcp::http::{App, serve};
use communication_mcp::outlook::Outlook;
use communication_mcp::pacing::Pacing;
use communication_mcp::relayed::Relayed;
use communication_mcp::schedule::{self, Schedule};
use communication_mcp::teams::Teams;
use communication_mcp::tokens::Tokens;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "0123456789abcdef0123456789abcdef-test";
const EVERFLOW: &str = "everflow-token-0123456789abcdef0123456789";

#[derive(Default)]
struct State {
    /// method, path, authorization, body
    log: Vec<(String, String, String, String)>,
    /// what /api/mail/request says instead of Outlook, and the status of the list
    refusal: Option<(u16, &'static str)>,
    list_down: bool,
    old_webapp: bool,
    agent_down: bool,
    slow: bool,
}

type Shared = Arc<Mutex<State>>;

fn jwt(upn: &str) -> String {
    use base64::Engine;
    let c = json!({"upn": upn, "aud": "https://outlook.office.com", "scp": "Mail.ReadWrite", "exp": 4_000_000_000u64});
    format!("h.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(c.to_string()))
}

/// Outlook as the computer of z@x.it sees it.
fn outlook(method: &str, path: &str) -> (u16, Value) {
    let draft = json!({"Id": "d1", "IsDraft": true, "Subject": "s", "InternetMessageId": "<d1@x.it>", "ToRecipients": [{"EmailAddress": {"Address": "b@x.it"}}], "Body": {"ContentType": "Text", "Content": "Hello Bob"}});
    match (method, path.split('?').next().unwrap_or("")) {
        ("GET", "me/MailFolders/Inbox/messages") => (200, json!({"value": [{"Id": "z1", "ConversationId": "c1"}]})),
        ("GET", "me/MailFolders/SentItems/messages") => {
            let mut copy = draft.clone();
            copy["Id"] = json!("s1");
            copy["SentDateTime"] = json!("2026-12-25T10:00:00Z");
            (200, json!({"value": [copy]}))
        }
        ("GET", "me/messages/gone") => (404, json!({"error": {"code": "ErrorItemNotFound", "message": "the text of a mail"}})),
        ("GET", "me/messages/d1") => (200, draft),
        ("GET", "me/messages/d1/attachments") => (200, json!({"value": []})),
        ("POST", "me/messages") => (201, draft),
        ("POST", "me/messages/d1/send") => (202, Value::Null),
        ("POST", "me/messages/d1/attachments/createUploadSession") => (201, json!({"UploadUrl": "relay-upload:0123456789abcdefghijAB"})),
        ("GET", "me/calendars") => (200, json!({"value": [{"Id": "k1", "Name": "Calendar"}]})),
        ("GET", "me/calendarview") => (200, json!({"value": [{"Id": "e1", "Subject": "standup"}]})),
        _ => (404, json!({"error": {"code": "NoSuchPath", "message": path}})),
    }
}

async fn backend(state: Shared) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::task::spawn_local(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let state = state.clone();
            tokio::task::spawn_local(async move {
                let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let state = state.clone();
                    async move {
                        let method = req.method().to_string();
                        let path = req.uri().path().to_string();
                        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        let body = String::from_utf8_lossy(&req.into_body().collect().await.unwrap().to_bytes()).to_string();
                        if path == "/api/mail/request" && state.lock().unwrap().slow {
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        }
                        let mut st = state.lock().unwrap();
                        st.log.push((method.clone(), path.clone(), auth.clone(), body.clone()));
                        let b: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let mut r = Response::builder().header("content-type", "application/json");
                        let (status, v) = match path.as_str() {
                            "/api/communication/accounts" | "/api/token-posta" | "/api/communication/read" if st.agent_down => (500, json!({"errore": "down"})),
                            // broken@x.it is the agent's, its sign-in expired: the broker does not list it
                            "/api/communication/accounts" => (200, json!({"accounts": [{"upn": "a@x.it", "status": "ok", "message": ""}, {"upn": "broken@x.it", "status": "errore", "message": "scaduto"}]})),
                            "/api/token-posta" => (200, json!({"account": [{"upn": "a@x.it", "token": jwt("a@x.it")}]})),
                            "/api/communication/read" => (200, json!({"value": [{"Id": "agent"}]})),
                            "/api/communication/google/accounts" => (200, json!({"accounts": []})),
                            "/api/v2.0/me/MailFolders/Inbox/messages" => (200, json!({"value": [{"Id": "direct"}]})),
                            "/api/mail/accounts" if st.old_webapp => (404, json!({"detail": "Not found"})),
                            "/api/mail/accounts" if st.list_down => (500, json!({})),
                            "/api/mail/accounts" if auth == "Bearer relay-token" => {
                                let m = |a: &str, slot: i64, s: &str| json!({"address": a, "slot": slot, "online": s == "ok", "status": s, "message": if s == "ok" { "" } else { "why" }});
                                // a relay that says a mailbox of the agent
                                (200, json!({"accounts": [m("a@x.it", 1, "ok"), m("broken@x.it", 2, "ok"), m("z@x.it", 3, "ok"), m("off@x.it", 4, "offline")]}))
                            }
                            "/api/mail/request" if auth == "Bearer relay-token" => match st.refusal {
                                _ if b["account"] == "off@x.it" => (503, json!({"code": "offline", "error": "The computer of this mailbox is off"})),
                                Some((s, code)) => (s, json!({"code": code, "error": "why"})),
                                None if b["method"] == "PUT" => {
                                    let range = b["headers"]["content-range"].as_str().unwrap_or("").to_string();
                                    let (end, total) = range.trim_start_matches("bytes ").split_once('-').and_then(|(_, r)| r.split_once('/')).unwrap_or(("0", "0"));
                                    r = r.header("x-mail-status", if end.parse::<u64>().unwrap() + 1 == total.parse::<u64>().unwrap() { "201" } else { "200" });
                                    (200, Value::Null)
                                }
                                None => {
                                    let (s, v) = outlook(b["method"].as_str().unwrap(), b["path"].as_str().unwrap());
                                    r = r.header("x-mail-status", s.to_string());
                                    (200, v)
                                }
                            },
                            "/api/mail/accounts" | "/api/mail/request" => (401, json!({})),
                            _ => (404, json!({})),
                        };
                        let text = if v.is_null() { String::new() } else { v.to_string() };
                        Ok::<_, std::convert::Infallible>(r.status(status).body(Full::new(Bytes::from(text))).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(s), svc).await;
            });
        }
    });
    port
}

struct World {
    state: Shared,
    app: Arc<App>,
    port: u16,
    backend: u16,
    scheduled: std::path::PathBuf,
}

async fn world() -> World {
    let state: Shared = Arc::default();
    let b = backend(state.clone()).await;
    // SAFETY: one test in this file, before the first thread reads them
    unsafe {
        std::env::set_var("COMMUNICATION_ID_KEY", TOKEN);
        std::env::set_var("OUTLOOK_MCP_TEST_REST", format!("http://127.0.0.1:{b}/api/v2.0"));
    }
    let (app, scheduled) = app(b);
    let port = start(app.clone()).await;
    World { state, app, port, backend: b, scheduled }
}

fn app(b: u16) -> (Arc<App>, std::path::PathBuf) {
    let broker = format!("http://127.0.0.1:{b}/api/token-posta");
    let teams = Teams::from_env(Some(&format!("http://127.0.0.1:{b}/mcp")), Some("relay-token")).unwrap().unwrap();
    let mut outlook = Outlook::new(Tokens::new(&broker, "key").unwrap());
    outlook.relayed = Some(Relayed::new(&teams, Gateway::from_broker(&broker, "key").unwrap()));
    let scheduled = std::env::temp_dir().join(format!("cmcp-relayed-{}.json", std::process::id()));
    let comm = Communication {
        outlook,
        google: Some(Gateway::from_broker(&broker, "key").unwrap()),
        teams: None,
        slack: None,
        pacing: Pacing::off(),
        approvals: Default::default(),
        schedule: Schedule::open(&scheduled).unwrap(),
    };
    (Arc::new(App { comm, token: TOKEN.into(), hosts: HashSet::from(["mcp.test".to_string()]), everflow: Some(EVERFLOW.into()), calls: None }), scheduled)
}

async fn start(app: Arc<App>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::task::spawn_local(serve(app, listener, std::future::pending()));
    port
}

async fn post(port: u16, path: &str, token: &str, headers: &[(&str, &str)], body: String) -> (u16, String) {
    let mut r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{path}"))
        .header("Host", "mcp.test")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .bearer_auth(token);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.body(body).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn call(port: u16, name: &str, args: &Value, extra: Value) -> Value {
    let mut p = json!({"name": name, "arguments": args, "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}}});
    p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": p}).to_string();
    let (_, sse) = post(port, "/mcp", TOKEN, &[("MCP-Protocol-Version", "2026-07-28")], body).await;
    let line = sse.lines().find(|l| l.starts_with("data: ")).unwrap_or_else(|| panic!("{sse}"));
    serde_json::from_str::<Value>(&line[6..]).unwrap()["result"].clone()
}

/// A tool call by a user who approves the form.
async fn tool(port: u16, name: &str, args: Value) -> Value {
    let mut r = call(port, name, &args, json!({})).await;
    if r["resultType"] == "input_required" {
        r = call(port, name, &args, json!({"requestState": r["requestState"], "inputResponses": {"approval": {"action": "accept", "content": {"decision": "send"}}}})).await;
    }
    serde_json::from_str(r["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"))).unwrap()
}

async fn everflow(port: u16, requests: Value) -> Vec<(u64, Value)> {
    let (s, body) = post(port, "/everflow/agent", EVERFLOW, &[], json!({ "requests": requests }).to_string()).await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    v["responses"].as_array().unwrap().iter().map(|r| (r["status"].as_u64().unwrap(), serde_json::from_str(r["body"].as_str().unwrap()).unwrap())).collect()
}

#[test]
fn mailboxes_of_the_relays() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let w = world().await;
        let (port, state) = (w.port, &w.state);
        let asked = |path: &str| state.lock().unwrap().log.iter().filter(|e| e.1 == path).cloned().collect::<Vec<_>>();
        let clear = || state.lock().unwrap().log.clear();

        // listed next to the others; the agent's own never from a relay, signed in or not
        let l = tool(port, "communication_accounts", json!({})).await;
        assert_eq!(
            l["accounts"],
            json!([
                {"account_id": "outlook:a@x.it", "provider": "outlook", "name": "a@x.it", "status": "ok", "capabilities": ["email.read", "email.write", "calendar.read"]},
                {"account_id": "outlook:z@x.it", "provider": "outlook", "name": "z@x.it", "status": "ok", "capabilities": ["email.read", "email.write", "calendar.read"]},
                {"account_id": "outlook:off@x.it", "provider": "outlook", "name": "off@x.it", "status": "offline", "capabilities": ["email.read", "email.write", "calendar.read"], "message": "why"},
            ])
        );
        assert_eq!(l["errors"], json!({}));
        assert_eq!(tool(port, "email_list", json!({"account_id": "outlook:broken@x.it"})).await["code"], "UNKNOWN_ACCOUNT");
        clear();
        assert_eq!(tool(port, "email_list", json!({"account_id": "outlook:a@x.it"})).await["data"]["items"][0]["Id"], "direct");
        assert!(asked("/api/mail/request").is_empty() && asked("/api/mail/accounts").is_empty());

        // a relayed one through its computer: request descriptions, no token anywhere
        let r = tool(port, "email_list", json!({"account_id": "outlook:z@x.it", "limit": 1})).await;
        assert_eq!(r["data"]["items"][0]["Id"], "z1");
        let q: Value = serde_json::from_str(&asked("/api/mail/request")[0].3).unwrap();
        assert_eq!((q["account"].as_str(), q["method"].as_str()), (Some("z@x.it"), Some("GET")));
        assert!(q["path"].as_str().unwrap().starts_with("me/MailFolders/Inbox/messages?$top=1&"));
        assert_eq!(q.as_object().unwrap().len(), 3);
        assert_eq!(tool(port, "email_list", json!({"account_id": "Z@X.it", "limit": 1})).await["account_id"], "outlook:z@x.it");

        // calendar reads
        assert_eq!(tool(port, "calendar_list", json!({"account_id": "outlook:z@x.it"})).await["items"][0]["Name"], "Calendar");
        let e = tool(port, "calendar_events", json!({"account_id": "outlook:z@x.it", "start": "2026-12-25T00:00:00Z", "end": "2026-12-26T00:00:00Z"})).await;
        assert_eq!(e["events"][0]["Subject"], "standup");

        // a mail with a 5 MB file: the form, the upload in ranges under the name the computer gave, the send, the receipt
        clear();
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(vec![b'a'; 4_400_000]);
        let args = json!({"account_id": "outlook:z@x.it", "to": ["b@x.it"], "subject": "s", "text": "Hello Bob", "files": [{"name": "big.bin", "mime_type": "", "data": data}]});
        let form = call(port, "email_send", &args, json!({})).await;
        assert!(form["inputRequests"]["approval"]["params"]["message"].as_str().unwrap().starts_with("From: z@x.it\nTo: b@x.it\n"));
        assert!(!asked("/api/mail/request").iter().any(|e| e.3.contains("/send\"")));
        clear();
        let sent = tool(port, "email_send", args).await;
        assert_eq!((sent["data"]["status"].as_str(), sent["data"]["sent_at"].as_str()), (Some("confirmed"), Some("2026-12-25T10:00:00Z")), "{sent}");
        let calls: Vec<(String, String, usize)> = asked("/api/mail/request")
            .iter()
            .map(|e| serde_json::from_str::<Value>(&e.3).unwrap())
            .filter(|q| q["method"] != "GET")
            .map(|q| (q["method"].as_str().unwrap().into(), q["path"].as_str().unwrap().into(), q["bytes"].as_str().map_or(0, |b| b.len() / 4 * 3)))
            .collect();
        let up = "upload/0123456789abcdefghijAB";
        let want = [("POST", "me/messages", 0), ("POST", "me/messages/d1/attachments/createUploadSession", 0), ("PUT", up, 3_145_728), ("PUT", up, 1_254_273), ("POST", "me/messages/d1/send", 0)];
        assert_eq!(calls, want.map(|(m, p, n)| (m.to_string(), p.to_string(), n)));

        // Outlook's refusal and the computer's own, each in its words
        let gone = tool(port, "email_read", json!({"account_id": "outlook:z@x.it", "message_id": "gone"})).await;
        assert!(gone["message"].as_str().unwrap().starts_with("Outlook answered 404 on GET me/messages/gone: ErrorItemNotFound"), "{gone}");
        let off = tool(port, "email_list", json!({"account_id": "outlook:off@x.it"})).await;
        assert_eq!(off, json!({"code": "MAILBOX_OFFLINE", "message": "off@x.it: its computer (Teams account 4) is off or not connected, and its sign-in is only there. Outlook was not asked"}));
        for (refusal, code, text) in [((409, "signin"), "MAILBOX_SIGN_IN", "sign in again"), ((502, "lost"), "PROVIDER_ERROR", "write outcome may be unknown"), ((400, "refused"), "PROVIDER_ERROR", "Outlook was not asked")] {
            state.lock().unwrap().refusal = Some(refusal);
            let r = tool(port, "email_list", json!({"account_id": "outlook:z@x.it"})).await;
            assert_eq!(r["code"], code);
            assert!(r["message"].as_str().unwrap().contains(text), "{r}");
        }
        state.lock().unwrap().refusal = None;

        // a scheduled mail whose computer is off at that time goes when it is back, and is not taken for deleted
        let t0 = jiff::Timestamp::now().as_second() / 60 * 60 + 7200;
        let when = jiff::Timestamp::from_second(t0).unwrap().to_string();
        let s = tool(port, "email_send", json!({"account_id": "outlook:z@x.it", "to": ["b@x.it"], "subject": "s", "text": "Hello Bob", "send_at": when})).await;
        assert_eq!(s["data"]["status"], "scheduled", "{s}");
        state.lock().unwrap().refusal = Some((503, "offline"));
        schedule::tick(&w.app.comm, t0).await;
        let listed = || async { tool(port, "email_scheduled_list", json!({"account_id": "outlook:z@x.it"})).await["data"]["items"][0].clone() };
        let i = listed().await;
        assert!(i["status"] == "scheduled" && i["error"].as_str().unwrap().starts_with("MAILBOX_OFFLINE"), "{i}");
        state.lock().unwrap().refusal = None;
        schedule::tick(&w.app.comm, t0 + 60).await;
        assert_eq!(listed().await["status"], "sent");

        // Everflow: the list in the agent's shape, its reads, one mailbox off
        let list = json!({"path": "/api/communication/accounts"});
        let read = |a: &str, p: &str| json!({"path": "/api/communication/read", "body": {"account": a, "path": p}});
        let inbox = "me/MailFolders/Inbox/messages?$top=50";
        let r = everflow(port, json!([list])).await;
        assert_eq!(
            r[0],
            (200, json!({"accounts": [{"upn": "a@x.it", "status": "ok", "message": ""}, {"upn": "broken@x.it", "status": "errore", "message": "scaduto"}, {"upn": "z@x.it", "status": "ok", "message": ""}, {"upn": "off@x.it", "status": "errore", "message": "why"}]}))
        );
        clear();
        let r = everflow(port, json!([read("z@x.it", inbox), read("a@x.it", inbox), read("off@x.it", inbox), read("broken@x.it", inbox), read("z@x.it", "me/messages/gone")])).await;
        assert_eq!(r.iter().map(|x| x.0).collect::<Vec<_>>(), [200, 200, 503, 200, 404]);
        assert_eq!((r[0].1["value"][0]["Id"].as_str(), r[1].1["value"][0]["Id"].as_str(), r[3].1["value"][0]["Id"].as_str()), (Some("z1"), Some("agent"), Some("agent")));
        assert_eq!(r[4].1, json!({"errore": "Outlook HTTP 404 (ErrorItemNotFound)"}));
        assert_eq!(asked("/api/communication/read").len(), 2);
        // read only, whatever the body says
        let bad = json!({"path": "/api/communication/read", "body": {"account": "z@x.it", "path": inbox, "method": "DELETE"}});
        assert_eq!(everflow(port, json!([bad])).await[0].0, 400);
        // a slow computer costs the others nothing: its reads run together
        state.lock().unwrap().slow = true;
        let at = std::time::Instant::now();
        everflow(port, json!([read("z@x.it", inbox), read("z@x.it", inbox), read("z@x.it", inbox), read("a@x.it", inbox)])).await;
        assert!(at.elapsed() < std::time::Duration::from_secs(5), "{:?}", at.elapsed());
        state.lock().unwrap().slow = false;

        // the calendars of the agent: its own key, calendar reads only, not through Caddy
        let cal = |token: &'static str, headers: &'static [(&'static str, &'static str)], b: Value| post(port, "/relay/calendar", token, headers, b.to_string());
        let ok = json!({"account": "z@x.it", "path": "me/calendars?$top=50", "prefer": "outlook.timezone=\"Europe/Rome\""});
        let (s, body) = cal("key", &[], ok.clone()).await;
        assert_eq!((s, serde_json::from_str::<Value>(&body).unwrap()["value"][0]["Id"].as_str()), (200, Some("k1")));
        assert_eq!(cal(TOKEN, &[], ok.clone()).await.0, 401);
        assert_eq!(cal(EVERFLOW, &[], ok.clone()).await.0, 401);
        assert_eq!(cal("key", &[("X-Forwarded-For", "1.2.3.4")], ok).await.0, 404);
        for (b, status) in [
            (json!({"account": "z@x.it", "path": inbox}), 400),
            (json!({"account": "z@x.it", "path": "me/calendarsx"}), 400),
            (json!({"account": "a@x.it", "path": "me/calendars"}), 404),
            (json!({"account": "off@x.it", "path": "me/calendars"}), 503),
        ] {
            assert_eq!(cal("key", &[], b.clone()).await.0, status, "{b}");
        }

        // TeamsRelay down: its mailboxes say so, the others go on; one before this feature has none, without an error
        state.lock().unwrap().list_down = true;
        tokio::time::sleep(std::time::Duration::from_millis(5200)).await;
        let l = tool(port, "communication_accounts", json!({})).await;
        assert_eq!((l["accounts"].as_array().unwrap().len(), l["accounts"][1]["status"].as_str()), (3, Some("failed")));
        assert_eq!(tool(port, "email_list", json!({"account_id": "outlook:a@x.it"})).await["data"]["items"][0]["Id"], "direct");
        let (fresh, _) = app(w.backend);
        let p2 = start(fresh).await;
        let l = tool(p2, "communication_accounts", json!({})).await;
        assert_eq!((l["accounts"].as_array().unwrap().len(), l["errors"].as_object().unwrap().len()), (1, 1));
        assert_eq!(tool(p2, "email_list", json!({"account_id": "outlook:a@x.it"})).await["data"]["items"][0]["Id"], "direct");
        assert_eq!(everflow(p2, json!([list.clone(), read("a@x.it", inbox)])).await.iter().map(|x| x.0).collect::<Vec<_>>(), [200, 200]);
        state.lock().unwrap().old_webapp = true;
        let p3 = start(app(w.backend).0).await;
        let l = tool(p3, "communication_accounts", json!({})).await;
        assert_eq!((l["accounts"].as_array().unwrap().len(), l["errors"].clone()), (1, json!({})));
        // the agent never answered: a relay could be saying one of its mailboxes, so none is served
        {
            let mut st = state.lock().unwrap();
            (st.old_webapp, st.list_down, st.agent_down) = (false, false, true);
        }
        let p4 = start(app(w.backend).0).await;
        assert_eq!(tool(p4, "communication_accounts", json!({})).await["accounts"], json!([]));
        assert_eq!(tool(p4, "email_list", json!({"account_id": "outlook:z@x.it"})).await["code"], "PROVIDER_ERROR");
        let _ = std::fs::remove_file(&w.scheduled);
    });
}
