//! The offline end to end proof of the file send (`cfg(test)`, ignored): the real web server, the real light agent loop of
//! one slot, the real phone routes and the real relay MCP, over the simulated Entra, Graph and Teams chat service, on the
//! real `data/` layout, in one process. The communication MCP of the `mcp` crate drives the same server from a second
//! process (`mcp/tests/relay_e2e.rs`). Identities, passwords and tokens are generated when the test starts
//! and live in its own scratch folder. Every result it prints is mocked: it says nothing about the real service.

use crate::agent::files::Reason;
use crate::agent::http::Http;
use crate::agent::run::tests::{Layout, Opts, World};
use crate::agent::testing::run;
use crate::{appdb, auth};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

mod sim;

use sim::{ChatSetup, OID, Rec, Sim, TENANT};

#[derive(Clone, Copy, PartialEq, Debug)]
enum To {
    Notes,
    Member,
}

/// One send of the proof: the name it goes under, the name the drive gives it, its bytes, where it goes and its caption.
struct Case {
    name: &'static str,
    shown: &'static str,
    size: usize,
    salt: usize,
    to: To,
    caption: &'static str,
}

/// The sends in the order they happen: the phone first, then the communication MCP. Each driver repeats the name of its
/// large file, which the drive numbers, and the MCP ends with one through an upload link.
const SENDS: [Case; 7] = [
    Case { name: "phone-tiny.bin", shown: "phone-tiny.bin", size: 100, salt: 1, to: To::Notes, caption: "" },
    Case { name: "phone-big.bin", shown: "phone-big.bin", size: 4_000_000, salt: 1, to: To::Member, caption: "phone caption" },
    Case { name: "phone-big.bin", shown: "phone-big 1.bin", size: 4_000_000, salt: 1, to: To::Member, caption: "phone caption again" },
    Case { name: "mcp-tiny.bin", shown: "mcp-tiny.bin", size: 100, salt: 2, to: To::Notes, caption: "" },
    Case { name: "mcp-big.bin", shown: "mcp-big.bin", size: 4_000_000, salt: 2, to: To::Member, caption: "mcp caption" },
    Case { name: "mcp-big.bin", shown: "mcp-big 1.bin", size: 4_000_000, salt: 2, to: To::Member, caption: "mcp caption again" },
    Case { name: "mcp-large.bin", shown: "mcp-large.bin", size: LARGE, salt: 2, to: To::Notes, caption: "mcp large caption" },
];

const IMAGE_SIZE: usize = 5_000_000;
const LARGE: usize = 60_000_000;
/// The bytes of one upload range of the agent.
const RANGE: usize = 3_276_800;
const NOTES_CHAT: &str = "Me Myself (You)";
const MEMBER_CHAT: &str = "Syn Member";

fn bytes(n: usize, salt: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31 + salt) % 251) as u8).collect()
}

fn digest(b: &[u8]) -> String {
    auth::crypto::hex(&Sha256::digest(b))
}

fn guid() -> String {
    let mut b = auth::crypto::random(16);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = auth::crypto::hex(&b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn secret(kind: &str) -> String {
    format!("simsec-{kind}-{}", auth::crypto::hex(&auth::crypto::random(20)))
}

fn set_env(k: &str, v: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: the world holds TEST_ENV for the whole test, and this is the only test of its process
    unsafe { std::env::set_var(k, v) };
}

/// Written whole and then renamed, so the other process never reads half of it.
fn put(dir: &Path, name: &str, text: &str) {
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, text).expect("scratch file");
    std::fs::rename(tmp, dir.join(name)).expect("scratch rename");
}

/// A memory figure of this process from /proc, in bytes.
fn memory(field: &str) -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("status");
    let line = status.lines().find(|l| l.starts_with(field)).expect("field");
    line.split_whitespace().nth(1).and_then(|n| n.parse::<usize>().ok()).expect("kB") * 1024
}

