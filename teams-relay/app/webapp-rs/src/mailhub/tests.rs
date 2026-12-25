//! The hub over HTTP: the real server, a relay played by a websocket client, the internal routes as the communication
//! service calls them.

use super::*;
use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn the_rules_of_both_sides() {
    let v: Value = serde_json::from_str(include_str!("../mail-rules.json")).unwrap();
    for (list, pass) in [("allowed", true), ("refused", false)] {
        for c in v[list].as_array().unwrap() {
            assert_eq!(allowed(c[0].as_str().unwrap(), c[1].as_str().unwrap()), pass, "{c}");
        }
    }
    assert!(!allowed("GET", &format!("me/messages/{}", "a".repeat(MAX_PATH))));
    assert!(header_ok("prefer", "outlook.timezone=\"Europe/Rome\"", false) && header_ok("content-range", "bytes 0-9/10", true));
    for (k, v, up) in [("authorization", "Bearer x", false), ("cookie", "a=b", false), ("prefer", "a\r\nb: c", false), ("content-range", "bytes 0-9/10", false), ("content-range", "x", true)] {
        assert!(!header_ok(k, v, up), "{k}");
    }
    assert!(address_ok("me@contoso.example") && !address_ok("me") && !address_ok("a@b") && !address_ok("a b@c.it") && !address_ok("a@x.it\n"));
}

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn relay(port: u16, token: &str, origin: bool) -> Result<Client, u16> {
    let mut r = format!("ws://127.0.0.1:{port}{RELAY_MAIL_PATH}").into_client_request().unwrap();
    r.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    if origin {
        r.headers_mut().insert("origin", "https://teams.example.com".parse().unwrap());
    }
    match tokio_tungstenite::connect_async(r).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("{e}"),
    }
}

/// The next message of the server that is no ping.
async fn next(ws: &mut Client) -> Value {
    loop {
        if let Message::Text(t) = ws.next().await.expect("open").expect("frame") {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v.get("ping").is_none() {
                return v;
            }
        }
    }
}

async fn hello_as(ws: &mut Client, address: &str, state: &str) -> Value {
    ws.send(Message::Text(json!({ "hello": { "address": address, "state": state } }).to_string().into())).await.unwrap();
    next(ws).await
}

async fn accounts(port: u16) -> Value {
    let r = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/api/mail/accounts")).bearer_auth(TOKEN).send().await.unwrap();
    serde_json::from_slice(&r.bytes().await.unwrap()).unwrap()
}

async fn ask(port: u16, body: Value) -> (u16, String, Vec<u8>) {
    let r = reqwest::Client::new().post(format!("http://127.0.0.1:{port}/api/mail/request")).bearer_auth(TOKEN).body(body.to_string()).send().await.unwrap();
    let outlook = r.headers().get("x-mail-status").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    (r.status().as_u16(), outlook, r.bytes().await.unwrap().to_vec())
}

fn code(b: &[u8]) -> String {
    serde_json::from_slice::<Value>(b).unwrap()["code"].as_str().unwrap().to_string()
}

