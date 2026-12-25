//! The communication MCP against the real TeamsRelay of `teamsrelay-web` `e2e::serve` (ignored, `RELAY_E2E_DIR`): the real
//! `chat_send` tool, the real relay `/mcp`, the real light agent, over simulated Entra, Graph and Teams chat service. The
//! other process writes `ready.json` (port, relay token, chat names) and takes away the file access asked for with `refuse`.
//! Everything it prints is mocked: it proves the branch code, not the live service.

use base64::Engine;
use communication_mcp::communication::Communication;
use communication_mcp::http::{App, serve};
use communication_mcp::outlook::Outlook;
use communication_mcp::pacing::Pacing;
use communication_mcp::teams::Teams;
use communication_mcp::tokens::Tokens;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef-test";
const POLICY: &str = "A policy of the tenant refuses file access for this account.";

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31 + 2) % 251) as u8).collect()
}

fn file(name: &str, n: usize) -> Value {
    json!({"name": name, "mime_type": "application/octet-stream", "data": base64::engine::general_purpose::STANDARD.encode(bytes(n))})
}

async fn post(port: u16, body: &str) -> String {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("Host", "mcp.test")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    r.text().await.unwrap()
}

async fn tool(port: u16, args: Value) -> Value {
    let body = post(port, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "chat_send", "arguments": args}}).to_string()).await;
    let line = body.lines().find(|l| l.starts_with("data: ")).expect("an SSE answer");
    let v: Value = serde_json::from_str(&line[6..]).unwrap();
    serde_json::from_str(v["result"]["content"][0]["text"].as_str().expect("text")).expect("JSON text")
}

async fn wait_for(path: PathBuf, secs: u64) -> String {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(t) = std::fs::read_to_string(&path) {
            return t;
        }
        assert!(Instant::now() < end, "{} did not appear in {secs} s", path.display());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn touch(dir: &Path, name: &str) {
    std::fs::write(dir.join(name), "").unwrap();
}

#[test]
#[ignore = "needs `e2e::serve` of teamsrelay-web running with the same RELAY_E2E_DIR"]
fn relay_e2e() {
    let dir = PathBuf::from(std::env::var("RELAY_E2E_DIR").expect("RELAY_E2E_DIR"));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let ready: Value = serde_json::from_str(&wait_for(dir.join("ready.json"), 300).await).unwrap();
        let (port, relay_token) = (ready["port"].as_u64().unwrap(), ready["token"].as_str().unwrap().to_string());
        let (notes, member) = (ready["notes"].as_str().unwrap().to_string(), ready["member"].as_str().unwrap().to_string());
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).unwrap();
        // SAFETY: set once, before anything reads it
        unsafe { std::env::set_var("COMMUNICATION_ID_KEY", key.iter().map(|b| format!("{b:02x}")).collect::<String>()) };
        let broker = "http://127.0.0.1:9/api/token-posta";
        let comm = Communication {
            outlook: Outlook::new(Tokens::new(broker, "key").unwrap()),
            google: None,
            teams: Teams::from_env(Some(&format!("http://127.0.0.1:{port}/mcp")), Some(&relay_token)).unwrap(),
            slack: None,
            pacing: Pacing::off(),
            approvals: Default::default(),
            schedule: Default::default(),
        };
        let app = Arc::new(App { comm, token: TOKEN.into(), hosts: ["mcp.test".to_string()].into(), everflow: None, calls: None });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp = listener.local_addr().unwrap().port();
        tokio::task::spawn_local(serve(app, listener, std::future::pending()));
        let send = |chat: &str, extra: Value| {
            let mut a = json!({"account_id": "teams:7", "conversation_id": communication_mcp::identity::handle("teams:7", "conversation", chat)});
            a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            tool(mcp, a)
        };
        let done = |r: &Value| (r["provider"].as_str() == Some("teams") && r["data"]["status"].as_str() == Some("confirmed"), r.to_string());

        // 100 bytes, files only, to the chat with oneself
        let r = send(&notes, json!({"files": [file("mcp-tiny.bin", 100)]})).await;
        assert!(done(&r).0, "{}", done(&r).1);
        println!("mcp: one 100 byte file, files only, to the notes chat: mocked");
        // 4,000,000 bytes (5,333,336 base64 characters) with a caption, to the chat with the other member
        let big = file("mcp-big.bin", 4_000_000);
        assert_eq!(big["data"].as_str().unwrap().len(), 5_333_336);
        let r = send(&member, json!({"text": "mcp caption", "files": [big.clone()]})).await;
        assert!(done(&r).0, "{}", done(&r).1);
        println!("mcp: one 4,000,000 byte file with a caption to the chat with the other member: mocked");
        // the same name again
        let r = send(&member, json!({"text": "mcp caption again", "files": [big]})).await;
        assert!(done(&r).0, "{}", done(&r).1);
        println!("mcp: the same name again: mocked");
        // mentions with files
        let r = send(&member, json!({"text": "@x", "mentions": ["x"], "files": [file("mcp-tiny.bin", 100)]})).await;
        assert_eq!(r["code"], json!("INVALID_INPUT"), "{r}");
        println!("mcp: files with mentions refused INVALID_INPUT: mocked");

        // Graph takes the account's file access away, in the other process
        touch(&dir, "refuse");
        wait_for(dir.join("refused"), 60).await;
        let r = send(&notes, json!({"files": [file("mcp-tiny.bin", 100)]})).await;
        assert_eq!(r["code"], json!("NOT_SENT"), "{r}");
        assert_eq!(r["message"].as_str(), Some(format!("files-policy: {POLICY}").as_str()), "{r}");
        println!("mcp: send without file access refused NOT_SENT files-policy: mocked");
        touch(&dir, "done");
    });
}