struct Reply {
    status: u16,
    cookies: Vec<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// The phone app as the server sees it: real HTTP, its own session cookie, the origin of the app.
struct Phone {
    base: String,
    origin: String,
    cookie: String,
}

impl Phone {
    async fn go(&self, method: &str, path: &str, ctype: Option<&str>, body: Vec<u8>, extra: &[(&str, &str)]) -> Reply {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut r = crate::http_client().request(m, format!("{}{path}", self.base)).header("origin", &self.origin).timeout(Duration::from_secs(120));
        if !self.cookie.is_empty() {
            r = r.header("cookie", &self.cookie);
        }
        if let Some(c) = ctype {
            r = r.header("content-type", c);
        }
        for (k, v) in extra {
            r = r.header(*k, *v);
        }
        let res = r.body(body).send().await.expect("the request reached the server");
        let cookies = res.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()).map(String::from).collect();
        let status = res.status().as_u16();
        Reply { status, cookies, body: res.bytes().await.expect("body").to_vec() }
    }

    async fn sign_in(&mut self, email: &str, password: &str) {
        let body = json!({ "email": email, "password": password }).to_string().into_bytes();
        let r = self.go("POST", "/api/auth/sign-in/email", Some("application/json"), body, &[]).await;
        assert_eq!(r.status, 200, "sign-in");
        let pairs: Vec<String> =
            r.cookies.iter().filter_map(|c| c.split(';').next()).filter(|p| p.split_once('=').is_some_and(|(_, v)| !v.is_empty())).map(String::from).collect();
        assert!(!pairs.is_empty(), "the sign-in sets a session cookie");
        self.cookie = pairs.join("; ");
    }