/// The slots of the two relays, of one stopped and of another user, each with its token.
fn world(dir: &std::path::Path) -> Vec<(i64, String)> {
    std::fs::create_dir_all(dir).unwrap();
    // SAFETY: the tests that set the environment hold TEST_ENV
    unsafe {
        std::env::set_var("APP_DB", dir.join("app.db"));
        std::env::set_var("ADMIN_EMAIL", "admin@teamsrelay.test");
        std::env::set_var("MCP_TOKEN", TOKEN);
    }
    appdb::with(appdb::migrate).unwrap();
    appdb::with(|c| c.execute_batch(r#"CREATE TABLE IF NOT EXISTS "user"(id TEXT PRIMARY KEY, email TEXT NOT NULL); INSERT INTO "user"(id, email) VALUES('admin-id', 'admin@teamsrelay.test')"#)).unwrap();
    ["admin-id", "admin-id", "admin-id", "someone-else"]
        .into_iter()
        .map(|u| {
            let slot = appdb::claim_slot(u, None).unwrap();
            let token = crate::relay::new_relay_token();
            appdb::set_relay_token(slot, &crate::relay::relay_digest(&token)).unwrap();
            (slot, token)
        })
        .collect()
}

#[test]
fn the_hub_over_http() {
    let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::env::temp_dir().join(format!("trweb-mail-{}-{}", std::process::id(), crate::web::now_ms()));
    let slots = world(&dir);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::task::spawn_local(crate::server::serve(listener, std::future::pending()));
        let get = json!({ "account": "ME@contoso.example", "method": "GET", "path": "me/MailFolders/Inbox" });

        // the socket: the token of a relay and nothing else, never from a web page
        assert_eq!(relay(port, "wrong", false).await.err(), Some(403));
        assert_eq!(relay(port, TOKEN, false).await.err(), Some(403));
        assert_eq!(relay(port, &slots[0].1, true).await.err(), Some(403));

        // the internal routes: MCP_TOKEN, no page, no session, nothing that came through Caddy, no relay token
        let url = format!("http://127.0.0.1:{port}/api/mail/accounts");
        let bare = reqwest::Client::new();
        assert_eq!(bare.get(&url).send().await.unwrap().status(), 401);
        assert_eq!(bare.get(&url).bearer_auth(&slots[0].1).send().await.unwrap().status(), 401);
        for h in ["x-forwarded-for", "x-forwarded-host", "origin", "cookie"] {
            assert_eq!(bare.get(&url).bearer_auth(TOKEN).header(h, "x").send().await.unwrap().status(), 404, "{h}");
        }
        assert_eq!(accounts(port).await, json!({ "accounts": [] }));
        assert_eq!(ask(port, get.clone()).await.0, 404);

        // a relay says its mailbox and is asked; the answer comes in pieces, bytes as they are
        let mut a = relay(port, &slots[0].1, false).await.unwrap();
        assert_eq!(hello_as(&mut a, "Me@Contoso.example", "ok").await, json!({ "accepted": true }));
        assert_eq!(accounts(port).await["accounts"], json!([{ "address": "me@contoso.example", "slot": slots[0].0, "online": true, "status": "ok", "message": "" }]));
        let run = tokio::task::spawn_local(ask(port, json!({ "account": "me@contoso.example", "method": "PATCH", "path": "me/messages/x", "headers": { "prefer": "p" }, "body": "{\"IsRead\":true}" })));
        let q = next(&mut a).await;
        let mut said = q.clone();
        said.as_object_mut().unwrap().remove("id");
        assert_eq!(said, json!({ "method": "PATCH", "path": "me/messages/x", "headers": { "prefer": "p" }, "body": "{\"IsRead\":true}" }));
        let id = q["id"].as_u64().unwrap();
        let piece = |id: u64, b: &[u8]| Message::Binary([&(id as u32).to_be_bytes()[..], b].concat().into());
        a.send(Message::Text(json!({ "id": id, "status": 429, "size": 6, "headers": { "content-type": "application/json", "retry-after": "7", "set-cookie": "s=1" } }).to_string().into())).await.unwrap();
        a.send(piece(id, b"\x00\xff{")).await.unwrap();
        a.send(piece(id + 7, b"nobody asked")).await.unwrap();
        a.send(piece(id, b"}\r\n")).await.unwrap();
        assert_eq!(run.await.unwrap(), (200, "429".into(), b"\x00\xff{}\r\n".to_vec()));

        // several at a time, answered in another order
        let two: Vec<_> = (0..2).map(|_| tokio::task::spawn_local(ask(port, get.clone()))).collect();
        let (q1, q2) = (next(&mut a).await, next(&mut a).await);
        for (q, n) in [(&q2, 2), (&q1, 1)] {
            a.send(Message::Text(json!({ "id": q["id"], "status": 200, "size": 1 }).to_string().into())).await.unwrap();
            a.send(piece(q["id"].as_u64().unwrap(), n.to_string().as_bytes())).await.unwrap();
        }
        let mut bodies = vec![];
        for t in two {
            bodies.push(t.await.unwrap().2);
        }
        bodies.sort();
        assert_eq!(bodies, [b"1".to_vec(), b"2".to_vec()]);

        // what no relay may be asked never reaches the socket
        for bad in [
            json!({ "account": "me@contoso.example", "method": "GET", "path": "users/b@x.it/messages" }),
            json!({ "account": "me@contoso.example", "method": "GET", "path": "me/messages/..%2F..%2Fusers" }),
            json!({ "account": "me@contoso.example", "method": "GET", "path": "https://evil.example/me/messages" }),
            json!({ "account": "me@contoso.example", "method": "GET", "path": "me/messages", "headers": { "authorization": "Bearer x" } }),
            json!({ "account": "me@contoso.example", "method": "POST", "path": "me/messages", "bytes": "AA==" }),
            json!({ "account": "me@contoso.example", "method": "GET", "path": "me/messages", "url": "https://evil.example" }),
        ] {
            let (s, _, b) = ask(port, bad.clone()).await;
            assert_eq!((s, code(&b).as_str()), (400, "refused"), "{bad}");
        }

        // the errors of the relay, in the words of the server
        for (said, status) in [("signin", 409), ("timeout", 504), ("unreachable", 502), ("too_large", 413), ("a private text", 502)] {
            let run = tokio::task::spawn_local(ask(port, get.clone()));
            let id = next(&mut a).await["id"].clone();
            a.send(Message::Text(json!({ "id": id, "error": said, "message": "private" }).to_string().into())).await.unwrap();
            let (s, _, b) = run.await.unwrap();
            assert_eq!(s, status, "{said}");
            assert!(!String::from_utf8_lossy(&b).contains("private"));
        }

        // a token serves its own account: not the mailbox of another one, nor a second one
        let mut b = relay(port, &slots[1].1, false).await.unwrap();
        assert_eq!(hello_as(&mut b, "me@contoso.example", "ok").await["refused"], "another account serves this mailbox");
        assert_eq!(hello_as(&mut b, "not an address", "ok").await["refused"], "not an address");
        assert_eq!(hello_as(&mut a, "boss@contoso.example", "ok").await["refused"], "this account serves another mailbox");
        // refused: it is not asked any more until it says its own again
        assert_eq!(ask(port, get.clone()).await.0, 503);
        assert_eq!(hello_as(&mut a, "me@contoso.example", "signin").await, json!({ "accepted": true }));
        let (s, _, body) = ask(port, get.clone()).await;
        assert_eq!((s, code(&body).as_str()), (409, "signin"));
        assert_eq!(accounts(port).await["accounts"][0]["status"], "signin");
        assert_eq!(hello_as(&mut b, "two@contoso.example", "ok").await, json!({ "accepted": true }));

        // the account of another user, and one stopped: never listed nor asked
        let mut other = relay(port, &slots[3].1, false).await.unwrap();
        assert_eq!(hello_as(&mut other, "other@contoso.example", "ok").await, json!({ "accepted": true }));
        let mut stopped = relay(port, &slots[2].1, false).await.unwrap();
        assert_eq!(hello_as(&mut stopped, "stopped@contoso.example", "ok").await, json!({ "accepted": true }));
        appdb::set_slot_stopped(slots[2].0, true).unwrap();
        let listed: Vec<Value> = accounts(port).await["accounts"].as_array().unwrap().iter().map(|x| x["address"].clone()).collect();
        assert_eq!(listed, [json!("me@contoso.example"), json!("two@contoso.example")]);
        for address in ["other@contoso.example", "stopped@contoso.example"] {
            assert_eq!(ask(port, json!({ "account": address, "method": "GET", "path": "me/messages" })).await.0, 404);
        }

        // the computer goes away with a request open: an error at once, then offline at once, the address kept
        assert_eq!(hello_as(&mut a, "me@contoso.example", "ok").await, json!({ "accepted": true }));
        let run = tokio::task::spawn_local(ask(port, get.clone()));
        next(&mut a).await;
        drop(a);
        let (s, _, body) = run.await.unwrap();
        assert_eq!((s, code(&body).as_str()), (502, "lost"));
        let at = Instant::now();
        let (s, _, body) = ask(port, get.clone()).await;
        assert_eq!((s, code(&body).as_str()), (503, "offline"));
        assert!(at.elapsed() < Duration::from_secs(1));
        assert_eq!(accounts(port).await["accounts"][0], json!({ "address": "me@contoso.example", "slot": slots[0].0, "online": false, "status": "offline", "message": "Its computer is off or not connected" }));

        // a token replaced: the socket opened with the old one serves nothing more, the new one may name a mailbox again
        let new = crate::relay::new_relay_token();
        appdb::set_relay_token(slots[1].0, &crate::relay::relay_digest(&new)).unwrap();
        assert_eq!(hello_as(&mut b, "two@contoso.example", "ok").await["refused"], "the token of the relay was replaced");
        assert_eq!(relay(port, &slots[1].1, false).await.err(), Some(403));
        let mut c = relay(port, &new, false).await.unwrap();
        assert_eq!(hello_as(&mut c, "three@contoso.example", "ok").await, json!({ "accepted": true }));

        // an answer longer than it said ends the socket
        let run = tokio::task::spawn_local(ask(port, json!({ "account": "three@contoso.example", "method": "GET", "path": "me/messages" })));
        let id = next(&mut c).await["id"].as_u64().unwrap();
        c.send(Message::Text(json!({ "id": id, "status": 200, "size": 1 }).to_string().into())).await.unwrap();
        c.send(piece(id, b"xx")).await.unwrap();
        assert_eq!(code(&run.await.unwrap().2), "lost");
    });
    // SAFETY: as above
    unsafe { std::env::set_var("MCP_TOKEN", "") };
    let _ = std::fs::remove_dir_all(&dir);
}

/// A computer that sleeps leaves its socket open: silence ends it.
#[test]
fn a_silent_relay_is_given_up() {
    let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::env::temp_dir().join(format!("trweb-mail-silent-{}-{}", std::process::id(), crate::web::now_ms()));
    let slots = world(&dir);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::task::spawn_local(crate::server::serve(listener, std::future::pending()));
        let mut a = relay(port, &slots[0].1, false).await.unwrap();
        assert_eq!(hello_as(&mut a, "me@contoso.example", "ok").await, json!({ "accepted": true }));
        let id = LINKS.with(|l| l.borrow()[&slots[0].0].id);
        with_link(slots[0].0, id, |l| l.heard = Instant::now() - SILENT);
        // the socket stays open on this side and says nothing
        let end = Instant::now() + PING_EVERY + Duration::from_secs(5);
        while state_of(slots[0].0) == "ok" && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(accounts(port).await["accounts"][0]["online"], false);
        drop(a);
    });
    // SAFETY: as above
    unsafe { std::env::set_var("MCP_TOKEN", "") };
    let _ = std::fs::remove_dir_all(&dir);
}