    /// A multipart body of the phone: text fields and one file.
    fn form(fields: &[(&str, &str)], file: (&str, &[u8])) -> (String, Vec<u8>) {
        let boundary = format!("e2e{}", auth::crypto::hex(&auth::crypto::random(8)));
        let mut out: Vec<u8> = vec![];
        for (k, v) in fields {
            out.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").into_bytes());
        }
        out.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n", file.0)
                .into_bytes(),
        );
        out.extend(file.1);
        out.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
        (format!("multipart/form-data; boundary={boundary}"), out)
    }

    async fn post_form(&self, path: &str, fields: &[(&str, &str)], file: (&str, &[u8])) -> Reply {
        let (ctype, body) = Phone::form(fields, file);
        self.go("POST", path, Some(&ctype), body, &[]).await
    }

    /// The command to its end, as the app follows it: the status and the result.
    async fn finished(&self, id: i64) -> Value {
        let end = Instant::now() + Duration::from_secs(150);
        loop {
            let r = self.go("GET", &format!("/api/cmd/{id}"), None, vec![], &[]).await;
            assert_eq!(r.status, 200, "command status");
            let v = r.json();
            if v["status"] != json!("pending") {
                return v;
            }
            assert!(Instant::now() < end, "the command did not end");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// One file as the page sends it, `PUT /api/sendfile/file` and then `POST /api/sendfile`: the id of its command.
    async fn send(&self, s: &Case) -> i64 {
        let chat = if s.to == To::Notes { NOTES_CHAT } else { MEMBER_CHAT };
        let r = self.go("PUT", "/api/sendfile/file", Some("application/octet-stream"), bytes(s.size, s.salt), &[]).await;
        assert_eq!(r.status, 200, "sendfile/file {}", String::from_utf8_lossy(&r.body));
        let mut body = json!({ "name": chat, "file": r.json()["file"], "filename": s.name });
        if !s.caption.is_empty() {
            body["text"] = json!(s.caption);
        }
        let r = self.go("POST", "/api/sendfile", Some("application/json"), body.to_string().into_bytes(), &[]).await;
        assert_eq!(r.status, 200, "sendfile {}", String::from_utf8_lossy(&r.body));
        r.json()["id"].as_i64().expect("command id")
    }
}

fn task_id() -> u64 {
    tokio::task::try_id().map_or(0, |id| id.to_string().parse().expect("task id"))
}

/// The network of the proof: the simulator's, with each request recorded under the task that makes it.
fn tagged(sim: &Sim) -> Http {
    let (inner, tag) = (sim.http(), sim.tag());
    Rc::new(move |r| {
        tag.set(task_id());
        inner(r)
    })
}

fn recs_from(sim: &Sim, from: usize) -> Vec<Rec> {
    sim.recs().into_iter().skip(from).collect()
}

fn touches_graph(r: &Rec) -> bool {
    r.kind.starts_with("graph.") || r.kind.starts_with("upload.") || r.kind == "login.token" || r.kind == "chat.post" || r.kind.starts_with("chat.ams")
}

/// The assertions of the log of both drivers; the text they leave is the summary.
fn check(sim: &Sim, secrets: &[String], other: &str, member_conv: &str, agent_task: u64, refused: usize) -> String {
    let recs = sim.recs();
    let files = sim.files();
    let sent = sim.sent();
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, SENDS.iter().map(|s| s.shown).collect::<Vec<_>>(), "the drive holds the files under the names they were sent with");
    for (f, s) in files.iter().zip(&SENDS) {
        assert_eq!((f.size, f.sha256.as_str()), (s.size, digest(&bytes(s.size, s.salt)).as_str()), "bytes of {}", s.shown);
    }
    let ranges: Vec<String> = recs.iter().filter(|r| r.kind == "upload.range").map(|r| r.range.clone().expect("a range")).collect();
    let want: Vec<String> =
        SENDS.iter().flat_map(|s| (0..s.size).step_by(RANGE).map(|a| format!("bytes {a}-{}/{}", (a + RANGE).min(s.size) - 1, s.size))).collect();
    assert!(recs.iter().filter(|r| r.kind.starts_with("upload.")).all(|r| !r.authz), "no upload request carries Authorization");
    assert_eq!(recs.iter().filter(|r| r.kind == "graph.session").count(), SENDS.len(), "one upload session per send");
    let (members, notes): (Vec<_>, Vec<_>) = SENDS.iter().zip(&files).partition(|(s, _)| s.to == To::Member);
    let links = sim.links();
    assert_eq!(links.len(), members.len(), "one link per send to the chat with the other member");
    for (item, kind, scope, _, people) in &links {
        assert_eq!((kind.as_str(), scope.as_str()), ("view", "users"), "a link of another type or scope");
        assert!(members.iter().any(|(_, f)| f.id == *item) && !notes.iter().any(|(_, f)| f.id == *item));
        assert_eq!(people, &vec![other.to_string()], "granted to the other member only");
    }
    let asks = sim.link_asks();
    assert_eq!(asks.len(), members.len());
    assert!(asks.iter().all(|a| a.body == json!({ "type": "view", "scope": "users" })), "createLink asks for a view link of scope users");
    let grants = sim.grant_asks();
    assert_eq!(grants.len(), members.len());
    assert!(grants.iter().all(|g| g.body == json!({ "recipients": [{ "objectId": other }], "roles": ["read"] })), "permission/grant names the member");
    assert_eq!(recs.iter().filter(|r| r.kind == "graph.permissions").count(), members.len(), "one permissions readback per share");
    assert_eq!(recs.iter().filter(|r| r.kind == "graph.link").count(), members.len());
    assert_eq!(recs.iter().filter(|r| r.kind == "graph.grant").count(), members.len());

    // each file send is a task of the agent of its own: its requests are those recorded under the task of its upload
    // session, which tells them from the periodic reads of the loop, whose task is the loop's
    let sessions: Vec<u64> = recs.iter().filter(|r| r.kind == "graph.session").map(|r| r.task).collect();
    assert_eq!(sessions.len(), SENDS.len(), "one upload session per send");
    let mut tasks = sessions.clone();
    tasks.sort_unstable();
    tasks.dedup();
    assert_eq!(tasks.len(), SENDS.len(), "every send runs as a task of its own");
    assert!(!tasks.contains(&agent_task), "the loop of the agent sends nothing itself");
    let loop_reads = recs.iter().filter(|r| r.kind == "chat.csa" && r.task == agent_task).count();
    assert!(loop_reads > 0, "the periodic reads of the loop ran");
    assert!(
        recs.iter().filter(|r| r.kind == "chat.csa").all(|r| r.task == agent_task || tasks.contains(&r.task)),
        "every members read is the loop's or a send's"
    );
    let mut member_reads = vec![];
    let mut readbacks = vec![];
    for (i, (s, &task)) in SENDS.iter().zip(&sessions).enumerate() {
        let own: Vec<&Rec> = recs.iter().filter(|r| r.task == task).collect();
        let count = |k: &str| own.iter().filter(|r| r.kind == k).count();
        let first = |k: &str| own.iter().position(|r| r.kind == k);
        let reads: Vec<usize> = own.iter().enumerate().filter(|(_, r)| r.kind == "chat.csa").map(|(i, _)| i).collect();
        assert_eq!(count("chat.post"), 1, "one message POST for {}", s.shown);
        let mine: Vec<_> = links.iter().filter(|l| l.0 == files[i].id).collect();
        if s.to == To::Member {
            assert_eq!(reads.len(), 2, "members read twice for {}", s.shown);
            for k in ["graph.link", "graph.grant", "graph.permissions"] {
                assert_eq!(count(k), 1, "one {k} request for {}", s.shown);
            }
            assert_eq!(mine.len(), 1, "one link of the item of {}", s.shown);
            assert_eq!((mine[0].1.as_str(), mine[0].2.as_str(), &mine[0].4), ("view", "users", &vec![other.to_string()]), "the link of {}", s.shown);
            let last_range = own.iter().rposition(|r| r.kind == "upload.range").expect("an upload range");
            let first_range = first("upload.range").expect("an upload range");
            let (link, grant) = (first("graph.link").expect("a link"), first("graph.grant").expect("a grant"));
            let (permissions, post) = (first("graph.permissions").expect("a permissions readback"), first("chat.post").expect("a message"));
            assert!(reads[0] < first_range, "the first members read precedes the uploads of {}", s.shown);
            assert!(last_range < link && link < grant && grant < permissions, "upload, link, grant, readback in order for {}", s.shown);
            assert!(permissions < reads[1] && reads[1] < post, "the second members read follows the readback and precedes the message of {}", s.shown);
            member_reads.push(reads.len());
            readbacks.push(count("graph.permissions"));
        } else {
            assert!(reads.is_empty(), "no members read for the chat with oneself");
            assert!(mine.is_empty(), "no link for the chat with oneself");
            for k in ["graph.link", "graph.grant", "graph.permissions"] {
                assert_eq!(count(k), 0, "no {k} request for {}", s.shown);
            }
        }
    }
    const EXPECTED: [&str; 19] = [
        "login.token",
        "login.token.teams",
        "graph.drive",
        "graph.folder",
        "graph.probe",
        "graph.session",
        "graph.link",
        "graph.grant",
        "graph.permissions",
        "upload.range",
        "chat.csa",
        "chat.people",
        "chat.presence",
        "chat.messages",
        "chat.notes.last",
        "chat.post",
        "chat.ams.create",
        "chat.ams.put",
        "chat.ams.view",
    ];
    let odd: Vec<&str> = recs.iter().map(|r| r.kind).filter(|k| !EXPECTED.contains(k)).collect();
    assert!(odd.is_empty(), "requests that are not an expected route: {odd:?}");
    // the messages
    let with_files: Vec<_> = sent.iter().filter(|m| m.body["properties"]["files"].is_string()).collect();
    assert_eq!(with_files.len(), SENDS.len());
    for ((m, s), f) in with_files.iter().zip(&SENDS).zip(&files) {
        assert_eq!(m.conv, if s.to == To::Notes { "48:notes" } else { member_conv }, "conversation of {}", s.shown);
        let list: Vec<Value> = serde_json::from_str(m.body["properties"]["files"].as_str().expect("files")).expect("files JSON");
        assert_eq!(list.len(), 1);
        let one = &list[0];
        assert_eq!((one["id"].as_str(), one["itemid"].as_str()), (Some(f.etag_guid.as_str()), Some(f.etag_guid.as_str())));
        assert_eq!(one["fileName"].as_str(), Some(s.shown));
        let url = if s.to == To::Notes { f.web_dav_url.clone() } else { links.iter().find(|l| l.0 == f.id).expect("link").3.clone() };
        let what = if s.to == To::Notes { "item" } else { "users link" };
        assert!(one["objectUrl"].as_str() == Some(url.as_str()), "the message opens the {what} of {}", s.shown);
        let content = m.body["content"].as_str().unwrap_or("");
        if s.caption.is_empty() {
            assert_eq!(content, "", "a files-only message has no caption paragraph");
        } else {
            assert!(content.contains(s.caption) && content.starts_with("<p>"), "caption of {}", s.shown);
        }
    }
    let image: Vec<_> = sent.iter().filter(|m| !m.body["properties"]["files"].is_string()).collect();
    assert_eq!(image.len(), 1);
    assert_eq!(image[0].conv, member_conv);
    assert_eq!(image[0].body["amsreferences"].as_array().map(Vec::len), Some(1), "the 5 MB image went inline");
    assert!(image[0].body["content"].as_str().unwrap_or("").contains("AMSImage"));
    assert_eq!(sim.images(), vec![("image/png".to_string(), IMAGE_SIZE)]);
    assert_eq!(sent.len(), SENDS.len() + 1, "no other message");
    assert!(recs[refused..].iter().filter(|r| touches_graph(r)).all(|r| r.kind == "graph.drive"), "nothing past the drive probe once refused");

    let hosts: BTreeMap<String, usize> = recs.iter().fold(BTreeMap::new(), |mut m, r| {
        *m.entry(format!("{} {}", r.host, r.method)).or_default() += 1;
        m
    });
    assert!(hosts.keys().all(|k| {
        ["login.microsoftonline.com", "graph.microsoft.com", "teams.microsoft.com", "presence.teams.microsoft.com", "eu-api.asm.skype.com"]
            .iter()
            .any(|h| k.starts_with(h))
    }));
    assert_eq!((sim.stray(), sim.open_uploads()), (0, 0));
    assert!(sim.unhandled().is_empty(), "requests of the chat hosts without a route: {:?}", sim.unhandled());

    let mut out = String::from("mocked: end to end proof of the branch code over simulated Entra, Graph and Teams chat service; nothing live\n");
    for (k, n) in &hosts {
        out.push_str(&format!("requests {k}: {n}\n"));
    }
    out.push_str(&format!("ranges: {}\n", ranges.join(", ")));
    out.push_str(&format!(
        "files: {} sha256 equal, links: {} (scope users), grants: {}, member reads per share: {member_reads:?}, permissions readbacks per share: {readbacks:?}\n",
        files.len(),
        links.len(),
        grants.len()
    ));
    out.push_str(&format!("messages: {} files + 1 inline image, no link of another scope\nstray {}\n", with_files.len(), sim.stray()));
    for s in secrets {
        assert!(!out.contains(s.as_str()), "a secret is in the summary");
    }
    out
}

async fn proof() {
    let dir = PathBuf::from(std::env::var("RELAY_E2E_DIR").expect("RELAY_E2E_DIR"));
    let (email, password) = ("owner@e2e.example".to_string(), secret("pw"));
    let (relay_token, auth_secret) = (secret("mcp"), secret("auth"));
    let secrets = vec![password.clone(), relay_token.clone(), auth_secret.clone()];
    let (other, member_conv) = (guid(), format!("19:{}@unq.gbl.spaces", auth::crypto::hex(&auth::crypto::random(8))));

    let sim = Sim::new();
    let w = Rc::new(World::with(Opts { http: Some(tagged(&sim)), layout: Layout::Data, me: Some((TENANT, OID)) }));
    set_env("APP_DB", w.data.join("app.db"));
    set_env("BETTER_AUTH_SECRET", &auth_secret);
    set_env("ADMIN_EMAIL", &email);
    set_env("ADMIN_PASSWORD", &password);
    set_env("MCP_TOKEN", &relay_token);
    appdb::with(|c| {
        auth::rows::migrate(c)?;
        appdb::migrate(c)
    })
    .expect("tables");
    crate::sync_env_admin().await.expect("the user");
    let owner = auth::rows::user_by_email(&email).expect("user row").expect("the user exists").id;
    appdb::with(|c| c.execute("INSERT INTO teams_accounts(slot, owner_id, added) VALUES(7, ?, ?)", rusqlite::params![owner, crate::web::now_s()]))
        .expect("slot");
    appdb::set_light(7, true).expect("light");

    let iso = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let mri = |oid: &str| format!("8:orgid:{oid}");
    sim.chat(ChatSetup {
        oid: OID.into(),
        name: "Me Myself".into(),
        upn: "me@e2e.example".into(),
        chats: vec![json!({
            "id": member_conv, "isOneOnOne": true, "isRead": true,
            "members": [{ "mri": mri(OID) }, { "mri": mri(&other) }],
            "lastMessage": { "id": "1", "content": "<p>hello</p>", "originalArrivalTime": iso },
        })],
        people: vec![(mri(&other), MEMBER_CHAT.into())],
        seed: vec![("48:notes".into(), "notes".into())],
    });
    // the account is identified by the agent from its own token, as in the service
    *w.l.me.borrow_mut() = (String::new(), String::new());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    set_env("APP_URL", format!("http://localhost:{port}"));
    let (stop_server, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::task::spawn_local(crate::server::serve(listener, async move {
        let _ = stopped.await;
    }));
    let stop = Rc::new(Cell::new(false));
    let agent_task = Rc::new(Cell::new(0u64));
    let agent = tokio::task::spawn_local({
        let (w, stop, id) = (w.clone(), stop.clone(), agent_task.clone());
        async move {
            id.set(task_id());
            w.serve(stop).await
        }
    });
    let health = tokio::task::spawn_local({
        let (w, stop) = (w.clone(), stop.clone());
        async move {
            while !stop.get() {
                w.health().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });

    let mut phone = Phone { base: format!("http://127.0.0.1:{port}"), origin: format!("http://localhost:{port}"), cookie: String::new() };
    phone.sign_in(&email, &password).await;
    println!("phone: signed in: mocked");

    // Graph refuses the account its files: the send fails with the sentence of its reason, and nothing goes out
    sim.refuse_files(true);
    let before = sim.recs().len();
    let id = phone.send(&Case { name: "refused.bin", shown: "", size: 100, salt: 9, to: To::Notes, caption: "" }).await;
    let ended = phone.finished(id).await;
    assert_eq!(ended["status"], json!("failed"), "{ended}");
    assert_eq!((ended["result"]["reason"].as_str(), ended["result"]["detail"].as_str()), (Some("no-grant"), Some("scope")));
    assert_eq!(Reason::parse("no-grant").expect("reason").sentence(), "Microsoft gave this account no access to its OneDrive.");
    assert!(recs_from(&sim, before).iter().filter(|r| touches_graph(r)).all(|r| r.kind == "login.token"), "a refused redeem sends nothing");
    println!("phone: send refused no-grant scope: mocked");
    sim.refuse_files(false);

    for s in &SENDS[..3] {
        let id = phone.send(s).await;
        let ended = phone.finished(id).await;
        assert_eq!(ended["status"], json!("done"), "{} {ended}", s.shown);
    }
    println!("phone: three files sent (tiny to the notes, large with caption twice to the chat): mocked");
    let mut png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend(bytes(IMAGE_SIZE - png.len(), 3));
    let r = phone.post_form("/api/sendimage", &[("name", MEMBER_CHAT)], ("pic.png", &png)).await;
    assert_eq!(r.status, 200, "sendimage {}", String::from_utf8_lossy(&r.body));
    let ended = phone.finished(r.json()["id"].as_i64().expect("id")).await;
    assert_eq!(ended["status"], json!("done"), "{ended}");
    println!("phone: 5 MB image sent inline: mocked");

    put(&dir, "ready.json", &json!({ "port": port, "token": relay_token, "notes": NOTES_CHAT, "member": MEMBER_CHAT }).to_string());
    let end = Instant::now() + Duration::from_secs(300);
    let mut refused = None;
    let mut before = None;
    while !dir.join("done").exists() {
        if refused.is_none() && dir.join("refuse").exists() {
            sim.refuse_files(true);
            refused = Some(sim.recs().len());
            put(&dir, "refused", "");
            println!("phone: Graph refuses the account its files from here: mocked");
        }
        // the peak of this process while the large file crosses it; the simulated drive keeps one copy of it
        if before.is_none() && dir.join("measure").exists() {
            std::fs::write("/proc/self/clear_refs", "5").expect("clear_refs");
            before = Some(memory("VmRSS:"));
            put(&dir, "measuring", "");
        }
        if let Some(b) = before
            && dir.join("measured").exists()
            && !dir.join("memory").exists()
        {
            let grew = memory("VmHWM:").saturating_sub(b);
            assert!(grew < LARGE + 30_000_000, "the relay grew by {grew} bytes");
            put(&dir, "memory", &format!("peak memory of the relay up {grew}, the {LARGE} of the simulated drive included"));
        }
        assert!(Instant::now() < end, "the MCP driver did not finish in 300 s");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let refused = refused.expect("the MCP driver asked for the refusal");
    let summary = check(&sim, &secrets, &other, &member_conv, agent_task.get(), refused);
    put(&dir, "summary.txt", &summary);
    print!("{summary}");
    stop.set(true);
    let _ = agent.await;
    let _ = health.await;
    let _ = stop_server.send(());
    let _ = server.await;
}

#[test]
#[ignore = "driven by mcp/tests/relay_e2e.rs through RELAY_E2E_DIR: run by the end to end runner"]
fn serve() {
    run(proof());
}
