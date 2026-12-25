//! The light agent end to end on a fake network (test/agent/light-loop.test.ts, session-renewal.test.ts,
//! light-status.test.ts, native-calls.test.ts).

use super::*;
use crate::agent::calls::JoinDispatchError;
use crate::agent::calls::fake::{Handle, Started, spawner};
use crate::agent::chatsvc::merge_thread_properties;
use crate::agent::commands::{LIGHT_UNSUPPORTED, Lane, Reads, run_light_commands};
use crate::agent::config::{Env, load};
use crate::agent::devices::{AppDb, StatusPageRow};
use crate::agent::hold;
use crate::agent::http::Response;
use crate::agent::session::MicrosoftSession;
use crate::agent::store::{CaptureId, CaptureState};
use crate::agent::testing::{Net, Seen, response, run, temp_dir};
use crate::agent::token::StoredToken;
use serde_json::Map;
use std::path::PathBuf;

const ME: &str = "me-oid";

fn mri(oid: &str) -> String {
    format!("8:orgid:{oid}")
}

fn iso(minutes_ago: i64) -> String {
    jiff::Timestamp::from_millisecond(now_ms() - minutes_ago * 60_000).expect("ts").strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn one_to_one(id: &str, oid: &str, text: &str, minutes_ago: i64, read: bool) -> Value {
    json!({ "id": id, "isOneOnOne": true, "isRead": read, "members": [{ "mri": mri(ME) }, { "mri": mri(oid) }], "lastMessage": { "id": minutes_ago.to_string(), "content": format!("<p>{text}</p>"), "originalArrivalTime": iso(minutes_ago) } })
}

/// What the light agent pushed: kind, title, body, chat.
#[derive(Default)]
struct FakeNotify {
    log: RefCell<Vec<(String, String, String, String)>>,
}

impl FakeNotify {
    fn of(&self, kind: &str) -> Vec<(String, String, String)> {
        self.log.borrow().iter().filter(|x| x.0 == kind).map(|x| (x.1.clone(), x.2.clone(), x.3.clone())).collect()
    }
}

impl Notify for FakeNotify {
    fn message<'a>(&'a self, title: &'a str, body: &'a str, chat: &'a str) -> LocalBoxFuture<'a, ()> {
        self.log.borrow_mut().push(("message".into(), title.into(), body.into(), chat.into()));
        Box::pin(async {})
    }
    fn alert<'a>(&'a self, title: &'a str, body: &'a str) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("alert".into(), title.into(), body.into(), String::new()));
        Box::pin(async { 1 })
    }
    fn notice<'a>(&'a self, title: &'a str, body: &'a str) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("notice".into(), title.into(), body.into(), String::new()));
        Box::pin(async { 1 })
    }
    fn call<'a>(&'a self, caller: &'a str, state: &'a str, since: i64, _: i64, _: bool) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("call".into(), caller.into(), state.into(), since.to_string()));
        Box::pin(async { 1 })
    }
    fn device_count(&self) -> usize {
        1
    }
}

type Route = Rc<dyn Fn(&Seen) -> Option<Response>>;

/// How a world lies on disk: everything in one folder, or as the supervisor and the web app lay it out under `data`.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Layout {
    #[default]
    Flat,
    Data,
}

/// What a world is built on: `http` is the network of the agent and of its token, with the world's synthetic Teams
/// routes as fallback when `http` leaves a request unhandled; `me` is the tenant and the object id of the account.
#[derive(Default)]
pub(crate) struct Opts {
    pub(crate) http: Option<crate::agent::http::Http>,
    pub(crate) layout: Layout,
    pub(crate) me: Option<(&'static str, &'static str)>,
}

pub(crate) struct World {
    pub(crate) l: Rc<Light>,
    pub(crate) net: Net,
    routes: Rc<RefCell<Vec<Route>>>,
    notify: Rc<FakeNotify>,
    pub(crate) dir: PathBuf,
    /// the data directory and the folder of the slot in it
    pub(crate) data: PathBuf,
    pub(crate) slot_dir: PathBuf,
    _env: Option<std::sync::MutexGuard<'static, ()>>,
    pub(crate) chats: Rows,
    pub(crate) feed: Rows,
    workers: Started,
}

pub(crate) type Rows = Rc<RefCell<Vec<Value>>>;

fn ok(body: Value) -> Option<Response> {
    Some(response(200, &[], &body.to_string()))
}

fn copy_req(r: &crate::agent::http::Request) -> crate::agent::http::Request {
    crate::agent::http::Request { method: r.method, url: r.url.clone(), headers: r.headers.clone(), body: r.body.clone(), timeout: r.timeout, label: r.label }
}

fn teams_route(s: &Seen, chats: &Rows, feed: &Rows) -> Option<Response> {
    let parsed = url::Url::parse(&s.url).ok()?;
    let host = parsed.host_str()?;
    if host == "login.microsoftonline.com" && parsed.path().ends_with("/oauth2/v2.0/token") {
        let body = s.text();
        return body.contains("grant_type=refresh_token").then(|| response(200, &[], r#"{"access_token":"t","expires_in":3600}"#));
    }
    if host != "teams.microsoft.com" && host != "presence.teams.microsoft.com" {
        return None;
    }
    let u = &s.url;
    if u.contains("/api/csa/") {
        return Some(response(200, &[], &json!({ "chats": *chats.borrow() }).to_string()));
    }
    if u.contains("/beta/users/fetch") {
        let people: Vec<Value> = s
            .json()
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|m| {
                let m = m.as_str().unwrap_or("");
                let last = m.split(':').next_back().unwrap_or("");
                json!({ "mri": m, "displayName": format!("Person {last}"), "givenName": last })
            })
            .collect();
        return Some(response(200, &[], &json!({ "value": people }).to_string()));
    }
    if u.contains("getpresence") {
        let p: Vec<Value> = s
            .json()
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|x| json!({ "mri": x["mri"], "presence": { "availability": "Away", "activity": "Away" } }))
            .collect();
        return Some(response(200, &[], &Value::Array(p).to_string()));
    }
    if u.contains("48%3Anotifications") {
        let messages: Vec<Value> = feed
            .borrow()
            .iter()
            .map(|n| json!({ "id": n["mid"], "properties": { "activity": n["activity"].to_string(), "isread": if n["read"] == json!(false) { "false" } else { "true" } } }))
            .collect();
        return Some(response(200, &[], &json!({ "messages": messages }).to_string()));
    }
    if u.contains("48%3Anotes") || u.contains("pageSize=50") {
        return Some(response(200, &[], r#"{"messages":[]}"#));
    }
    if u.contains("presence.teams.microsoft.com/v1/me/") {
        return Some(response(200, &[], ""));
    }
    Some(response(404, &[], "{}"))
}

impl World {
    pub(crate) fn new(extra: &[(&str, &str)]) -> World {
        World::build(extra, Opts::default())
    }

    pub(crate) fn with(o: Opts) -> World {
        World::build(&[], o)
    }

    /// An `Http` that leaves every request to the world's routes, for wrapping in `Hold` or a test filter.
    pub(crate) fn pass() -> crate::agent::http::Http {
        crate::agent::testing::pass()
    }

    fn build(extra: &[(&str, &str)], o: Opts) -> World {
        // a test that sets the environment does it around a world on the real layout, which holds the lock for it
        let env_lock = (o.layout == Layout::Data).then(|| crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner()));
        let dir = temp_dir();
        let (data, slot_dir) = match o.layout {
            Layout::Flat => (dir.clone(), dir.clone()),
            Layout::Data => (dir.join("data"), dir.join("data").join("7")),
        };
        std::fs::create_dir_all(&slot_dir).expect("slot folder");
        let (tenant, oid) = o.me.unwrap_or(if o.layout == Layout::Data { (TID_A, OID_A) } else { ("tenant", ME) });
        let mut env: Env = [("ACCOUNT", "7"), ("DOMAIN", "relay.example"), ("LIGHT_POLL", "60")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        env.insert("DB_PATH".into(), slot_dir.join("messages.db").display().to_string());
        env.insert("APP_DB".into(), data.join("app.db").display().to_string());
        for (k, v) in extra {
            env.insert(k.to_string(), v.to_string());
        }
        let config = load(&env).expect("config");
        let store = Store::open(&config.db_path).expect("store");
        store.set_state(key::ME, r#"{"name":"Me Myself","email":"","tenant":"","av":"","logo":""}"#);
        StoredToken {
            refresh_token: "rt".into(),
            client_id: "client".into(),
            tenant_id: tenant.into(),
            region: "emea".into(),
            expires_on: now_s() + 20 * 3600,
            capture_id: None,
        }
        .save(&config.light_token_file)
        .expect("token");
        let net = Net::new();
        let strict_fallback = o.http.is_some();
        let routes: Rc<RefCell<Vec<Route>>> = Rc::default();
        let (chats, feed): (Rows, Rows) = Default::default();
        let (r, c, f) = (routes.clone(), chats.clone(), feed.clone());
        net.script(move |s| {
            if let Some(found) = r.borrow().iter().rev().find_map(|route| route(s)) {
                return Ok(found);
            }
            if let Some(found) = teams_route(s, &c, &f) {
                return Ok(found);
            }
            if strict_fallback { Err(format!("unexpected request {} {}", s.method, s.url)) } else { Ok(response(404, &[], "{}")) }
        });
        let fallback = net.http();
        let http: crate::agent::http::Http = match o.http {
            None => fallback,
            Some(injected) => Rc::new(move |req: crate::agent::http::Request| {
                let (injected, fallback) = (injected.clone(), fallback.clone());
                Box::pin(async move {
                    match injected(copy_req(&req)).await {
                        Err(e) if e == crate::agent::testing::UNHANDLED => fallback(req).await,
                        other => other,
                    }
                })
            }),
        };
        let notify = Rc::new(FakeNotify::default());
        let (spawn, workers) = spawner();
        let l = Light::new(Parts {
            token: Rc::new(Token::new(config.light_token_file.clone(), config.shared_broker.clone(), http.clone())),
            config,
            store,
            notifier: notify.clone(),
            http,
            calls_wanted: Box::new(|| true),
            status: None,
            spawn,
        });
        *l.me.borrow_mut() = (oid.into(), "Me Myself".into());
        World { l, net, routes, notify, dir, data, slot_dir, _env: env_lock, chats, feed, workers }
    }

    /// Where the web app leaves the files of a command.
    pub(crate) fn uploads(&self) -> PathBuf {
        let dir = self.slot_dir.join("uploads");
        std::fs::create_dir_all(&dir).expect("uploads");
        dir
    }

    /// Runs the commands until none is pending and no file task runs; a world that does not settle fails the test.
    pub(crate) async fn drain(&self) {
        for _ in 0..1000 {
            run_light_commands(&self.l, &self.reads(), Lane::All).await;
            tokio::task::yield_now().await;
            if self.l.store.pending_commands().is_empty() && self.l.file_task.borrow().is_none() && self.l.download_handle.borrow().is_none() {
                return;
            }
        }
        panic!("the commands did not settle");
    }

    /// The loop of the agent as the end to end test runs it: the commands every 100 ms, the reads every 5 s, until `stop`.
    pub(crate) async fn serve(&self, stop: Rc<Cell<bool>>) {
        let mut round = 0u32;
        while !stop.get() {
            run_light_commands(&self.l, &self.reads(), Lane::All).await;
            if round.is_multiple_of(50) {
                let reads = self.reads();
                (reads.list)().await;
                (reads.activity)().await;
            }
            round += 1;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The health row as the agent writes it each round. `serve` runs the commands and the reads only, and the relay tools
    /// act only on an account whose health row is fresh.
    pub(crate) async fn health(&self) {
        write_health(&self.l).await;
    }

    /// A route of the test, before the ones given earlier.
    pub(crate) fn on(&self, f: impl Fn(&Seen) -> Option<Response> + 'static) {
        self.routes.borrow_mut().push(Rc::new(f));
    }

    pub(crate) fn reads(&self) -> Reads {
        super::reads(&self.l)
    }

    pub(crate) fn requests(&self, part: &str) -> Vec<Seen> {
        self.net.requests().into_iter().filter(|s| s.url.contains(part)).collect()
    }

    fn chat_names(&self) -> Vec<(String, String)> {
        self.l.store.chats().into_iter().map(|c| (c.name, c.presence)).collect()
    }

    pub(crate) async fn commands(&self) {
        run_light_commands(&self.l, &self.reads(), Lane::All).await;
    }
}

/// Messages of a conversation, and 201 for whatever is sent.
fn chatsvc(messages: Value) -> impl Fn(&Seen) -> Option<Response> {
    move |s| {
        if !s.url.contains("/api/chatsvc/") || s.url.contains("48%3A") {
            return None;
        }
        if s.method == "GET" && s.url.contains("/messages?") {
            return ok(json!({ "messages": messages }));
        }
        Some(response(201, &[], r#"{"OriginalArrivalTime":1793700000000}"#))
    }
}

async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn keeps_its_own_presence_active_from_the_loop() {
    run(async {
        let w = World::new(&[]);
        let abort = Abort::new();
        let a = abort.clone();
        w.on(move |s| {
            if s.url.contains("/api/csa/") {
                a.abort();
            }
            None
        });
        run_light(w.l.clone(), abort).await;
        assert_eq!(w.requests("/v1/me/reportmyactivity/").len(), 1);
        assert_eq!(w.requests("/v1/me/endpoints/").len(), 1);
    });
}

#[test]
fn saves_the_list_with_names_presence_and_the_chat_with_yourself_and_pushes_only_after_the_first_read() {
    run(async {
        let w = World::new(&[]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 30, true)];
        let time = iso(60);
        w.on(move |s| {
            if s.url.contains("48%3Anotes") { ok(json!({ "messages": [{ "id": "5", "content": "<p>todo</p>", "originalarrivaltime": time }] })) } else { None }
        });
        assert!(read_list(&w.l).await);
        assert_eq!(w.chat_names(), [("Person anna".into(), "away".into()), ("Me Myself (You)".into(), String::new())]);
        assert_eq!(w.l.store.get_state(key::PRESENCE), "away");
        assert!(w.notify.of("message").is_empty());
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "are you there?", 0, false)];
        w.on(chatsvc(json!([])));
        assert!(read_list(&w.l).await);
        assert_eq!(w.notify.of("message"), [("Person anna".into(), "are you there?".into(), "Person anna".into())]);
        assert_eq!(w.requests("fetchShortProfile").len(), 1);
        settle().await;
    });
}

#[test]
fn names_a_chat_neither_look_up_knows_from_its_messages_read_once_per_last_message() {
    run(async {
        let w = World::new(&[]);
        let mut chat = one_to_one("19:ext@unq.gbl.spaces", "ext", "mine", 5, true);
        chat["isLastMessageFromMe"] = json!(true);
        *w.chats.borrow_mut() = vec![chat.clone()];
        let named = Rc::new(Cell::new(false));
        let n = named.clone();
        w.on(move |s| {
            if s.url.contains("/beta/users/fetch") {
                return ok(json!({ "value": [] }));
            }
            if s.url.contains("19%3Aext%40unq.gbl.spaces") && s.url.contains("pageSize=50") {
                let messages = if n.get() {
                    json!([{ "from": format!("https://x/v1/users/ME/contacts/{}", mri("ext")), "imdisplayname": "Esterno Persona" }])
                } else {
                    json!([])
                };
                return ok(json!({ "messages": messages }));
            }
            None
        });
        read_list(&w.l).await;
        read_list(&w.l).await;
        assert_eq!(w.requests("19%3Aext%40unq.gbl.spaces").len(), 1);
        assert!(w.chat_names().is_empty());
        named.set(true);
        chat["lastMessage"]["id"] = json!("1");
        *w.chats.borrow_mut() = vec![chat];
        read_list(&w.l).await;
        assert_eq!(w.requests("19%3Aext%40unq.gbl.spaces").len(), 2);
        assert_eq!(w.chat_names().iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["Esterno Persona"]);
    });
}

#[test]
fn opens_a_chat_through_chatsvc_and_marks_it_read() {
    run(async {
        let w = World::new(&[]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
        read_list(&w.l).await;
        w.on(chatsvc(json!([{ "id": "1793690000000", "messagetype": "RichText/Html", "content": "<p>hello</p>", "imdisplayname": "Person anna", "from": format!("https://x/contacts/{}", mri("anna")) }])));
        let id = w.l.store.enqueue("open", "Person anna", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        assert_eq!(w.l.store.messages("Person anna").iter().map(|m| m["text"].clone()).collect::<Vec<_>>(), [json!("hello")]);
        assert_eq!(w.l.store.get_state(key::ACTIVE_CHAT), "Person anna");
        settle().await;
        assert!(w.net.requests().iter().any(|s| s.url.contains("consumptionhorizon")));
        // a chat the list does not have, with its reason
        let id = w.l.store.enqueue("open", "Nobody", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("failed"));
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(id)), r#"{"reason":"not-listed"}"#);
        // what needs the Teams page is refused
        let id = w.l.store.enqueue("hangup", "x", "{}");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("failed"));
    });
}

#[test]
fn an_open_of_a_chat_chatsvc_refuses_fails_as_no_access_and_keeps_the_saved_messages() {
    run(async {
        let w = World::new(&[]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
        read_list(&w.l).await;
        w.on(chatsvc(json!([{ "id": "1793690000000", "messagetype": "RichText/Html", "content": "<p>hello</p>", "imdisplayname": "Person anna", "from": format!("https://x/contacts/{}", mri("anna")) }])));
        let id = w.l.store.enqueue("open", "Person anna", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        settle().await;
        // the account left the meeting of another organization: chatsvc keeps its messages from it
        w.on(|s| (s.method == "GET" && s.url.contains("19%3Aanna") && s.url.contains("/messages?")).then(|| response(403, &[], r#"{"errorCode":209}"#)));
        let id = w.l.store.enqueue("open", "Person anna", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("failed"));
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(id)), r#"{"reason":"no-access"}"#);
        assert_eq!(w.l.store.messages("Person anna").len(), 1);
        // read all the same, on Teams past the messages it no longer gives (the removal of the account among them)
        settle().await;
        let marks: Vec<String> = w
            .requests("consumptionhorizon")
            .iter()
            .filter(|s| s.method == "PUT")
            .map(|s| s.json()["consumptionhorizon"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(marks.len(), 2);
        assert!(marks[0].starts_with("1793690000000;"));
        let at: i64 = marks[1].split(';').next().unwrap_or("").parse().expect("mid");
        assert!(at > now_ms() - 60_000, "{}", marks[1]);
        // another failure of the service stays unreadable
        w.on(|s| (s.method == "GET" && s.url.contains("19%3Aanna") && s.url.contains("/messages?")).then(|| response(500, &[], "{}")));
        let id = w.l.store.enqueue("open", "Person anna", "");
        w.commands().await;
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(id)), r#"{"reason":"unreadable"}"#);
    });
}

#[test]
fn an_open_chat_marks_its_unread_activity_items_read_on_teams() {
    run(async {
        let w = World::new(&[]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
        read_list(&w.l).await;
        let item = |id: i64, mid: &str, thread: &str, read: bool| json!({ "mid": mid, "read": read, "activity": { "activityId": id, "activityType": "mentionInChat", "activityTimestamp": iso(1), "sourceThreadId": thread, "sourceUserImDisplayName": "Person anna" } });
        *w.feed.borrow_mut() =
            vec![item(1, "m1", "19:anna@unq.gbl.spaces", false), item(2, "m2", "19:anna@unq.gbl.spaces", true), item(3, "m3", "19:other@thread.v2", false)];
        read_feed(&w.l).await;
        w.on(chatsvc(json!([{ "id": "1793690000000", "messagetype": "RichText/Html", "content": "<p>hello</p>", "imdisplayname": "Person anna", "from": format!("https://x/contacts/{}", mri("anna")) }])));
        let id = w.l.store.enqueue("open", "Person anna", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        settle().await;
        let marks: Vec<(String, Value)> =
            w.net.requests().into_iter().filter(|s| s.method == "PUT" && s.url.contains("name=isread")).map(|s| (s.url.clone(), s.json())).collect();
        assert_eq!(marks.len(), 1);
        assert!(marks[0].0.contains("/conversations/48%3Anotifications/messages/m1/properties?name=isread"), "{}", marks[0].0);
        assert_eq!(marks[0].1, json!({ "isread": "true" }));
        assert_eq!(w.l.store.unread_activity(), ["3"]);
    });
}

#[test]
fn saves_the_image_of_a_message_with_the_chatsvc_token_once() {
    // AMS, and its Teams gateway
    for ams in
        ["https://eu-api.asm.skype.com/v1/objects/0-weu-d2-abc/views/imgo", "https://it-prod.asyncgw.teams.microsoft.com/v1/objects/0-itn-d3-abc/views/imgo"]
    {
        saves_the_image_from(ams);
    }
}

fn saves_the_image_from(ams: &'static str) {
    run(async {
        let w = World::new(&[]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
        read_list(&w.l).await;
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0];
        jpeg.extend(std::iter::repeat_n(1u8, 2000));
        let image = jpeg.clone();
        w.on(move |s| {
            (s.url == ams).then(|| {
                if s.header("Authorization") == Some("Bearer t") {
                    Response { status: 200, headers: vec![("Content-Type".into(), "image/jpeg".into())], body: image.clone() }
                } else {
                    response(401, &[], "")
                }
            })
        });
        let content = format!(r#"<p><img src="{ams}" width="833" height="250" itemtype="http://schema.skype.com/AMSImage"></p>"#);
        w.on(chatsvc(json!([{ "id": "1793690000000", "messagetype": "RichText/Html", "content": content, "imdisplayname": "Person anna", "from": format!("https://x/contacts/{}", mri("anna")) }])));
        for _ in 0..2 {
            let id = w.l.store.enqueue("open", "Person anna", "");
            w.commands().await;
            assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        }
        let im = w.l.store.messages("Person anna")[0]["images"][0].clone();
        assert_eq!((im["w"].clone(), im["h"].clone(), im.get("url").cloned()), (json!(833), json!(250), None));
        let f = im["f"].as_str().expect("file").to_string();
        assert!(regex::Regex::new(r"^[0-9a-f]{16}\.jpg$").expect("fixed").is_match(&f), "{f}");
        assert_eq!(std::fs::read(w.dir.join("media").join(&f)).expect("image"), jpeg);
        assert_eq!(w.net.requests().iter().filter(|s| s.url == ams).count(), 1);
        settle().await;
    });
}

#[test]
fn sends_through_chatsvc_to_the_conversation_of_the_chat_and_tags_people_with_their_mri() {
    run(async {
        let w = World::new(&[]);
        let group = json!({ "id": "19:g@thread.v2", "title": "Team", "members": [{ "mri": mri(ME) }, { "mri": mri("anna") }, { "mri": mri("marco") }], "lastMessage": { "id": "1", "content": "x", "originalArrivalTime": iso(1) } });
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true), group];
        read_list(&w.l).await;
        w.on(chatsvc(json!([])));
        let id = w.l.store.enqueue("send", "Person anna", "see you");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        let post = w.net.requests().into_iter().find(|s| s.method == "POST" && s.url.contains("/api/chatsvc/")).expect("post");
        assert!(post.url.contains(&crate::js::encode_uri_component("19:anna@unq.gbl.spaces")));
        assert_eq!(post.json()["content"], "<p>see you</p>");
        w.net.clear();
        let parts = json!({ "parts": [{ "text": "hi " }, { "mention": "Person anna" }, { "text": " ok?" }] }).to_string();
        let id = w.l.store.enqueue("sendmentions", "Team", &parts);
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        let body = w.net.requests().into_iter().find(|s| s.method == "POST" && s.url.contains("/api/chatsvc/")).expect("post").json();
        assert_eq!(body["content"], r#"<p>hi <span itemtype="http://schema.skype.com/Mention" itemscope="" itemid="0">Person anna</span> ok?</p>"#);
        let mentions: Value = serde_json::from_str(body["properties"]["mentions"].as_str().expect("mentions")).expect("json");
        assert_eq!(mentions, json!([{ "itemid": 0, "mri": mri("anna"), "mentionType": "person", "displayName": "Person anna" }]));
        settle().await;
    });
}

#[test]
fn a_relay_edits_its_own_messages_with_people_tagged_and_tags_nobody_it_does_not_find() {
    run(async {
        let w = World::new(&[("LOCAL_RELAY", "1")]);
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
        read_list(&w.l).await;
        w.on(chatsvc(json!([])));
        // the author of a message, asked before it is edited
        w.on(|s| {
            let from = if s.url.ends_with("/messages/100") { ME } else { "anna" };
            (s.method == "GET" && !s.url.contains("/messages?") && s.url.contains("/messages/"))
                .then(|| response(200, &[], &json!({ "from": format!("https://teams.microsoft.com/v1/users/ME/contacts/{}", mri(from)) }).to_string()))
        });
        let status = |id| w.l.store.command_status(id);
        let puts = || w.net.requests().into_iter().filter(|s| s.method == "PUT" && s.url.contains("/messages/")).collect::<Vec<_>>();
        let args = |mid: &str, who: &str| json!({ "mid": mid, "parts": [{ "text": "hi " }, { "mention": who }] }).to_string();

        let id = w.l.store.enqueue("editmentions", "Person anna", &args("100", "Person anna"));
        w.commands().await;
        assert_eq!(status(id).as_deref(), Some("done"));
        assert!(puts()[0].url.ends_with("/messages/100"));
        assert_eq!(puts()[0].json()["content"], r#"<p>hi <span itemtype="http://schema.skype.com/Mention" itemscope="" itemid="0">Person anna</span></p>"#);
        assert!(puts()[0].json()["properties"]["mentions"].as_str().expect("mentions").contains(&mri("anna")));

        // somebody else's message, a person who is not in the chat: nothing goes
        let other = w.l.store.enqueue("editmentions", "Person anna", &args("200", "Person anna"));
        let nobody = w.l.store.enqueue("editmentions", "Person anna", &args("100", "Nobody Here"));
        let send = w.l.store.enqueue("sendmentions", "Person anna", &json!({ "parts": [{ "mention": "Nobody Here" }] }).to_string());
        w.commands().await;
        assert_eq!([status(other), status(nobody), status(send)].map(|s| s.unwrap_or_default()), ["failed", "failed", "failed"]);
        assert_eq!(puts().len(), 1);
        assert!(!w.net.requests().iter().any(|s| s.method == "POST" && s.url.contains("/api/chatsvc/")));

        // the id of what was sent, as the browser agent keeps it
        let sent = w.l.store.enqueue("send", "Person anna", "ok");
        w.commands().await;
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(sent)), r#"{"mid":"1793700000000"}"#);
        settle().await;
    });
}

#[test]
fn a_relay_says_why_a_call_or_a_download_failed_and_places_no_old_call() {
    run(async {
        let w = World::new(&[("LOCAL_RELAY", "1")]);
        let result = |id| w.l.store.get_state(&crate::state::cmd_result_key(id));
        let late = w.l.store.enqueue_at(now_s() - 30, "call", "Person anna", "");
        let unknown = w.l.store.enqueue("call", "Person anna", "");
        let elsewhere = w.l.store.enqueue("download", "https://contoso.example/x", r#"{"name":"x"}"#);
        w.commands().await;
        assert_eq!(result(late), r#"{"reason":"late"}"#);
        assert_eq!(result(unknown), r#"{"reason":"no-call"}"#);
        assert_eq!(result(elsewhere), r#"{"reason":"not-sharepoint"}"#);
        assert_eq!([late, unknown, elsewhere].map(|id| w.l.store.command_status(id).unwrap_or_default()), ["failed", "failed", "failed"]);
    });
}

#[test]
fn a_relay_saves_the_first_chats_before_anyone_opens_them_and_marks_none_read() {
    run(async {
        let w = World::new(&[("LOCAL_RELAY", "1")]);
        *w.chats.borrow_mut() = ["anna", "bruno", "carla"].iter().map(|p| one_to_one(&format!("19:{p}@unq.gbl.spaces"), p, "hello", 1, false)).collect();
        read_list(&w.l).await;
        w.on(chatsvc(json!([{ "id": "1", "messagetype": "Text", "imdisplayname": "Anna", "from": "x", "content": "hello" }])));
        let mut tried = HashSet::new();
        prefetch_chats(&w.l, &mut tried).await;
        assert_eq!(tried.len(), 2);
        for _ in 0..3 {
            prefetch_chats(&w.l, &mut tried).await;
        }
        assert_eq!(w.l.store.messages("Person carla").len(), 1);
        assert_eq!(w.requests("/messages?view").iter().filter(|s| !s.url.contains("48%3A")).count(), 3);
        assert!(w.requests("consumptionhorizon").is_empty());
    });
}

#[test]
fn a_relay_shows_who_read_your_last_messages_of_the_chat_on_screen() {
    run(async {
        let w = World::new(&[("LOCAL_RELAY", "1")]);
        let group = json!({ "id": "19:g@thread.v2", "title": "Team", "members": [{ "mri": mri(ME) }, { "mri": mri("anna") }, { "mri": mri("marco") }], "lastMessage": { "id": "1", "content": "x", "originalArrivalTime": iso(1) } });
        *w.chats.borrow_mut() = vec![one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true), group];
        read_list(&w.l).await;
        let from_me = |id: &str| json!({ "id": id, "messagetype": "Text", "imdisplayname": "Me", "from": mri(ME), "content": "hello" });
        w.on(chatsvc(json!([from_me("100"), from_me("200"), from_me("300")])));
        w.on(|s| {
            let mark = |who: &str, at: &str| json!({ "id": mri(who), "consumptionhorizon": format!("{at};{at};1") });
            s.url
                .ends_with("/consumptionhorizons")
                .then(|| response(200, &[], &json!({ "consumptionhorizons": [mark(ME, "300"), mark("anna", "250"), mark("marco", "100")] }).to_string()))
        });
        let shown = |chat: &str| {
            w.l.store.set_state(key::ACTIVE_CHAT, chat);
            crate::agent::run::mark_viewing(&w.l.store, chat, 0);
        };
        // nothing on screen: nothing asked
        read_receipts(&w.l).await.expect("receipts");
        assert!(w.requests("/consumptionhorizons").is_empty());

        shown("Person anna");
        save_chat(&w.l, "Person anna").await.expect("saved");
        read_receipts(&w.l).await.expect("receipts");
        let status = || w.l.store.messages("Person anna").iter().map(|m| m["status"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        assert_eq!(status(), ["Sent", "Seen", "Sent"]);
        save_chat(&w.l, "Person anna").await.expect("saved");
        assert_eq!(status(), ["Sent", "Seen", "Sent"], "the next read keeps it");

        shown("Team");
        save_chat(&w.l, "Team").await.expect("saved");
        read_receipts(&w.l).await.expect("receipts");
        save_chat(&w.l, "Team").await.expect("saved");
        let read_by: Vec<Value> = w.l.store.messages("Team").iter().map(|m| m["readby"].clone()).collect();
        assert_eq!(
            read_by,
            [
                json!({ "label": "Read by 2 of 2", "names": ["Person anna", "Person marco"] }),
                json!({ "label": "Read by 1 of 2", "names": ["Person anna"] }),
                json!({ "label": "Read by 0 of 2", "names": [] }),
            ]
        );
    });
}

fn call(id: i64, minutes_ago: i64, caller: &str, read: bool) -> Value {
    json!({ "activity": { "activityId": id, "activityType": "call", "activitySubtype": "missedCall", "activityTimestamp": iso(minutes_ago), "sourceUserImDisplayName": caller }, "read": read })
}

#[test]
fn pushes_a_missed_call_once_after_the_first_feed_read() {
    run(async {
        let w = World::new(&[]);
        *w.feed.borrow_mut() = vec![call(1, 90, "Old Caller", true)];
        read_feed(&w.l).await;
        assert!(w.notify.of("notice").is_empty());
        w.feed.borrow_mut().insert(0, call(2, 0, "New Caller", false));
        read_feed(&w.l).await;
        read_feed(&w.l).await;
        assert_eq!(w.notify.of("notice").iter().map(|n| n.0.as_str()).collect::<Vec<_>>(), ["Missed call from New Caller"]);
        assert_eq!(w.l.store.missed_calls().iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["2", "1"]);
    });
}

#[test]
fn at_its_start_pushes_the_calls_that_came_while_the_account_changed_mode_not_those_of_weeks_ago() {
    run(async {
        let w = World::new(&[]);
        *w.feed.borrow_mut() = vec![call(3, 2, "Caller 3", true), call(2, 30 * 24 * 60, "Caller 2", true), call(1, 60, "Caller 1", true)];
        w.l.store.set_state("calls_told", r#"["1"]"#);
        read_feed(&w.l).await;
        assert_eq!(w.notify.of("notice").iter().map(|n| n.0.as_str()).collect::<Vec<_>>(), ["Missed call from Caller 3"]);
    });
}

#[test]
fn tells_the_web_app_when_microsoft_refused_the_sign_in() {
    run(async {
        let w = World::new(&[]);
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":2,"refused":false}"#);
        w.on(|s| s.url.contains("/oauth2/v2.0/token").then(|| response(400, &[], r#"{"error":"invalid_grant"}"#)));
        assert!(!read_list(&w.l).await);
        assert!(w.l.signed_out.get());
        assert!(w.l.sign_in().refused);
    });
}

/// Starts the calling worker of the slot on a fake spawn: discovery answered, the worker handle returned.
async fn worker(w: &World) -> Rc<Handle> {
    w.on(|s| s.url.contains("/authsvc/").then(|| response(200, &[], r#"{"tokens":{"skypeToken":"test"},"regionGtms":{}}"#)));
    sync_native_calls(&w.l, true).await.expect("calls");
    w.workers.borrow().last().expect("worker").2.clone()
}

#[test]
fn the_calling_worker_of_a_relay_takes_its_sound_to_the_server_with_the_token_of_the_relay() {
    run(async {
        let url = "wss://relay.example/api/call/audio/socket";
        let w = World::new(&[("LOCAL_RELAY", "1"), ("NATIVE_CALLS", "1"), ("CALL_AUDIO_URL", url), ("CALL_AUDIO_TOKEN", "relay-token")]);
        worker(&w).await;
        let env = w.workers.borrow()[0].1.clone();
        assert_eq!((env["CALL_AUDIO_URL"].as_str(), env.contains_key("CALL_AUDIO_TOKEN")), (url, false));
        assert_eq!(std::fs::read_to_string(&env["CALL_AUDIO_TOKEN_FILE"]).expect("token"), "relay-token");
    });
}

#[test]
fn the_calling_worker_starts_isolated_records_the_call_and_answers_commands() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1"), ("CALLING_HOST", "/opt/calling-host.mjs")]);
        w.l.list.borrow_mut().members.insert("thread".into(), vec![mri("peer")]);
        w.l.list.borrow_mut().names.insert("thread".into(), "Peer".into());
        let h = worker(&w).await;
        let (script, env) = (w.workers.borrow()[0].0.clone(), w.workers.borrow()[0].1.clone());
        assert_eq!(script, "/opt/calling-host.mjs");
        assert_eq!(
            (env["ACCOUNT"].as_str(), env["DOMAIN"].as_str(), env["CALL_AUDIO_URL"].as_str(), env["CALLING_OID"].as_str()),
            ("7", "relay.example", "wss://relay.example/api/call/audio/socket?a=7", ME)
        );
        h.say.send(json!({ "stage": "worker-ready" })).expect("say");
        h.say.send(json!({ "call": { "caller": mri("peer"), "since": 123, "seen": 124, "ringing": true, "active": false } })).expect("say");
        settle().await;
        assert_eq!(w.l.store.get_state(key::CALL_AUDIO), "1");
        assert_eq!(serde_json::from_str::<Value>(&w.l.store.get_state(key::CALL)).expect("call")["caller"], "Peer");
        assert_eq!(w.notify.of("call"), [("Peer".into(), "ringing".into(), "123".into())]);
        let calls = w.l.calls.borrow().clone().expect("calls");
        let reply = h.clone();
        tokio::task::spawn_local(async move {
            settle().await;
            let id = reply.worker.sent.borrow()[0]["id"].clone();
            reply.say.send(json!({ "command": id, "ok": true })).expect("say");
        });
        let mut args = serde_json::Map::new();
        args.insert("since".into(), json!(123));
        assert!(calls.command("answer", args).await);
        assert_eq!(h.worker.sent.borrow()[0], json!({ "id": 1, "op": "answer", "since": 123 }));
        h.say
            .send(json!({ "call": { "caller": mri("peer"), "since": 123, "seen": 130, "ringing": false, "active": false, "ended": true, "answered": true } }))
            .expect("say");
        h.say
            .send(json!({ "call": { "caller": mri("peer"), "since": 123, "seen": 131, "ringing": false, "active": false, "ended": true, "answered": true } }))
            .expect("say");
        settle().await;
        assert_eq!(crate::slotdb::SlotReader::open(&w.l.config.db_path).expect("db").call_log().len(), 1);
        assert_eq!(w.notify.of("call").len(), 2);
        let token = std::fs::read_to_string(w.dir.join("calling-audio-token")).expect("token");
        assert_eq!(token.len(), 64);
        calls.stop();
        assert_eq!(*h.worker.kills.borrow(), [libc::SIGTERM]);
        h.exit(Some(0), None);
        settle().await;
        assert_eq!(w.l.store.get_state(key::CALL_AUDIO), "0");
    });
}

#[test]
fn the_calling_settings_reach_the_worker_environment() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1"), ("CALLING_MEDIA", "gstreamer"), ("CALLING_TURN_PROBE", "0")]);
        worker(&w).await;
        let env = w.workers.borrow()[0].1.clone();
        assert_eq!(
            (env["CALLING_MEDIA"].as_str(), env["CALLING_TURN_PROBE"].as_str()),
            ("gstreamer", "0"),
            "the worker gets the values as given, the worker validates them"
        );
    });
}

#[test]
fn the_call_command_goes_to_the_one_other_person_of_the_chat() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        w.l.list.borrow_mut().ids.insert("Other".into(), "thread".into());
        w.l.list.borrow_mut().members.insert("thread".into(), vec![mri("other")]);
        let h = worker(&w).await;
        let reply = h.clone();
        tokio::task::spawn_local(async move {
            settle().await;
            let id = reply.worker.sent.borrow()[0]["id"].clone();
            reply.say.send(json!({ "command": id, "ok": true })).expect("say");
        });
        let id = w.l.store.enqueue("call", "Other", "");
        w.commands().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        assert_eq!(h.worker.sent.borrow()[0], json!({ "id": 1, "op": "call", "thread": "thread", "peer": mri("other"), "name": "Other" }));
        // a call control only in its own lane, an open only in the other
        let answer = w.l.store.enqueue("answer", "Peer", r#"{"since":1}"#);
        let open = w.l.store.enqueue("open", "Nobody", "");
        run_light_commands(&w.l, &w.reads(), Lane::Other).await;
        assert_eq!((w.l.store.command_status(answer).as_deref(), w.l.store.command_status(open).as_deref()), (Some("pending"), Some("failed")));
    });
}

#[test]
fn starts_the_worker_when_calls_are_on_and_stops_it_when_switched_off() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        let h = worker(&w).await;
        sync_native_calls(&w.l, true).await.expect("calls");
        assert_eq!(w.workers.borrow().len(), 1);
        sync_native_calls(&w.l, false).await.expect("calls");
        assert_eq!(*h.worker.kills.borrow(), [libc::SIGTERM]);
        assert!(w.l.calls.borrow().is_none());
    });
}

#[test]
fn on_a_shared_account_the_worker_starts_only_with_a_token_of_a_teams_app() {
    run(async {
        let w = World::new(&[
            ("NATIVE_CALLS", "1"),
            ("SHARED_BROKER_URL", "http://agent"),
            ("SHARED_BROKER_KEY", "k"),
            ("SHARED_BROKER_ACCOUNT", "me@example.com"),
            ("SHARED_BROKER_REGION", "emea"),
        ]);
        let app = Rc::new(RefCell::new("27922004-5251-4030-b22d-91ecd9a37ea4".to_string()));
        let a = app.clone();
        w.on(move |s| {
            s.url.contains("/api/token-resource").then(|| {
                let token = format!("x.{}.x", crate::js::base64_url(json!({ "appid": *a.borrow(), "exp": 9_999_999_999i64 }).to_string().as_bytes()));
                response(200, &[], &json!({ "token": token }).to_string())
            })
        });
        w.on(|s| s.url.contains("/authsvc/").then(|| response(200, &[], r#"{"tokens":{"skypeToken":"test"},"regionGtms":{}}"#)));
        sync_native_calls(&w.l, true).await.expect("calls");
        sync_native_calls(&w.l, true).await.expect("calls");
        assert!(w.workers.borrow().is_empty());
        *app.borrow_mut() = "1fec8e78-bce4-4aaf-ab1b-5451cc387264".into();
        w.l.token.renew_all();
        sync_native_calls(&w.l, true).await.expect("calls");
        assert_eq!(w.workers.borrow().len(), 1);
        assert!(w.l.calls.borrow().is_some());
    });
}

#[test]
fn a_token_refresh_the_worker_asks_for_that_fails_ends_it() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        let h = worker(&w).await;
        w.on(|s| s.url.contains("/authsvc/").then(|| response(403, &[], "no")));
        h.say.send(json!({ "refreshToken": true })).expect("say");
        for _ in 0..50 {
            if !h.worker.kills.borrow().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*h.worker.kills.borrow(), [libc::SIGTERM]);
    });
}

#[test]
fn a_worker_that_does_not_answer_a_command_in_30_s_is_ended() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().expect("runtime");
    tokio::task::LocalSet::new().block_on(&rt, async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        let h = worker(&w).await;
        let calls = w.l.calls.borrow().clone().expect("calls");
        assert!(!calls.command("answer", serde_json::Map::new()).await);
        assert_eq!(*h.worker.kills.borrow(), [libc::SIGTERM]);
    });
}

#[test]
fn starts_no_worker_when_stopped_while_it_cleaned_up_the_last_registration() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        std::fs::write(
            w.dir.join("owned-registration.json"),
            r#"{"endpoint":"0f8fad5b-d9cb-469f-a165-70867728950e","registrar":"https://teams.microsoft.com/registrar/prod/v2/registrations"}"#,
        )
        .expect("marker");
        let calls = NativeCalls::new(&w.l, w.l.spawn.clone());
        let c = calls.clone();
        w.on(move |s| {
            if s.url.contains("/registrar/") {
                c.stop();
                return Some(response(204, &[], ""));
            }
            s.url.contains("/authsvc/").then(|| response(200, &[], r#"{"tokens":{"skypeToken":"test"},"regionGtms":{}}"#))
        });
        calls.start().await.expect("started");
        assert!(w.workers.borrow().is_empty());
    });
}

// The sign-in renewed over HTTP (test/agent/session-renewal.test.ts)

fn session_world(expires_on: i64, refused: bool) -> World {
    let w = World::new(&[]);
    let file = w.l.config.light_token_file.clone();
    StoredToken { refresh_token: "old".into(), client_id: "client".into(), tenant_id: "tenant".into(), region: "emea".into(), expires_on, capture_id: None }
        .save(&file)
        .expect("token");
    let cookie = json!({ "name": "ESTSAUTHPERSISTENT", "value": "cookie", "domain": ".login.microsoftonline.com", "path": "/", "expires": now_s() + 100_000 });
    MicrosoftSession::save(
        &w.dir.join("session.json"),
        &MicrosoftSession { user_agent: "ua".into(), login_hint: "me@example.com".into(), cookies: vec![cookie.as_object().cloned().expect("o")] },
    )
    .expect("session");
    w.l.store.set_state(key::LIGHT_TOKEN, &json!({ "at": 1, "expiresOn": expires_on, "refused": refused, "session": true }).to_string());
    w.l.signed_out.set(refused);
    w
}

fn granted(w: &World) {
    w.on(|s| {
        if s.url.contains("/authorize") {
            let state = url::Url::parse(&s.url).ok()?.query_pairs().find(|(k, _)| k == "state")?.1.to_string();
            return Some(response(302, &[("Location", &format!("https://teams.cloud.microsoft/v2/authv2?code=c&state={state}"))], ""));
        }
        (s.url.contains("/oauth2/v2.0/token") && s.text().contains("authorization_code")).then(|| response(200, &[], r#"{"refresh_token":"new"}"#))
    });
}

fn login_requests(w: &World) -> usize {
    w.net.requests().iter().filter(|s| s.url.contains("/authorize") || (s.url.contains("/token") && s.text().contains("authorization_code"))).count()
}

#[test]
fn renews_the_stored_token_of_a_session_over_http() {
    run(async {
        let w = session_world(2000, false);
        granted(&w);
        let mut renewed = Renewed::default();
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        let stored = StoredToken::load(&w.l.config.light_token_file).expect("token");
        assert_eq!(stored.refresh_token, "new");
        assert!((stored.expires_on - (now_s() + 86400)).abs() <= 2);
        let s = w.l.sign_in();
        assert_eq!((s.session, s.refused, s.expires_on as i64), (Some(true), false, stored.expires_on));
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        assert_eq!(login_requests(&w), 2);
    });
}

#[test]
fn replays_authorize_when_a_still_young_token_was_marked_refused() {
    run(async {
        let w = session_world(now_s() + 80_000, true);
        granted(&w);
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        assert_eq!(login_requests(&w), 2);
        assert!(!w.l.signed_out.get());
    });
}

#[test]
fn backs_off_a_transient_failure_without_marking_the_sign_in_refused() {
    run(async {
        let w = session_world(2000, false);
        w.on(|s| s.url.contains("/authorize").then(|| response(503, &[], "")));
        let mut renewed = Renewed::default();
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        assert_eq!(w.requests("/authorize").len(), 1);
        assert!(!w.l.sign_in().refused);
    });
}

#[test]
fn asks_for_the_browser_for_a_missing_session_or_an_mcas_form_keeping_the_token() {
    run(async {
        let w = session_world(2000, false);
        std::fs::remove_file(w.dir.join("session.json")).expect("removed");
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        let s = w.l.sign_in();
        assert_eq!((s.refused, s.session, s.browser, w.l.signed_out.get()), (false, Some(true), Some(true), false));

        let w = session_world(2000, false);
        w.on(|s| {
            s.url.contains("/authorize").then(|| {
                response(200, &[], r#"<form method="post" action="https://tenant.access.mcas.ms/aad_login"><input name="id_token" value="private"></form>"#)
            })
        });
        let mut renewed = Renewed::default();
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        renew_sign_in(&w.l, &mut renewed).await.expect("renewed");
        assert_eq!(w.requests("/authorize").len(), 1);
        assert_eq!((w.l.sign_in().browser, w.l.sign_in().refused), (Some(true), false));
        assert_eq!(StoredToken::load(&w.l.config.light_token_file).expect("token").refresh_token, "old");

        // an MCAS session goes through its own client, never the direct authorize
        let w = session_world(2000, false);
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":2000,"refused":false,"session":true,"mcas":true}"#);
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        assert!(w.requests("/authorize").is_empty());
        assert_eq!(w.l.sign_in().browser, Some(true));
    });
}

#[test]
fn a_relay_leaves_the_sign_in_to_its_parent_and_takes_a_new_token_as_it_comes() {
    run(async {
        let w = World::new(&[("LOCAL_RELAY", "1"), ("ALERT_SIGN_IN", "Run npm run relay:login on test-pc")]);
        let file = w.l.config.light_token_file.clone();
        let token = |refresh: &str, expires_on: i64| {
            StoredToken { refresh_token: refresh.into(), client_id: "client".into(), tenant_id: "tenant".into(), region: "emea".into(), expires_on, capture_id: None }.save(&file)
        };
        // one hour left and a session saved: an account of the server would ask Microsoft with its cookies
        let first = now_s() + 3600;
        token("old", first).expect("token");
        std::fs::write(w.dir.join("session.json"), r#"{"userAgent":"ua","loginHint":"me@example.com","cookies":[]}"#).expect("session");
        let mut renewed = Renewed::default();
        renew_sign_in(&w.l, &mut renewed).await.expect("taken");
        let s = w.l.sign_in();
        assert_eq!((s.expires_on as i64, s.refused, s.browser, s.session), (first, false, None, None));
        w.l.token.access_token(IC3).await.expect("access token");

        // refused meanwhile: the health says so, the slot goes on
        refused(&w.l, &Fail::SignedOut("refresh token refused".into()));
        w.l.due_list.set(i64::MAX);
        renew_sign_in(&w.l, &mut renewed).await.expect("nothing new");
        assert!(w.l.sign_in().refused && w.l.due_list.get() == i64::MAX);
        w.l.store.set_state(key::LOGIN_WATCH, &json!({ "since": now_s() - SIGN_IN_AFTER, "alerted": false }).to_string());
        write_health(&w.l).await;
        assert_eq!(w.notify.of("alert"), [("Teams signed out".into(), "Run npm run relay:login on test-pc: no messages until then.".into(), String::new())]);

        // the parent wrote a new sign-in: the list is read at once, with an access token of the new one
        token("new", first + 86_400).expect("token");
        renew_sign_in(&w.l, &mut renewed).await.expect("taken");
        assert_eq!((w.l.sign_in().expires_on as i64, w.l.sign_in().refused, w.l.due_list.get()), (first + 86_400, false, 0));
        assert!(read_list(&w.l).await && !w.l.signed_out.get());
        assert!(w.requests("/oauth2/v2.0/token").iter().any(|s| s.text().contains("refresh_token=new")));
        assert_eq!(login_requests(&w), 0);
    });
}

// The capture id of the saved token through the renewals, which never write the capture row

fn captured_by(id: &str, w: &World, expires_on: i64) -> CaptureId {
    let id = CaptureId::parse(id).expect("id");
    StoredToken { capture_id: Some(json!(id.as_str())), ..stored_for_capture(expires_on) }.save(&w.l.config.light_token_file).expect("token");
    w.l.store.begin_meeting_capture(&id).expect("begin");
    w.l.store.finish_meeting_capture(&id).expect("finish");
    id
}

fn stored_for_capture(expires_on: i64) -> StoredToken {
    StoredToken { refresh_token: "old".into(), client_id: "client".into(), tenant_id: "tenant".into(), region: "emea".into(), expires_on, capture_id: None }
}

#[test]
fn http_session_renewal_keeps_the_input_capture_id_and_never_writes_the_fence() {
    run(async {
        let w = session_world(2000, false);
        granted(&w);
        let id = captured_by("capture-1", &w, 2000);
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        let stored = StoredToken::load(&w.l.config.light_token_file).expect("token");
        assert_eq!((stored.refresh_token.as_str(), stored.capture_id.clone()), ("new", Some(json!("capture-1"))));
        assert!((stored.expires_on - (now_s() + 86400)).abs() <= 2);
        assert_eq!(w.l.store.meeting_capture().expect("fence"), Some(CaptureState::Ready(id.clone())));
        let row: Value = serde_json::from_str(&w.l.store.get_state(key::LIGHT_TOKEN)).expect("status");
        assert_eq!(row, json!({ "at": 1, "expiresOn": stored.expires_on, "refused": false, "session": true }));

        // another capture takes the fence while the renewal of the older one is in flight: the output keeps the input's id
        let w = session_world(2000, false);
        let old = captured_by("capture-1", &w, 2000);
        let l = w.l.clone();
        w.on(move |s| {
            if s.url.contains("/authorize") {
                let state = url::Url::parse(&s.url).ok()?.query_pairs().find(|(k, _)| k == "state")?.1.to_string();
                return Some(response(302, &[("Location", &format!("https://teams.cloud.microsoft/v2/authv2?code=c&state={state}"))], ""));
            }
            (s.url.contains("/oauth2/v2.0/token") && s.text().contains("authorization_code")).then(|| {
                let newer = CaptureId::parse("capture-2").expect("id");
                l.store.begin_meeting_capture(&newer).expect("begin");
                l.store.finish_meeting_capture(&newer).expect("finish");
                response(200, &[], r#"{"refresh_token":"new"}"#)
            })
        });
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        let stored = StoredToken::load(&w.l.config.light_token_file).expect("token");
        let newer = CaptureId::parse("capture-2").expect("id");
        assert_eq!(w.l.store.meeting_capture().expect("fence"), Some(CaptureState::Ready(newer.clone())));
        assert_eq!((stored.refresh_token.as_str(), stored.capture_id.clone()), ("new", Some(json!(old.as_str()))));
        assert_ne!(stored.capture_id, Some(json!(newer.as_str())));

        // the renewal of an MCAS session carries the id of its input too
        let w = session_world(2000, false);
        let id = captured_by("capture-1", &w, 2000);
        let file = w.l.config.light_token_file.clone();
        let tenant = crate::agent::mcas::tests::TENANT;
        StoredToken { tenant_id: tenant.into(), client_id: crate::agent::session::TEAMS_WEB_CLIENT.into(), ..StoredToken::load(&file).expect("token") }.save(&file).expect("token");
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":2000,"refused":false,"session":true,"mcas":true}"#);
        crate::agent::mcas::tests::write_session(&mcas_session_file(&file), now_s() + 86_400);
        let answer = crate::agent::mcas::tests::responder(Default::default());
        w.on(move |s| Some(answer(s)));
        renew_sign_in(&w.l, &mut Renewed::default()).await.expect("renewed");
        let stored = StoredToken::load(&file).expect("token");
        assert_eq!((stored.refresh_token.as_str(), stored.capture_id.clone()), ("new-rt", Some(json!(id.as_str()))));
        assert_eq!(w.l.store.meeting_capture().expect("fence"), Some(CaptureState::Ready(id)));
        assert_eq!(w.l.sign_in().mcas, Some(true));
        assert!(w.requests("mcas.ms").len() >= 2, "the MCAS renewal ran");
    });
}

#[test]
fn a_refresh_token_roll_keeps_the_input_capture_id_and_never_writes_the_fence() {
    run(async {
        let w = World::new(&[]);
        let file = w.l.config.light_token_file.clone();
        let id = captured_by("capture-1", &w, 5000);
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":5000,"refused":false}"#);
        w.on(|s| {
            (s.url.contains("/oauth2/v2.0/token") && s.text().contains("grant_type=refresh_token"))
                .then(|| response(200, &[], r#"{"access_token":"access-1","refresh_token":"rolled","expires_in":3600}"#))
        });
        assert_eq!(w.l.token.access_token(IC3).await.expect("token"), "access-1");
        let rolled = StoredToken::load(&file).expect("token");
        assert_eq!(
            (rolled.refresh_token.as_str(), rolled.expires_on, rolled.capture_id),
            ("rolled", 5000, Some(json!(id.as_str())))
        );
        assert_eq!(w.l.store.meeting_capture().expect("fence"), Some(CaptureState::Ready(id)));
        assert_eq!(w.l.store.get_state(key::LIGHT_TOKEN), r#"{"at":1,"expiresOn":5000,"refused":false}"#);
        assert_eq!(w.requests("/oauth2/v2.0/token").len(), 1);
    });
}

// The status of the people of the status pages (test/agent/light-status.test.ts)

const T0: i64 = 1_793_700_000;

fn at(s: i64) -> i64 {
    (T0 + s) * 1000
}

fn collector(w: &World, pages: Rc<RefCell<Option<Vec<StatusPageRow>>>>) -> (StatusCollector, PathBuf) {
    let file = w.dir.join("status.db");
    let p = pages.clone();
    (StatusCollector::new(Box::new(move || p.borrow().clone()), file.clone(), 7, 180), file)
}

fn page(slug: &str, slot: i64, name: &str, ends: i64) -> StatusPageRow {
    StatusPageRow { slug: slug.into(), slot, name: name.into(), ends }
}

async fn poll(w: &World, c: &StatusCollector, now_ms: i64) {
    let people = w.l.people.borrow().clone();
    let list = w.l.list.borrow().clone();
    c.poll(Known { people: &people, ids: &list.ids, members: &list.members }, &w.l.api, &w.l.store, now_ms).await;
}

fn stretches(file: &std::path::Path, name: &str) -> Vec<(i64, i64, String)> {
    crate::status::db::stretches_of(&crate::status::db::open_status_db(file).expect("db"), name, 0, T0 + 99_999).expect("rows")
}

#[test]
fn extends_the_stretch_on_the_same_status_and_opens_one_on_a_change_and_after_a_gap() {
    run(async {
        let w = World::new(&[]);
        w.l.people.borrow_mut().insert(mri("cam"), Person { display_name: "camilla marini".into(), given_name: "Camilla".into() });
        let availability = Rc::new(RefCell::new("Busy".to_string()));
        let a = availability.clone();
        w.on(move |s| {
            s.url
                .contains("getpresence")
                .then(|| response(200, &[], &json!([{ "mri": mri("cam"), "presence": { "availability": *a.borrow(), "activity": "x" } }]).to_string()))
        });
        let (c, file) = collector(&w, Rc::new(RefCell::new(Some(vec![page("kamila", 7, "Camilla Marini", 0)]))));
        poll(&w, &c, at(0)).await;
        poll(&w, &c, at(60)).await;
        *availability.borrow_mut() = "Available".into();
        poll(&w, &c, at(120)).await;
        poll(&w, &c, at(500)).await;
        assert_eq!(
            stretches(&file, "Camilla Marini"),
            [(T0, T0 + 60, "busy".into()), (T0 + 120, T0 + 120, "available".into()), (T0 + 500, T0 + 500, "available".into())]
        );
        assert_eq!(w.l.store.get_state(key::STATUS_NAMES), json!({ "Camilla Marini": mri("cam") }).to_string());
    });
}

#[test]
fn finds_a_person_as_the_other_member_of_the_1_1_chat_of_that_name_and_polls_only_its_pages_not_ended() {
    run(async {
        let w = World::new(&[]);
        w.l.list.borrow_mut().ids.insert("Damiano Bogni".into(), "19:dam@unq.gbl.spaces".into());
        w.l.list.borrow_mut().members.insert("19:dam@unq.gbl.spaces".into(), vec![mri("dam")]);
        let pages =
            vec![page("damian", 7, "Damiano Bogni", 0), page("ghost", 7, "Nobody Here", 0), page("old", 7, "Old One", T0 - 1), page("other", 2, "Marco", 0)];
        let (c, _) = collector(&w, Rc::new(RefCell::new(Some(pages))));
        poll(&w, &c, at(0)).await;
        let asked = w.requests("getpresence");
        assert_eq!(asked.last().expect("asked").json(), json!([{ "mri": mri("dam") }]));
        assert_eq!(w.l.store.get_state(key::STATUS_NAMES), json!({ "Damiano Bogni": mri("dam"), "Nobody Here": "" }).to_string());
    });
}

#[test]
fn reads_the_pages_once_a_minute_and_deletes_the_rows_no_page_keeps_once_an_hour() {
    run(async {
        let w = World::new(&[]);
        let day = 86400;
        let pages = Rc::new(RefCell::new(Some(vec![
            page("kamila", 7, "Camilla Marini", 0),
            page("old", 7, "Ended Long Ago", T0 - 8 * day),
            page("recent", 2, "Ended Recently", T0 - 2 * day),
        ])));
        let (c, file) = collector(&w, pages.clone());
        let db = crate::status::db::open_status_db(&file).expect("db");
        for name in ["Ended Long Ago", "Ended Recently", "Gone Page"] {
            crate::status::db::record_statuses(&db, &[(name.into(), "x".into(), "away".into())], T0 - 9 * day, 180).expect("rows");
        }
        let names = || -> Vec<String> {
            db.prepare("SELECT DISTINCT name FROM presence_log ORDER BY name")
                .expect("sql")
                .query_map([], |r| r.get(0))
                .expect("rows")
                .map(Result::unwrap)
                .collect()
        };
        poll(&w, &c, at(0)).await;
        assert_eq!(names(), ["Ended Recently"]);
        *pages.borrow_mut() = Some(vec![]);
        poll(&w, &c, at(30)).await;
        poll(&w, &c, at(120)).await;
        assert_eq!(names(), ["Ended Recently"]);
        poll(&w, &c, at(3700)).await;
        assert!(names().is_empty());
        // nothing deleted while app.db cannot be read
        let (c, file) = collector(&w, Rc::new(RefCell::new(None)));
        crate::status::db::record_statuses(
            &crate::status::db::open_status_db(&file).expect("db"),
            &[("Camilla".into(), "x".into(), "away".into())],
            T0 - 100,
            180,
        )
        .expect("row");
        poll(&w, &c, at(0)).await;
        assert_eq!(stretches(&file, "Camilla").len(), 1);
    });
}

// The meeting join of the light host: the chat entry, the link entry, the capability row and the end row

const SLOT: i64 = 7;
const OWNER: &str = "owner-oid";
const EPOCH: i64 = 1_793_000_000;
const CHAT: &str = "Weekly sync";
const THREAD: &str = "19:meeting_A1b2C3@thread.v2";
const OTHER_THREAD: &str = "19:meeting_D4e5F6@thread.v2";
const TENANT: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const ORGANIZER: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
const THREAD_CODE: &str = "555000111222";
const THREAD_PASS: &str = "Zz8Yy7";
const LINK: &str = "https://teams.microsoft.com/meet/987654321012?p=Pq9Zx3";
const LINK_CODE: &str = "987654321012";
const LINK_PASS: &str = "Pq9Zx3";
const BAD_LINK: &str = "https://teams.microsoft.com/meet/12?p=Bad9Pass";
const MARKER: &str = "LINK-MARKER-7f3a9c";
const CONTROL: &str = "CONTROL-MARKER-5d2e81";
const VALID_STATUS: &str = r#"{"at":1,"expiresOn":9999999999,"refused":false}"#;
const REFUSED_STATUS: &str = r#"{"at":1,"expiresOn":9999999999,"refused":true}"#;

fn input_id(n: u32) -> String {
    format!("{n:032x}")
}

fn live_thread() -> Value {
    json!({
        "id": THREAD,
        "properties": { "awareness_conversationLiveState": { "status": "Active" } },
        "threadProperties": { "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER, "meetingCode": THREAD_CODE, "passcode": THREAD_PASS } }
    })
}

fn ended_thread() -> Value {
    json!({
        "properties": { "awareness_conversationLiveState": { "status": "Ended" } },
        "threadProperties": { "meetingInfo": { "tenantId": TENANT, "organizerId": ORGANIZER } }
    })
}

fn targetless_thread() -> Value {
    json!({ "properties": { "awareness_conversationLiveState": { "status": "Active" } }, "threadProperties": {} })
}

fn meeting_chat() -> Value {
    json!({
        "id": THREAD,
        "title": CHAT,
        "chatType": "meeting",
        "members": [{ "mri": mri(ME) }, { "mri": mri("peer") }],
        "lastMessage": { "id": "1", "content": "<p>x</p>", "originalArrivalTime": iso(1) }
    })
}

type Threads = Rc<RefCell<HashMap<String, (u16, Value)>>>;
type Mode = Rc<Cell<Option<&'static str>>>;

/// How the child of a rig is started: on a valid sign-in, while the sign-in is refused, or while it changes under the start.
#[derive(Clone, Copy, PartialEq)]
enum Start {
    Valid,
    Refused,
    Moved,
}

/// A light slot that can join: registered in the hold, a row in app.db, a capture, a chat list with a meeting chat and
/// the threads its reads are answered from.
struct Join {
    w: World,
    h: Rc<Handle>,
    calls: Rc<NativeCalls>,
    threads: Threads,
    reply: Mode,
}

impl Join {
    async fn say(&self, m: Value) {
        self.h.say.send(m).expect("say");
        settle().await;
    }
}

/// The worker answers every command it gets: `ok`, or with the error text given (an empty one is an answer with none).
fn answering(h: &Rc<Handle>, mode: Mode) {
    let h = h.clone();
    tokio::task::spawn_local(async move {
        let mut seen = 0;
        loop {
            let next = h.worker.sent.borrow().get(seen).and_then(|m| m.get("id").cloned());
            match next {
                Some(id) => {
                    seen += 1;
                    let answer = match mode.get() {
                        None => json!({ "command": id, "ok": true }),
                        Some("") => json!({ "command": id, "ok": false }),
                        Some(error) => json!({ "command": id, "ok": false, "error": error }),
                    };
                    let _ = h.say.send(answer);
                }
                None => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    });
}

fn capable() -> Option<Value> {
    Some(crate::calling::serve::ready_message())
}

/// The saved token and the capture row both say this capture.
fn capture_to(l: &Light, id: &str) {
    let id = CaptureId::parse(id).expect("id");
    StoredToken { capture_id: Some(json!(id.as_str())), ..stored_for_capture(now_s() + 20 * 3600) }.save(&l.config.light_token_file).expect("token");
    l.store.begin_meeting_capture(&id).expect("begin");
    l.store.finish_meeting_capture(&id).expect("finish");
}

fn app_sql(w: &World, text: &str) {
    crate::appdb::open(w.l.config.app_db.to_str().expect("path")).expect("db").execute_batch(text).expect("sql");
}

async fn rig(w: World, start: Start, ready: Option<Value>) -> Join {
    let l = w.l.clone();
    capture_to(&l, "capture-1");
    l.store.set_state(key::LIGHT_TOKEN, VALID_STATUS);
    let file = l.config.app_db.clone();
    let c = crate::appdb::open(file.to_str().expect("path")).expect("db");
    crate::appdb::migrate(&c).expect("schema");
    c.execute(&format!("INSERT INTO teams_accounts(slot, owner_id, added, light) VALUES({SLOT}, '{OWNER}', {EPOCH}, 1)"), []).expect("row");
    hold::register_slot(SLOT, Rc::downgrade(&l), Rc::new(AppDb::new(file, SLOT)), Abort::new());
    w.on(|s| s.url.contains("/authsvc/").then(|| response(200, &[], r#"{"tokens":{"skypeToken":"test"},"regionGtms":{}}"#)));
    match start {
        Start::Valid => {}
        Start::Refused => l.store.set_state(key::LIGHT_TOKEN, REFUSED_STATUS),
        Start::Moved => {
            let l2 = l.clone();
            w.on(move |s| {
                if s.url.contains("/authsvc/") {
                    capture_to(&l2, "capture-2");
                }
                None
            });
        }
    }
    *w.chats.borrow_mut() = vec![meeting_chat(), one_to_one("19:anna@unq.gbl.spaces", "anna", "hello", 1, true)];
    read_list(&l).await;
    sync_native_calls(&l, true).await.expect("calls");
    match start {
        Start::Valid => {}
        Start::Refused => l.store.set_state(key::LIGHT_TOKEN, VALID_STATUS),
        Start::Moved => capture_to(&l, "capture-1"),
    }
    let threads: Threads = Rc::default();
    let t = threads.clone();
    w.on(move |s| {
        if s.method != "GET" || s.url.contains("/messages") {
            return None;
        }
        let t = t.borrow();
        let (_, (status, body)) = t.iter().find(|(thread, _)| s.url.contains(&format!("/conversations/{}?", crate::js::encode_uri_component(thread))))?;
        Some(response(*status, &[], &body.to_string()))
    });
    let h = w.workers.borrow().last().expect("worker").2.clone();
    let reply: Mode = Rc::default();
    answering(&h, reply.clone());
    let calls = l.calls.borrow().clone().expect("calls");
    let j = Join { w, h, calls, threads, reply };
    if let Some(m) = ready {
        j.say(m).await;
    }
    j
}

/// A rig on the plain world of the calls, ready to join, with the meeting thread live.
async fn joinable() -> Join {
    let j = rig(World::new(&[("NATIVE_CALLS", "1")]), Start::Valid, capable()).await;
    j.threads.borrow_mut().insert(THREAD.into(), (200, live_thread()));
    j
}

/// The slot is run again: its registration, its calling worker and its readiness, as the host does after a stop.
async fn rerun(j: &mut Join) {
    let l = j.w.l.clone();
    let old = l.calls.borrow().clone().expect("calls");
    old.stop();
    hold::revoke_slot(SLOT);
    hold::register_slot(SLOT, Rc::downgrade(&l), Rc::new(AppDb::new(l.config.app_db.clone(), SLOT)), Abort::new());
    let calls = NativeCalls::new(&l, l.spawn.clone());
    *l.calls.borrow_mut() = Some(calls.clone());
    calls.start().await.expect("started");
    let h = j.w.workers.borrow().last().expect("worker").2.clone();
    answering(&h, j.reply.clone());
    j.calls = calls;
    j.h = h;
    j.say(crate::calling::serve::ready_message()).await;
}

fn outcome(w: &World, id: i64) -> (String, String) {
    let status = w.l.store.command_status(id).unwrap_or_default();
    let reason = serde_json::from_str::<Value>(&w.l.store.get_state(&crate::state::cmd_result_key(id)))
        .ok()
        .and_then(|v| v["reason"].as_str().map(String::from))
        .unwrap_or_default();
    (status, reason)
}

async fn queued(w: &World, kind: &str, arg1: &str, arg2: Value) -> i64 {
    let id = w.l.store.enqueue(kind, arg1, &arg2.to_string());
    w.commands().await;
    id
}

/// A command of the lane, and how it ended: its status and its reason.
async fn run_command(w: &World, kind: &str, arg1: &str, arg2: Value) -> (String, String) {
    let id = queued(w, kind, arg1, arg2).await;
    outcome(w, id)
}

fn done() -> (String, String) {
    ("done".into(), String::new())
}

fn failed(reason: &str) -> (String, String) {
    ("failed".into(), reason.into())
}

fn join_args(obs: &str) -> Value {
    json!({ "obs": obs, "owner": OWNER, "epoch": EPOCH })
}

fn link_args(input: &str) -> Value {
    json!({ "input": input, "owner": OWNER, "epoch": EPOCH })
}

fn note(w: &World, chat: &str) -> Value {
    serde_json::from_str(&w.l.store.get_state(&crate::state::meeting_key(chat))).unwrap_or(Value::Null)
}

/// A read of the meeting chat: the observation the note holds afterwards.
async fn meeting_obs(w: &World) -> String {
    run_command(w, "meeting", CHAT, json!({})).await;
    note(w, CHAT)["obs"].as_str().unwrap_or("").to_string()
}

/// The join commands the worker got, as it got them, without their ids.
fn joins(h: &Rc<Handle>) -> Vec<Value> {
    h.worker
        .sent
        .borrow()
        .iter()
        .filter(|m| m["op"] == "join")
        .map(|m| {
            let mut m = m.clone();
            if let Some(o) = m.as_object_mut() {
                o.remove("id");
            }
            m
        })
        .collect()
}

fn thread_reads(w: &World) -> usize {
    w.requests("view=msnp24Equivalent").iter().filter(|s| !s.url.contains("/messages")).count()
}

/// A link held for the slot with the stamp of its sign-in now.
fn put(n: u32, link: &str) -> String {
    let id = input_id(n);
    hold::put_input(SLOT, &id, link.into(), hold::sign_in(SLOT).expect("bound")).expect("put");
    id
}

/// Where in the database file or its `-wal` any of the texts is.
fn found_in(w: &World, needles: &[&str]) -> Vec<String> {
    let main = w.l.config.db_path.clone();
    let wal = PathBuf::from(format!("{}-wal", main.display()));
    let mut hits = vec![];
    for file in [main, wal] {
        let Ok(bytes) = std::fs::read(&file) else { continue };
        for n in needles {
            if bytes.windows(n.len()).any(|x| x == n.as_bytes()) {
                hits.push(format!("{}: {n}", file.display()));
            }
        }
    }
    hits
}

fn paused<F: std::future::Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().expect("runtime");
    tokio::task::LocalSet::new().block_on(&rt, f)
}

#[test]
fn a_worker_answer_carries_its_error_text_and_the_boolean_command_is_unchanged() {
    run(async {
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        let h = worker(&w).await;
        let calls = w.l.calls.borrow().clone().expect("calls");
        let mode: Mode = Rc::default();
        answering(&h, mode.clone());
        assert_eq!(calls.command_with_error("answer", Map::new()).await, Ok(()));
        assert!(calls.command("answer", Map::new()).await);
        mode.set(Some("call already active"));
        assert_eq!(calls.command_with_error("answer", Map::new()).await, Err("call already active".to_string()));
        assert!(!calls.command("answer", Map::new()).await);
        mode.set(Some(""));
        assert_eq!(calls.command_with_error("answer", Map::new()).await, Err(String::new()));
        assert_eq!(h.worker.sent.borrow()[0], json!({ "id": 1, "op": "answer" }));
        // no worker: nothing is sent and the boolean form says false
        h.exit(Some(0), None);
        settle().await;
        let sent = h.worker.sent.borrow().len();
        assert!(calls.command_with_error("answer", Map::new()).await.is_err());
        assert!(!calls.command("answer", Map::new()).await);
        assert_eq!(h.worker.sent.borrow().len(), sent);
    });
}

const TID_A: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const TID_B: &str = "6f1c2a9e-0b4d-4e0a-9d7e-3a5b7c9d1e2f";
const OID_A: &str = "11111111-2222-3333-4444-555555555555";
const OID_B: &str = "99999999-8888-7777-6666-555555555555";

/// An access token whose payload names `oid`: the form the agent reads its identity from.
fn jwt_of(oid: &str) -> String {
    format!("e30.{}.sig", crate::js::base64_url(json!({ "oid": oid, "name": "Me Myself", "upn": "me@contoso.example" }).to_string().as_bytes()))
}

#[test]
fn the_account_is_paired_after_identify_and_never_with_a_stale_tenant() {
    run(async {
        let w = World::new(&[]);
        let oid = Rc::new(RefCell::new(OID_A.to_string()));
        let current = oid.clone();
        w.on(move |s| {
            if s.url.contains("/oauth2/v2.0/token") && s.text().contains("grant_type=refresh_token") {
                return ok(json!({ "access_token": jwt_of(&current.borrow()), "expires_in": 3600 }));
            }
            None
        });
        let file = w.l.config.light_token_file.clone();
        let signed_in = |tenant: &str| StoredToken { tenant_id: tenant.into(), ..StoredToken::load(&file).expect("token") }.save(&file).expect("saved");
        signed_in(TID_A);
        *w.l.me.borrow_mut() = (String::new(), String::new());
        let paired = || identity::pair_of(&w.l);
        let pair = |tid: &str, oid: &str| Some((tid.to_string(), oid.to_string()));
        assert_eq!(paired(), None);

        assert!(read_list(&w.l).await);
        assert_eq!(paired(), pair(TID_A, OID_A));

        signed_in(TID_B);
        *oid.borrow_mut() = OID_B.to_string();
        w.l.token.renew_all();
        assert!(read_list(&w.l).await);
        assert_eq!(paired(), pair(TID_B, OID_B), "the new tenant is paired with the oid read under it, never the earlier one");
        assert_eq!(w.l.me.borrow().0, OID_B);

        assert!(read_list(&w.l).await);
        assert_eq!(paired(), pair(TID_B, OID_B));
    });
}

#[test]
fn another_user_of_the_same_tenant_is_identified_again() {
    run(async {
        let w = World::new(&[]);
        let oid = Rc::new(RefCell::new(OID_A.to_string()));
        let current = oid.clone();
        w.on(move |s| {
            if s.url.contains("/oauth2/v2.0/token") && s.text().contains("grant_type=refresh_token") {
                return ok(json!({ "access_token": jwt_of(&current.borrow()), "expires_in": 3600 }));
            }
            None
        });
        let file = w.l.config.light_token_file.clone();
        StoredToken { tenant_id: TID_A.into(), ..StoredToken::load(&file).expect("token") }.save(&file).expect("saved");
        let signed_in = |at: f64| {
            let row = LightSignIn { at, expires_on: 4e9, ..Default::default() };
            w.l.store.set_state(key::LIGHT_TOKEN, &crate::js::stringify(&sign_json(&row)));
        };
        signed_in(1.0);
        *w.l.me.borrow_mut() = (String::new(), String::new());
        let paired = || (identity::pair_of(&w.l).map(|p| p.1), w.l.me_at.get());

        assert!(read_list(&w.l).await);
        assert_eq!(paired(), (Some(OID_A.to_string()), Some(1.0)));
        let redeems = w.requests("/oauth2/v2.0/token").len();
        assert!(read_list(&w.l).await);
        assert_eq!(w.requests("/oauth2/v2.0/token").len(), redeems, "a read with the same sign-in redeems nothing more");

        // the other user signs in to the same slot and the same tenant: the generation of the sign-in is new
        *oid.borrow_mut() = OID_B.to_string();
        signed_in(2.0);
        assert!(read_list(&w.l).await);
        assert_eq!(paired(), (Some(OID_B.to_string()), Some(2.0)), "the pair of the new user, never the new generation with the old oid");
        assert_eq!(w.l.me.borrow().0, OID_B);
    });
}

// Files from a light account (`sendfile`) over a mocked OneDrive, Graph, token endpoint and chat: every request ends in
// the closures below and nothing reaches a service.

use crate::agent::files::{self, FileFail, Item, Limits, Reason, Request, identity};
use crate::agent::http::{Http, Request as HttpRequest};
use crate::agent::testing::Hold;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const PEER: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const MARCO: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const OTHER: &str = "99999999-8888-7777-6666-555555555555";
const ANNA_ID: &str = "19:anna@unq.gbl.spaces";
const TEAM_ID: &str = "19:team@thread.v2";
const MIXED_ID: &str = "19:mixed@thread.v2";
const DRIVE: &str = "b!simdrive";
const GRAPH_V1: &str = "https://graph.microsoft.com/v1.0";
const UPLOAD: &str = "https://upload.example.test/s/";
const FOLDER: &str = "/me/drive/root:/Microsoft%20Teams%20Chat%20Files";
const SITE: &str = "https://contoso-my.sharepoint.com/personal/ann_contoso_com";

fn anna() -> String {
    format!("Person {PEER}")
}

fn chat_of(id: &str, title: Option<&str>, members: &[String]) -> Value {
    let mut c = json!({
        "id": id, "isOneOnOne": title.is_none(), "isRead": true,
        "members": members.iter().map(|m| json!({ "mri": m })).collect::<Vec<_>>(),
        "lastMessage": { "id": "1", "content": "<p>x</p>", "originalArrivalTime": iso(5) },
    });
    if let Some(t) = title {
        c["title"] = json!(t);
    }
    c
}

fn unenc(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let hex = if b[i] == b'%' && i + 2 < b.len() { std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) } else { None };
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn item_of(route: &str) -> String {
    route.split("/items/").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_string()
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

/// A redeem of the sign-in for Graph, told from those for Teams by the scope it asks.
fn for_graph(s: &Seen) -> bool {
    s.text().contains("graph.microsoft.com")
}

/// The OneDrive, the Graph and the token endpoint's Graph redeem of a test, and the messages Teams took.
#[derive(Default)]
struct Cloud {
    folder: Cell<bool>,
    /// the folder: id, name, size
    items: RefCell<Vec<(String, String, usize)>>,
    sessions: RefCell<Vec<String>>,
    links: RefCell<Vec<(String, String)>>,
    granted: RefCell<HashMap<String, Vec<String>>>,
    posts: RefCell<Vec<(String, Value)>>,
    deleted: RefCell<Vec<String>>,
    counter: Cell<usize>,
    drive: Cell<Option<u16>>,
    post: Cell<Option<u16>>,
    scope: Cell<Option<&'static str>>,
    refusal: RefCell<Option<(u16, Value)>>,
    /// the account and the scope the Graph token names, when not those of the slot
    oid: Cell<Option<&'static str>>,
    scp: Cell<Option<&'static str>>,
    session: RefCell<HashMap<usize, u16>>,
}

impl Cloud {
    fn seq(&self) -> usize {
        self.counter.set(self.counter.get() + 1);
        self.counter.get()
    }

    fn seed(&self, id: &str, name: &str) {
        self.items.borrow_mut().push((id.into(), name.into(), 1));
    }

    fn names(&self) -> Vec<String> {
        self.items.borrow().iter().map(|i| i.1.clone()).collect()
    }

    fn answer(&self, s: &Seen) -> Option<Response> {
        let (u, m) = (s.url.as_str(), s.method.as_str());
        if u.starts_with("https://login.microsoftonline.com/") && u.ends_with("/oauth2/v2.0/token") && for_graph(s) {
            return Some(match &*self.refusal.borrow() {
                Some((status, body)) => response(*status, &[], &body.to_string()),
                None => {
                    let claims =
                        json!({ "tid": TID_A, "appid": "client", "oid": self.oid.get().unwrap_or(OID_A), "scp": self.scp.get().unwrap_or("Files.ReadWrite") });
                    let token = format!("e30.{}.sig", crate::js::base64_url(claims.to_string().as_bytes()));
                    response(
                        200,
                        &[],
                        &json!({ "token_type": "Bearer", "expires_in": 3599, "access_token": token, "refresh_token": "rolled-refresh" }).to_string(),
                    )
                }
            });
        }
        if let Some(n) = u.strip_prefix(UPLOAD) {
            return Some(self.range(m, n, s));
        }
        if u.contains("/api/chatsvc/") {
            return match m {
                "POST" => {
                    self.posts.borrow_mut().push((u.to_string(), s.json()));
                    Some(response(self.post.get().unwrap_or(201), &[], r#"{"OriginalArrivalTime":1793700000000}"#))
                }
                "GET" if u.contains("/messages?") => ok(json!({ "messages": [] })),
                _ => None,
            };
        }
        let path = u.strip_prefix(GRAPH_V1)?;
        let route = path.split('?').next().unwrap_or("");
        let graph = |status: u16, body: Value| Some(response(status, &[], &body.to_string()));
        let in_folder = format!("{FOLDER}/");
        match (m, route) {
            ("GET", "/me/drive") => match self.drive.get() {
                Some(status) => graph(status, json!({})),
                None => graph(200, json!({ "id": DRIVE, "driveType": "business", "owner": { "user": { "id": OID_A } } })),
            },
            ("GET", FOLDER) if self.folder.get() => graph(200, json!({ "id": "folder-1", "folder": {} })),
            ("GET", FOLDER) => graph(404, json!({ "error": { "code": "itemNotFound" } })),
            ("POST", "/me/drive/root/children") => {
                self.folder.set(true);
                graph(201, json!({ "id": "folder-1", "name": "Microsoft Teams Chat Files", "folder": {} }))
            }
            ("GET", r) if r.starts_with(&in_folder) => {
                let name = unenc(&r[in_folder.len()..]);
                match self.items.borrow().iter().find(|i| i.1 == name) {
                    Some(i) => graph(200, json!({ "id": i.0 })),
                    None => graph(404, json!({ "error": { "code": "itemNotFound" } })),
                }
            }
            ("POST", r) if r.starts_with(&in_folder) && r.ends_with(":/createUploadSession") => {
                let name = unenc(&r[in_folder.len()..r.len() - ":/createUploadSession".len()]);
                self.sessions.borrow_mut().push(name);
                let n = self.sessions.borrow().len();
                match self.session.borrow().get(&n) {
                    Some(status) => graph(*status, json!({ "error": { "code": "accessDenied" } })),
                    None => graph(200, json!({ "uploadUrl": format!("{UPLOAD}{n}") })),
                }
            }
            ("POST", r) if r.ends_with("/createLink") => {
                let id = item_of(r);
                let url = format!("https://contoso-my.sharepoint.com/:b:/g/personal/ann_contoso_com/L{id}");
                self.links.borrow_mut().push((id.clone(), url.clone()));
                let scope = self.scope.get().unwrap_or("users");
                graph(200, json!({ "id": format!("perm-{id}"), "roles": ["read"], "link": { "scope": scope, "type": "view", "webUrl": url } }))
            }
            ("POST", r) if r.ends_with("/permission/grant") => {
                let id = r.split("/shares/").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_string();
                let people: Vec<String> =
                    s.json()["recipients"].as_array().into_iter().flatten().filter_map(|x| x["objectId"].as_str().map(String::from)).collect();
                self.granted.borrow_mut().insert(id, people);
                graph(200, json!({ "value": [{ "id": "grant-1", "roles": ["read"] }] }))
            }
            ("GET", r) if r.ends_with("/permissions") => {
                let id = item_of(r);
                let mut value = vec![json!({ "id": "owner", "roles": ["owner"], "grantedToV2": { "user": { "id": OID_A } } })];
                if let Some((_, url)) = self.links.borrow().iter().find(|l| l.0 == id) {
                    let people = self.granted.borrow().get(&crate::agent::files::share::share_id(url)).cloned().unwrap_or_default();
                    value.push(json!({
                        "id": format!("perm-{id}"), "roles": ["read"], "link": { "scope": "users", "type": "view", "webUrl": url },
                        "grantedToIdentitiesV2": people.iter().map(|p| json!({ "user": { "id": p } })).collect::<Vec<_>>()
                    }));
                }
                graph(200, json!({ "value": value }))
            }
            ("DELETE", r) if r.starts_with("/drives/") => {
                let id = item_of(r);
                self.deleted.borrow_mut().push(id.clone());
                let at = self.items.borrow().iter().position(|i| i.0 == id);
                match at {
                    Some(at) => {
                        self.items.borrow_mut().remove(at);
                        graph(204, json!(null))
                    }
                    None => graph(404, json!({ "error": { "code": "itemNotFound" } })),
                }
            }
            _ => None,
        }
    }

    /// The upload URL of session `n`: ranges until the last, which gives the item.
    fn range(&self, m: &str, n: &str, s: &Seen) -> Response {
        match m {
            "DELETE" => return response(204, &[], ""),
            "PUT" => {}
            _ => return response(404, &[], "{}"),
        }
        let k: usize = n.parse().unwrap_or(0);
        let name = self.sessions.borrow().get(k.wrapping_sub(1)).cloned().unwrap_or_default();
        let header = s.header("Content-Range").unwrap_or("").trim_start_matches("bytes ").to_string();
        let (span, total) = header.split_once('/').unwrap_or(("0-0", "0"));
        let end: usize = span.split('-').nth(1).and_then(|e| e.parse().ok()).unwrap_or(0);
        let total: usize = total.parse().unwrap_or(0);
        if end + 1 < total {
            return response(202, &[], &json!({ "nextExpectedRanges": [format!("{}-", end + 1)] }).to_string());
        }
        let n = self.seq();
        let id = format!("item-{n}");
        self.items.borrow_mut().push((id.clone(), name.clone(), total));
        let body = json!({
            "id": id, "name": name, "eTag": format!("\"{{cccccccc-0000-4000-8000-{n:012}}},1\""),
            "webUrl": format!("{SITE}/Documents/Microsoft%20Teams%20Chat%20Files/{}", name.replace(' ', "%20")),
            "webDavUrl": format!("{SITE}/Documents/Microsoft Teams Chat Files/{name}"),
            "parentReference": { "driveId": DRIVE }, "size": total,
        });
        response(201, &[], &body.to_string())
    }
}

/// A request the transport never answers.
fn stall() -> LocalBoxFuture<'static, Result<Response, String>> {
    Box::pin(std::future::pending())
}

/// An `Http` that never answers the requests `hang` names and passes the others to the world.
fn stalling(hang: impl Fn(&HttpRequest) -> bool + 'static) -> Http {
    let inner = World::pass();
    Rc::new(move |r: HttpRequest| -> LocalBoxFuture<'static, Result<Response, String>> {
        if hang(&r) { stall() } else { inner(r) }
    })
}

/// A light account of the real layout with three chats and the folder in place; the requests of the setup are forgotten,
/// the token of Teams is held.
async fn setup(o: Opts) -> (World, Rc<Cloud>) {
    let w = World::with(Opts { layout: Layout::Data, ..o });
    let cloud = Rc::new(Cloud::default());
    cloud.folder.set(true);
    let c = cloud.clone();
    w.on(move |s| c.answer(s));
    *w.chats.borrow_mut() = vec![
        chat_of(ANNA_ID, None, &[mri(OID_A), mri(PEER)]),
        chat_of(TEAM_ID, Some("Team"), &[mri(OID_A), mri(PEER), mri(MARCO)]),
        chat_of(MIXED_ID, Some("Mixed"), &[mri(OID_A), mri(PEER), "8:live:ext".into()]),
    ];
    assert!(read_list(&w.l).await);
    for name in [anna(), "Team".to_string(), "Mixed".to_string()] {
        assert!(w.l.list.borrow().ids.contains_key(&name), "{name} is listed");
    }
    w.l.list.borrow_mut().ids.insert("Notes".into(), "48:notes".into());
    w.l.auth().await.expect("token of Teams");
    identified(&w);
    w.net.clear();
    (w, cloud)
}

/// What `identify()` leaves in the agent: the tenant of the last redeem and the generation of the sign-in now.
fn identified(w: &World) {
    w.l.me_at.set(Some(w.l.sign_in().at));
    *w.l.me_tenant.borrow_mut() = w.l.token.tenant_id().unwrap_or_default().to_ascii_lowercase();
}

/// Another user signs in to the slot, same tenant: only the generation of the sign-in row is new.
fn signed_in_again(w: &World, at: f64) {
    let row = LightSignIn { at, expires_on: 4e9, ..Default::default() };
    w.l.store.set_state(key::LIGHT_TOKEN, &crate::js::stringify(&sign_json(&row)));
}

/// The access token of the new sign-in names the account `oid`, as `identify()` reads it.
fn redeems_as(w: &World, oid: &'static str) {
    w.on(move |s| {
        if s.url.contains("/oauth2/v2.0/token") && s.text().contains("grant_type=refresh_token") && !for_graph(s) {
            return ok(json!({ "access_token": jwt_of(oid), "expires_in": 3600 }));
        }
        None
    });
}

fn graph_tokens(w: &World) -> usize {
    kinds(w).iter().filter(|k| **k == "graph-token").count()
}

static STAGED: AtomicUsize = AtomicUsize::new(0xabc000);

/// Files as the web app leaves them for a command: the uploads, and the arguments that name them.
fn stage(w: &World, files: &[(&str, usize)], caption: &str) -> String {
    let dir = w.uploads();
    let list: Vec<Value> = files
        .iter()
        .map(|(name, size)| {
            let file = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
            std::fs::write(dir.join(&file), bytes(*size)).expect("upload");
            json!({ "file": file, "name": name })
        })
        .collect();
    json!({ "files": list, "text": caption }).to_string()
}

/// Queues the command and lets the agent settle.
async fn sendfile(w: &World, chat: &str, files: &[(&str, usize)], caption: &str) -> i64 {
    let id = w.l.store.enqueue("sendfile", chat, &stage(w, files, caption));
    w.drain().await;
    id
}

fn status_of(w: &World, id: i64) -> String {
    w.l.store.command_status(id).unwrap_or_default()
}

fn result_of(w: &World, id: i64) -> Value {
    serde_json::from_str(&w.l.store.get_state(&crate::state::cmd_result_key(id))).unwrap_or(Value::Null)
}

/// The command ended failed with this reason and detail, and nothing else in its result.
fn assert_failed(w: &World, id: i64, reason: &str, detail: &str) {
    assert_eq!(status_of(w, id), "failed");
    assert_eq!(result_of(w, id), json!({ "reason": reason, "detail": detail }));
}

fn uploads_left(w: &World) -> Vec<String> {
    let mut left: Vec<String> =
        std::fs::read_dir(w.uploads()).expect("uploads").filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
    left.sort();
    left
}

fn kind_of(s: &Seen) -> Option<&'static str> {
    let (u, m) = (s.url.as_str(), s.method.as_str());
    if u.starts_with("https://login.microsoftonline.com/") && for_graph(s) {
        return Some("graph-token");
    }
    if u.starts_with(UPLOAD) {
        return Some(if m == "PUT" { "range" } else { "cancel" });
    }
    if u.contains("/api/chatsvc/") {
        return (m == "POST").then_some("post");
    }
    if u.contains("/api/csa/") {
        return Some("chats");
    }
    let route = u.strip_prefix(GRAPH_V1)?.split('?').next().unwrap_or("");
    Some(match (m, route) {
        ("GET", "/me/drive") => "drive",
        ("GET", FOLDER) => "folder",
        ("POST", "/me/drive/root/children") => "mkfolder",
        ("GET", r) if r.starts_with(FOLDER) => "probe",
        ("POST", r) if r.ends_with(":/createUploadSession") => "session",
        ("POST", r) if r.ends_with("/createLink") => "createLink",
        ("POST", r) if r.ends_with("/permission/grant") => "grant",
        ("GET", r) if r.ends_with("/permissions") => "permissions",
        ("DELETE", _) => "delete",
        _ => "other",
    })
}

fn kinds(w: &World) -> Vec<&'static str> {
    w.net.requests().iter().filter_map(kind_of).collect()
}

fn files_of(post: &Value) -> Vec<Value> {
    serde_json::from_str(post["properties"]["files"].as_str().expect("files")).expect("files json")
}

fn graph_requests(w: &World) -> usize {
    w.net.requests().iter().filter(|s| s.url.starts_with("https://graph.microsoft.com/") || for_graph(s)).count()
}

#[test]
fn sendfile_posts_one_message_with_two_files_and_deletes_the_uploads() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("b.pdf", 20)], "For you").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(w.l.store.get_state(&crate::state::cmd_progress_key(id)), "100");
        assert_eq!(
            kinds(&w),
            [
                "graph-token",
                "drive",
                "folder",
                "chats",
                "probe",
                "session",
                "range",
                "probe",
                "session",
                "range",
                "createLink",
                "grant",
                "permissions",
                "createLink",
                "grant",
                "permissions",
                "chats",
                "post"
            ]
        );
        let posts = cloud.posts.borrow();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1["content"], "<p>For you</p>");
        let files = files_of(&posts[0].1);
        let links = cloud.links.borrow();
        assert_eq!(files.len(), 2);
        for (i, f) in files.iter().enumerate() {
            assert_eq!(f["objectUrl"], links[i].1.as_str());
            assert_eq!(f["permissionScope"], "users");
            assert!(f["objectUrl"].as_str().is_some_and(|u| u.contains("/:b:/g/")), "the users link, not the item address");
        }
        assert_eq!(files.iter().map(|f| f["title"].clone()).collect::<Vec<_>>(), [json!("a.pdf"), json!("b.pdf")]);
        assert_eq!(cloud.granted.borrow().values().cloned().collect::<Vec<_>>(), vec![vec![PEER.to_string()]; 2]);
        assert!(cloud.deleted.borrow().is_empty());
        assert!(uploads_left(&w).is_empty());
        assert!(w.l.file_task.borrow().is_none());
        assert!(!w.l.signed_out.get());
    });
}

#[test]
fn two_files_with_one_name_become_name_and_name_1() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("a.pdf", 12)], "").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(cloud.names(), ["a.pdf", "a 1.pdf"]);
        let files = files_of(&cloud.posts.borrow()[0].1);
        assert_eq!(files.iter().map(|f| f["title"].clone()).collect::<Vec<_>>(), [json!("a.pdf"), json!("a 1.pdf")]);
        assert_eq!(cloud.posts.borrow()[0].1["content"], "");

        // a name already in the folder is never replaced: the next number is taken
        cloud.seed("old-1", "r.pdf");
        cloud.seed("old-2", "r 1.pdf");
        let id = sendfile(&w, &anna(), &[("r.pdf", 5)], "").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(cloud.names(), ["a.pdf", "a 1.pdf", "r.pdf", "r 1.pdf", "r 2.pdf"]);
        assert!(cloud.deleted.borrow().is_empty());
    });
}

#[test]
fn a_refused_message_deletes_only_the_items_this_command_made() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.seed("foreign-1", "x.pdf");
        cloud.post.set(Some(403));
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("b.pdf", 20)], "").await;
        assert_failed(&w, id, "rejected", "status 403");
        assert_eq!(*cloud.deleted.borrow(), ["item-1", "item-2"]);
        assert_eq!(cloud.names(), ["x.pdf"]);
        assert_eq!(cloud.posts.borrow().len(), 1);
        assert!(uploads_left(&w).is_empty());
        assert!(w.l.file_task.borrow().is_none());
    });
}

#[test]
fn an_unknown_message_outcome_deletes_nothing_and_posts_once() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.post.set(Some(503));
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("b.pdf", 20)], "").await;
        assert_failed(&w, id, "unknown", "status 503");
        assert_eq!(cloud.posts.borrow().len(), 1);
        assert!(cloud.deleted.borrow().is_empty());
        assert!(!kinds(&w).contains(&"delete") && !kinds(&w).contains(&"cancel"));
        assert_eq!(cloud.names(), ["a.pdf", "b.pdf"]);
        assert!(uploads_left(&w).is_empty());
    });
}

#[test]
fn a_message_that_never_answers_is_unknown_and_deletes_nothing() {
    run(async {
        let http = stalling(|r| r.method == "POST" && r.url.contains("/api/chatsvc/"));
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        let req = Request { items: vec![Item { name: "a.pdf".into(), data: bytes(10).into() }], caption: String::new() };
        let limits = Limits { post: Duration::from_millis(150), ..Limits::default() };
        let out = tokio::time::timeout(Duration::from_secs(20), files::send(&w.l, ANNA_ID, req, &limits)).await.expect("bounded");
        assert_eq!(out, Err(FileFail::new(Reason::Unknown, "timeout")));
        assert!(cloud.deleted.borrow().is_empty());
        assert_eq!(cloud.names(), ["a.pdf"]);
    });
}

#[test]
fn a_failure_after_the_first_upload_deletes_it() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.session.borrow_mut().insert(2, 403);
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("b.pdf", 20)], "").await;
        assert_failed(&w, id, "upload", "status 403");
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(cloud.names().is_empty());
        let seen = kinds(&w);
        assert!(!seen.contains(&"createLink") && !seen.contains(&"post"));
        assert!(uploads_left(&w).is_empty());
    });
}

#[test]
fn a_hung_createlink_after_an_upload_cleans_up_the_item() {
    run(async {
        let http = stalling(|r| r.url.ends_with("/createLink"));
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        let req = Request { items: vec![Item { name: "a.pdf".into(), data: bytes(10).into() }], caption: String::new() };
        let limits = Limits { phase: Duration::from_millis(700), ..Limits::default() };
        let started = Instant::now();
        let out = tokio::time::timeout(Duration::from_secs(20), files::send(&w.l, ANNA_ID, req, &limits)).await.expect("bounded");
        assert_eq!(out, Err(FileFail::new(Reason::ShareDenied, "deadline")));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(cloud.names().is_empty());
        assert!(cloud.posts.borrow().is_empty());
    });
}

#[test]
fn a_deadline_that_ends_the_phase_during_an_upload_cleans_up_the_open_session() {
    run(async {
        let http = stalling(|r| r.method == "PUT" && r.url.starts_with(UPLOAD));
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        let req = Request { items: vec![Item { name: "a.pdf".into(), data: bytes(10).into() }], caption: String::new() };
        let limits = Limits { phase: Duration::from_millis(700), ..Limits::default() };
        let out = tokio::time::timeout(Duration::from_secs(20), files::send(&w.l, ANNA_ID, req, &limits)).await.expect("bounded");
        assert_eq!(out, Err(FileFail::new(Reason::Upload, "deadline")));
        assert!(kinds(&w).contains(&"cancel"), "the session this call opened is cancelled");
        assert!(cloud.items.borrow().is_empty());
        assert!(cloud.posts.borrow().is_empty());
    });
}

#[test]
fn cleanup_itself_is_bounded() {
    run(async {
        let tried = Rc::new(Cell::new(0));
        let t = tried.clone();
        let http = stalling(move |r| {
            let hit = r.method == "DELETE" && r.url.starts_with("https://graph.microsoft.com/");
            t.set(t.get() + usize::from(hit));
            hit
        });
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        cloud.post.set(Some(403));
        let items = vec![Item { name: "a.pdf".into(), data: bytes(10).into() }, Item { name: "b.pdf".into(), data: bytes(10).into() }];
        let limits = Limits { cleanup: Duration::from_millis(200), ..Limits::default() };
        let started = Instant::now();
        let out = tokio::time::timeout(Duration::from_secs(20), files::send(&w.l, ANNA_ID, Request { items, caption: String::new() }, &limits))
            .await
            .expect("the cleanup ends by its own budget");
        assert_eq!(out, Err(FileFail::new(Reason::Rejected, "status 403")));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(tried.get() >= 1, "a delete was tried");
        assert_eq!(cloud.names(), ["a.pdf", "b.pdf"], "the deletes that never answered changed nothing and not the reason");
    });
}

#[test]
fn members_changed_before_the_post_refuse_and_delete() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let reads = Rc::new(Cell::new(0));
        let r = reads.clone();
        w.on(move |s| {
            if !s.url.contains("/api/csa/") {
                return None;
            }
            r.set(r.get() + 1);
            (r.get() >= 2).then(|| ok(json!({ "chats": [chat_of(ANNA_ID, Some("Anna"), &[mri(OID_A), mri(PEER), mri(MARCO)])] }))).flatten()
        });
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "recipients", "changed");
        assert_eq!(reads.get(), 2);
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(cloud.posts.borrow().is_empty());
    });
}

#[test]
fn a_second_read_that_loses_the_sender_is_refused_before_the_post() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let reads = Rc::new(Cell::new(0));
        let r = reads.clone();
        w.on(move |s| {
            if !s.url.contains("/api/csa/") {
                return None;
            }
            r.set(r.get() + 1);
            (r.get() >= 2).then(|| ok(json!({ "chats": [chat_of(ANNA_ID, None, &[mri(PEER), mri(MARCO)])] }))).flatten()
        });
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "recipients", "self");
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(cloud.posts.borrow().is_empty());
    });
}

#[test]
fn a_link_of_the_wrong_scope_deletes_every_item_and_posts_nothing() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.scope.set(Some("organization"));
        let id = sendfile(&w, &anna(), &[("a.pdf", 10), ("b.pdf", 20)], "").await;
        assert_failed(&w, id, "share-denied", "scope");
        assert_eq!(*cloud.deleted.borrow(), ["item-1", "item-2"]);
        assert!(cloud.names().is_empty());
        let seen = kinds(&w);
        assert!(!seen.contains(&"grant") && !seen.contains(&"post"));
    });
}

#[test]
fn notes_chat_posts_without_a_link() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let id = sendfile(&w, "Notes", &[("a.pdf", 10)], "me").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(kinds(&w), ["graph-token", "drive", "folder", "probe", "session", "range", "post"]);
        let posts = cloud.posts.borrow();
        assert!(posts[0].0.contains("48%3Anotes"));
        let files = files_of(&posts[0].1);
        assert_eq!(files[0]["objectUrl"], format!("{SITE}/Documents/Microsoft Teams Chat Files/a.pdf").as_str());
        assert!(cloud.links.borrow().is_empty());
    });
}

#[test]
fn a_chat_with_an_external_member_refuses_before_any_upload() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let id = sendfile(&w, "Mixed", &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "recipients", "member");
        assert_eq!(kinds(&w), ["graph-token", "drive", "folder", "chats"]);
        assert!(cloud.sessions.borrow().is_empty() && cloud.posts.borrow().is_empty());
        assert!(uploads_left(&w).is_empty());
    });
}

#[test]
fn no_grant_does_not_sign_the_slot_out() {
    run(async {
        // the redeem for Graph refused: the sign-in of Teams is untouched
        {
            let (w, cloud) = setup(Opts::default()).await;
            let (token, sign_in) = (std::fs::read_to_string(&w.l.config.light_token_file).expect("token"), w.l.store.get_state(key::LIGHT_TOKEN));
            *cloud.refusal.borrow_mut() = Some((400, json!({ "error": "invalid_grant", "error_description": "AADSTS65001: consent", "error_codes": [65001] })));
            let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
            assert_failed(&w, id, "no-grant", "scope");
            assert!(!w.l.signed_out.get());
            assert!(w.requests("/authorize").is_empty(), "no browser renewal");
            assert!(!w.net.requests().iter().any(|s| s.url.starts_with("https://graph.microsoft.com/")));
            assert_eq!(std::fs::read_to_string(&w.l.config.light_token_file).expect("token"), token);
            assert_eq!(w.l.store.get_state(key::LIGHT_TOKEN), sign_in);
        }

        // a Graph token without the file scope
        {
            let (w, cloud) = setup(Opts::default()).await;
            cloud.scp.set(Some("User.Read Files.Read"));
            let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
            assert_failed(&w, id, "no-grant", "scope");
            assert_eq!(kinds(&w), ["graph-token"]);
            assert!(!w.l.signed_out.get());
        }

        // no drive
        {
            let (w, cloud) = setup(Opts::default()).await;
            cloud.drive.set(Some(404));
            let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
            assert_failed(&w, id, "no-drive", "HTTP 404");
            assert!(!w.l.signed_out.get());
        }
    });
}

#[test]
fn a_graph_token_of_another_account_is_refused_before_any_request_of_graph() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.oid.set(Some(OTHER));
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "binding", "oid");
        assert_eq!(kinds(&w), ["graph-token"]);
        assert!(!w.l.signed_out.get());
    });
}

#[test]
fn a_controlled_session_a_shared_account_and_an_unknown_account_are_refused_without_a_request() {
    run(async {
        let (w, _) = setup(Opts::default()).await;
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":4000000000,"refused":false,"mcas":true}"#);
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "mcas", "session control");
        w.l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":4000000000,"refused":false,"broker":true}"#);
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "shared-account", "shared broker");
        w.l.store.set_state(key::LIGHT_TOKEN, "");
        w.l.me.borrow_mut().0.clear();
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "binding", "account unknown");
        assert_eq!(graph_requests(&w), 0);
    });
}

#[test]
fn sendfile_rejects_malformed_input_and_deletes_only_its_own_uploads() {
    run(async {
        let (w, _) = setup(Opts::default()).await;
        let dir = w.uploads();
        std::fs::write(dir.join("foreign.bin"), "x").expect("foreign");
        std::fs::write(dir.join("0000000000000001.bin"), "x").expect("somebody else's");
        let named = |file: &str, name: &str| json!({ "files": [{ "file": file, "name": name }], "text": "" }).to_string();
        let staged = |name: &str| {
            let file = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
            std::fs::write(dir.join(&file), "data").expect("upload");
            named(&file, name)
        };
        let six = {
            let list: Vec<Value> = (0..6)
                .map(|i| {
                    let file = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
                    std::fs::write(dir.join(&file), "data").expect("upload");
                    json!({ "file": file, "name": format!("f{i}.pdf") })
                })
                .collect();
            json!({ "files": list, "text": "" }).to_string()
        };
        let twice = {
            let file = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
            std::fs::write(dir.join(&file), "data").expect("upload");
            json!({ "files": [{ "file": file, "name": "a.pdf" }, { "file": file, "name": "b.pdf" }], "text": "" }).to_string()
        };
        let cases = [
            "{".to_string(),
            "[]".to_string(),
            json!({ "files": [], "text": "" }).to_string(),
            json!({ "files": "a.pdf" }).to_string(),
            named("../../secret.bin", "a.pdf"),
            named("foreign.bin", "a.pdf"),
            named("0123456789ABCDEF.bin", "a.pdf"),
            staged("../x.pdf"),
            staged("a/b.pdf"),
            staged("a\\b.pdf"),
            staged("  "),
            staged(""),
            staged(&"x".repeat(256)),
            staged("a\u{0}b.pdf"),
            staged(".."),
            six,
            twice,
            named("fedcba9876543210.bin", "missing.pdf"),
        ];
        for arg2 in cases {
            let id = w.l.store.enqueue("sendfile", &anna(), &arg2);
            w.drain().await;
            assert_failed(&w, id, "upload", "input");
        }
        assert_eq!(uploads_left(&w), ["0000000000000001.bin", "foreign.bin"]);
        assert_eq!(graph_requests(&w), 0);
        assert!(w.l.file_task.borrow().is_none());

        // a chat the list does not have
        let id = w.l.store.enqueue("sendfile", "Nobody", &stage(&w, &[("a.pdf", 10)], ""));
        w.drain().await;
        assert_failed(&w, id, "recipients", "chat");

        // an empty file
        let id = sendfile(&w, &anna(), &[("a.pdf", 0)], "").await;
        assert_failed(&w, id, "empty", "empty");
        assert_eq!(uploads_left(&w), ["0000000000000001.bin", "foreign.bin"]);
        assert_eq!(graph_requests(&w), 0);
    });
}

#[test]
fn a_result_holds_a_reason_and_a_fixed_detail_only() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.session.borrow_mut().insert(1, 403);
        let id = sendfile(&w, &anna(), &[("secret-name.pdf", 10)], "caption text").await;
        let r = result_of(&w, id);
        assert_eq!(r, json!({ "reason": "upload", "detail": "status 403" }));
        let shown = r.to_string();
        for private in ["secret-name", "caption text", "e30.", "upload.example.test", "rolled-refresh"] {
            assert!(!shown.contains(private), "{private}");
        }
    });
}

#[test]
fn a_sign_in_of_the_same_tenant_before_the_next_sync_refuses_every_send() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        signed_in_again(&w, 2000.0);
        for chat in [anna(), "Notes".to_string()] {
            let id = sendfile(&w, &chat, &[("a.pdf", 10)], "").await;
            assert_failed(&w, id, "binding", "account unknown");
        }
        assert_eq!(graph_requests(&w), 0, "no authorization of Graph or OneDrive");
        assert!(kinds(&w).iter().all(|k| *k != "post" && *k != "session"), "no file operation and no message");
        assert!(cloud.sessions.borrow().is_empty() && cloud.posts.borrow().is_empty());
        assert!(!w.l.signed_out.get());
        assert!(uploads_left(&w).is_empty());

        // identified again as the new sign-in: files go, to the chat with oneself included
        redeems_as(&w, OID_A);
        assert!(read_list(&w.l).await);
        assert_eq!((identity::pair_of(&w.l), w.l.me_at.get()), (Some((TID_A.to_string(), OID_A.to_string())), Some(2000.0)));
        // the list read replaced the map `setup` added the chat with oneself to
        w.l.list.borrow_mut().ids.insert("Notes".into(), "48:notes".into());
        for chat in [anna(), "Notes".to_string()] {
            let id = sendfile(&w, &chat, &[("a.pdf", 10)], "").await;
            assert_eq!(status_of(&w, id), "done", "{chat}");
        }
        assert_eq!(cloud.posts.borrow().len(), 2);
    });
}

#[test]
fn a_sign_in_that_changes_while_a_file_uploads_stops_the_send_before_it_shares_or_posts() {
    run(async {
        for chat in [anna(), "Notes".to_string()] {
            let (w, cloud, gate) = held().await;
            let id = w.l.store.enqueue("sendfile", &chat, &stage(&w, &[("a.pdf", 10)], ""));
            pass(&w).await;
            gate.parked(1).await;
            signed_in_again(&w, 2000.0);
            gate.release();
            w.drain().await;
            assert_failed(&w, id, "binding", "changed");
            let seen = kinds(&w);
            for later in ["createLink", "grant", "permissions", "post"] {
                assert!(!seen.contains(&later), "{chat}: {later}");
            }
            assert_eq!(*cloud.deleted.borrow(), ["item-1"], "only the item this command made goes");
            assert!(cloud.names().is_empty() && cloud.posts.borrow().is_empty() && cloud.granted.borrow().is_empty());
            assert!(!w.l.signed_out.get());
        }
    });
}

#[test]
fn a_sign_in_that_changes_after_the_sharing_stops_the_send_before_the_post() {
    run(async {
        let (http, hold) = Hold::wrap(World::pass());
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        let reads = Rc::new(Cell::new(0usize));
        let r = reads.clone();
        let gate = hold.on(move |req| {
            if !req.url.contains("/api/csa/") {
                return false;
            }
            r.set(r.get() + 1);
            r.get() >= 2
        });
        let id = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        pass(&w).await;
        gate.parked(1).await;
        signed_in_again(&w, 2000.0);
        gate.release();
        w.drain().await;
        assert_failed(&w, id, "binding", "changed");
        assert!(!kinds(&w).contains(&"post"));
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(cloud.posts.borrow().is_empty());
    });
}

#[test]
fn the_token_for_the_chat_is_taken_when_the_message_is_about_to_go() {
    run(async {
        let (w, cloud, gate) = held().await;
        let id = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        pass(&w).await;
        gate.parked(1).await;
        w.l.token.renew_all();
        gate.release();
        w.drain().await;
        assert_eq!(status_of(&w, id), "done");
        let seen = w.net.requests();
        let at = |f: &dyn Fn(&Seen) -> bool| seen.iter().rposition(f).expect("request");
        let last_range = at(&|s| s.url.starts_with(UPLOAD));
        let post = at(&|s| s.method == "POST" && s.url.contains("/api/chatsvc/"));
        let teams_token = at(&|s| s.url.contains("/oauth2/v2.0/token") && !for_graph(s));
        assert!(last_range < teams_token && teams_token < post, "redeemed after the upload and before the post");
        assert_eq!(cloud.posts.borrow().len(), 1);
    });
}

#[test]
fn a_chat_token_that_cannot_be_had_before_the_post_refuses_and_cleans_up() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        // after the second read of the members the tokens of Teams end and its token endpoint stops answering
        let (reads, broken, l) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(false)), w.l.clone());
        w.on(move |s| {
            if s.url.contains("/api/csa/") {
                reads.set(reads.get() + 1);
                if reads.get() == 2 {
                    l.token.renew_all();
                    broken.set(true);
                }
                return None;
            }
            (broken.get() && s.url.contains("/oauth2/v2.0/token") && !for_graph(s)).then(|| response(400, &[], r#"{"error":"temporarily_unavailable"}"#))
        });
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_failed(&w, id, "upload", "");
        assert!(cloud.posts.borrow().is_empty());
        assert_eq!(*cloud.deleted.borrow(), ["item-1"]);
        assert!(!w.l.signed_out.get());
    });
}

#[test]
fn a_graph_token_serves_the_sends_of_one_sign_in_and_another_sign_in_redeems_again() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        for name in ["a.pdf", "b.pdf"] {
            let id = sendfile(&w, &anna(), &[(name, 10)], "").await;
            assert_eq!(status_of(&w, id), "done");
        }
        assert_eq!(graph_tokens(&w), 1, "the second send used the access token of the first");

        // another sign-in of the same tenant, identified again: the token of the old one is not served
        signed_in_again(&w, 2000.0);
        redeems_as(&w, OID_A);
        assert!(read_list(&w.l).await);
        let id = sendfile(&w, &anna(), &[("c.pdf", 10)], "").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(graph_tokens(&w), 2);
        assert_eq!(cloud.posts.borrow().len(), 3);
        assert!(!w.l.signed_out.get());
    });
}

#[test]
fn an_expired_sendfile_loses_its_own_uploads_while_the_first_task_runs() {
    run(async {
        let (w, cloud, gate) = held().await;
        let first = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        pass(&w).await;
        gate.parked(1).await;
        let dir = w.uploads();
        let old = now_s() - crate::agent::commands::COMMAND_MAX_AGE - 5;
        let late = w.l.store.enqueue_at(old, "sendfile", "Team", &stage(&w, &[("b.pdf", 10), ("c.pdf", 10)], "late"));
        // arguments that name an upload and a path out of the folder, one name that is no name and a text that is no text
        let stray = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
        std::fs::write(dir.join(&stray), "x").expect("upload");
        std::fs::write(w.slot_dir.join("outside.bin"), "x").expect("outside");
        let broken = json!({ "files": [{ "file": stray, "name": "../bad" }, { "file": "../outside.bin", "name": "ok.pdf" }], "text": 5 }).to_string();
        let malformed = w.l.store.enqueue_at(old, "sendfile", "Mixed", &broken);
        let waiting = stage(&w, &[("d.pdf", 10)], "");
        let fresh = w.l.store.enqueue("sendfile", "Team", &waiting);
        std::fs::write(dir.join("foreign.bin"), "x").expect("foreign");
        std::fs::write(dir.join("0000000000000001.bin"), "x").expect("of nobody");
        std::fs::write(dir.join("0123456789abcdef.png"), "x").expect("image");

        pass(&w).await;
        assert_eq!((status_of(&w, late).as_str(), status_of(&w, malformed).as_str()), ("failed", "failed"));
        assert_eq!((status_of(&w, first).as_str(), status_of(&w, fresh).as_str()), ("running", "pending"));
        let mut kept = vec!["0000000000000001.bin".to_string(), "0123456789abcdef.png".into(), "foreign.bin".into()];
        kept.extend(files::uploads_of(&waiting));
        kept.sort();
        assert_eq!(uploads_left(&w), kept, "only the uploads of the rows that expired are gone");
        assert!(w.slot_dir.join("outside.bin").exists());
        assert!(cloud.posts.borrow().is_empty());

        gate.release();
        w.drain().await;
        assert_eq!((status_of(&w, first).as_str(), status_of(&w, fresh).as_str()), ("done", "done"));
        assert_eq!((status_of(&w, late).as_str(), status_of(&w, malformed).as_str()), ("failed", "failed"));
        assert_eq!(cloud.names(), ["a.pdf", "d.pdf"], "the first task was unaffected and the expired command never posted");
        assert_eq!(cloud.posts.borrow().len(), 2);
    });
}

#[test]
fn files_queued_before_an_absence_are_removed_when_the_agent_resumes_and_runs_the_rest() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let old = now_s() - crate::agent::commands::COMMAND_MAX_AGE - 60;
        let a = w.l.store.enqueue_at(old, "sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let b = w.l.store.enqueue_at(old + 1, "sendfile", "Notes", &stage(&w, &[("b.pdf", 10)], ""));
        let text = w.l.store.enqueue_at(old, "send", &anna(), "stale text");
        assert_eq!(uploads_left(&w).len(), 2);
        // the lane of the commands other than call controls, as the host runs it beside the lane of the calls
        run_light_commands(&w.l, &w.reads(), Lane::Other).await;
        for id in [a, b, text] {
            assert_eq!(status_of(&w, id), "failed");
        }
        assert!(uploads_left(&w).is_empty());
        assert!(cloud.posts.borrow().is_empty() && graph_requests(&w) == 0);

        let id = sendfile(&w, &anna(), &[("c.pdf", 10)], "").await;
        assert_eq!(status_of(&w, id), "done");
        assert_eq!(cloud.names(), ["c.pdf"]);
    });
}

// The lane: a file that takes a while does not hold the other commands up

/// A world whose first range of an upload waits for the test.
async fn held() -> (World, Rc<Cloud>, crate::agent::testing::Handle) {
    let (http, hold) = Hold::wrap(World::pass());
    let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
    let gate = hold.on(|r| r.method == "PUT" && r.url.starts_with(UPLOAD));
    (w, cloud, gate)
}

async fn pass(w: &World) {
    run_light_commands(&w.l, &w.reads(), Lane::All).await;
}

#[test]
fn a_text_for_another_chat_runs_while_a_file_sends() {
    run(async {
        let (w, cloud, gate) = held().await;
        let file = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let text = w.l.store.enqueue("send", "Team", "hello team");
        pass(&w).await;
        gate.parked(1).await;
        assert_eq!(status_of(&w, text), "done");
        assert_eq!(status_of(&w, file), "running");
        assert_eq!(w.l.file_task.borrow().as_ref().map(|t| t.chat.clone()), Some(anna()));
        assert_eq!(cloud.posts.borrow().len(), 1);
        assert_eq!(cloud.posts.borrow()[0].1["content"], "<p>hello team</p>");
        gate.release();
        w.drain().await;
        assert_eq!(status_of(&w, file), "done");
        assert_eq!(cloud.posts.borrow().len(), 2);
    });
}

#[test]
fn a_text_for_the_same_chat_waits_until_the_file_is_done_and_keeps_order() {
    run(async {
        let (w, cloud, gate) = held().await;
        w.l.store.set_state(key::ACTIVE_CHAT, "Team");
        let file = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let open = w.l.store.enqueue("open", &anna(), "");
        let members = w.l.store.enqueue("members", &anna(), "");
        let text = w.l.store.enqueue("send", &anna(), "after the file");
        pass(&w).await;
        gate.parked(1).await;
        pass(&w).await;
        for id in [open, members, text] {
            assert_eq!(status_of(&w, id), "pending");
        }
        assert_eq!(w.l.store.get_state(key::ACTIVE_CHAT), "Team", "same-chat open and members wait behind the file");
        assert!(w.l.store.get_state(&crate::state::members_key(&anna())).is_empty());
        assert_eq!(status_of(&w, file), "running");
        assert!(cloud.posts.borrow().is_empty());
        // however long the upload takes: with every command older than its limit, the ones waiting for it stay
        assert!(w.l.store.expire_pending_commands(-1, &w.l.held.borrow()).is_empty());
        gate.release();
        w.drain().await;
        for id in [file, open, members, text] {
            assert_eq!(status_of(&w, id), "done");
        }
        assert_eq!(w.l.store.get_state(key::ACTIVE_CHAT), anna());
        assert!(!w.l.store.get_state(&crate::state::members_key(&anna())).is_empty());
        let posts = cloud.posts.borrow();
        assert_eq!(posts.len(), 2);
        assert!(posts[0].1["properties"]["files"].is_string());
        assert_eq!(posts[1].1["content"], "<p>after the file</p>");
    });
}

#[test]
fn a_second_sendfile_waits_for_the_first() {
    run(async {
        let (w, cloud, gate) = held().await;
        let first = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let second = w.l.store.enqueue("sendfile", "Team", &stage(&w, &[("b.pdf", 10)], ""));
        let text = w.l.store.enqueue("send", "Team", "after both");
        pass(&w).await;
        gate.parked(1).await;
        pass(&w).await;
        assert_eq!(status_of(&w, first), "running");
        assert_eq!(status_of(&w, second), "pending");
        assert_eq!(status_of(&w, text), "pending", "a text never goes ahead of an earlier file for its chat");
        gate.release();
        w.drain().await;
        for id in [first, second, text] {
            assert_eq!(status_of(&w, id), "done");
        }
        let posts = cloud.posts.borrow();
        assert_eq!(posts.len(), 3);
        assert_eq!(files_of(&posts[0].1)[0]["title"], "a.pdf");
        assert_eq!(files_of(&posts[1].1)[0]["title"], "b.pdf");
        assert_eq!(posts[2].1["content"], "<p>after both</p>");
    });
}

#[test]
fn run_light_commands_returns_while_the_file_task_runs() {
    run(async {
        let (w, cloud, gate) = held().await;
        let file = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let read = w.l.store.enqueue("resync", "", "");
        tokio::time::timeout(Duration::from_secs(10), pass(&w)).await.expect("the pass does not wait for the file");
        assert_eq!(status_of(&w, file), "running");
        assert_eq!(status_of(&w, read), "done", "a read runs while a file sends");
        assert!(w.l.file_task.borrow().is_some());
        gate.parked(1).await;
        // the next pass does not mark the running file as stopped
        pass(&w).await;
        assert_eq!(status_of(&w, file), "running");
        assert!(cloud.posts.borrow().is_empty());
        gate.release();
        w.drain().await;
        assert_eq!(status_of(&w, file), "done");
        assert!(w.l.file_task.borrow().is_none());
        assert!(uploads_left(&w).is_empty());
    });
}

#[test]
fn the_file_task_is_released_whatever_ends_the_command() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        cloud.post.set(Some(503));
        for _ in 0..2 {
            let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
            assert_eq!(status_of(&w, id), "failed");
            assert!(w.l.file_task.borrow().is_none());
        }
        cloud.post.set(None);
        let id = sendfile(&w, &anna(), &[("a.pdf", 10)], "").await;
        assert_eq!(status_of(&w, id), "done", "the next file of the chat goes out");
        assert!(w.l.file_task.borrow().is_none());
    });
}

#[test]
fn serve_runs_the_commands_until_it_is_stopped() {
    run(async {
        let (w, cloud) = setup(Opts::default()).await;
        let stop = Rc::new(Cell::new(false));
        let id = w.l.store.enqueue("send", &anna(), "hello");
        let watch = async {
            while status_of(&w, id) != "done" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.set(true);
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(w.serve(stop.clone()), watch);
        })
        .await
        .expect("served");
        assert_eq!(cloud.posts.borrow().len(), 1);
    });
}

#[test]
fn call_controls_for_the_same_person_run_while_a_file_sends() {
    run(async {
        let (w, _, gate) = held().await;
        let h = worker(&w).await;
        let reply = h.clone();
        let answered = Rc::new(Cell::new(0usize));
        let seen = answered.clone();
        let done_watch = Rc::new(Cell::new(false));
        let stop_watch = done_watch.clone();
        tokio::task::spawn_local(async move {
            while !stop_watch.get() {
                let len = reply.worker.sent.borrow().len();
                while seen.get() < len {
                    let i = seen.get();
                    seen.set(i + 1);
                    let id = reply.worker.sent.borrow()[i]["id"].clone();
                    let _ = reply.say.send(json!({ "command": id, "ok": true }));
                }
                tokio::task::yield_now().await;
            }
        });
        let file = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
        let second_file = w.l.store.enqueue("sendfile", "Team", &stage(&w, &[("b.pdf", 10)], ""));
        let open_same = w.l.store.enqueue("open", &anna(), "");
        pass(&w).await;
        gate.parked(1).await;

        let answer = w.l.store.enqueue("answer", &anna(), r#"{"since":1}"#);
        run_light_commands(&w.l, &w.reads(), Lane::Calls).await;
        assert_eq!(status_of(&w, answer), "done", "answer in Calls lane bypasses file_task for the same name");
        assert_eq!(status_of(&w, file), "running");

        let mute = w.l.store.enqueue("mute", &anna(), r#"{"on":true}"#);
        let hangup = w.l.store.enqueue("hangup", "Team", "");
        run_light_commands(&w.l, &w.reads(), Lane::All).await;
        assert_eq!(status_of(&w, mute), "done", "mute in All lane bypasses file_task for the same name");
        assert_eq!(status_of(&w, hangup), "done", "hangup in All lane bypasses waiting chats");
        assert_eq!(status_of(&w, second_file), "pending");
        assert_eq!(status_of(&w, open_same), "pending");

        gate.release();
        w.drain().await;
        done_watch.set(true);
        for id in [file, second_file, open_same] {
            assert_eq!(status_of(&w, id), "done");
        }
    });
}

#[test]
fn a_file_finished_mid_pass_does_not_let_a_later_file_overtake_an_earlier_one() {
    run(async {
        let (http, hold) = Hold::wrap(World::pass());
        let (w, cloud) = setup(Opts { http: Some(http), ..Default::default() }).await;
        let other_id = "19:other@unq.gbl.spaces";
        w.chats.borrow_mut().push(chat_of(other_id, None, &[mri(OID_A), mri(OTHER)]));
        assert!(read_list(&w.l).await);
        let other_chat = format!("Person {OTHER}");
        // the second list read replaced the map `setup` added the chat with oneself to
        w.l.list.borrow_mut().ids.insert("Notes".into(), "48:notes".into());
        w.net.clear();

        let post_gate = hold.on(|r| r.method == "POST" && r.url.contains("19%3Aanna"));
        let mid_gate = hold.on(|r| r.method == "POST" && r.url.contains("19%3Aother"));

        let first = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("first.pdf", 10)], ""));
        pass(&w).await;
        post_gate.parked(1).await;
        assert_eq!(status_of(&w, first), "running");

        let second = w.l.store.enqueue("sendfile", "Team", &stage(&w, &[("second.pdf", 10)], ""));
        let third = w.l.store.enqueue("send", &other_chat, "middle text");
        let fourth = w.l.store.enqueue("sendfile", "Notes", &stage(&w, &[("fourth.pdf", 10)], ""));
        let fifth = w.l.store.enqueue("send", "Notes", "after fourth");

        let drive = async {
            mid_gate.parked(1).await;
            post_gate.release();
            while status_of(&w, first) != "done" {
                tokio::task::yield_now().await;
            }
            assert!(w.l.file_task.borrow().is_none(), "the first file finished while the middle send awaited");
            mid_gate.release();
        };
        tokio::join!(pass(&w), drive);

        assert_eq!(status_of(&w, second), "pending");
        assert_eq!(status_of(&w, third), "done");
        assert_eq!(status_of(&w, fourth), "pending", "a later sendfile must not start ahead of the skipped earlier one");
        assert_eq!(status_of(&w, fifth), "pending", "a text behind the held fourth sendfile stays behind it");

        w.drain().await;
        for id in [first, second, third, fourth, fifth] {
            assert_eq!(status_of(&w, id), "done");
        }
        let posts = cloud.posts.borrow();
        assert_eq!(posts.len(), 5);
        assert_eq!(files_of(&posts[0].1)[0]["title"], "first.pdf");
        assert_eq!(posts[1].1["content"], "<p>middle text</p>");
        assert_eq!(files_of(&posts[2].1)[0]["title"], "second.pdf");
        assert_eq!(files_of(&posts[3].1)[0]["title"], "fourth.pdf");
        assert_eq!(posts[4].1["content"], "<p>after fourth</p>");
    });
}

#[test]
fn stopping_a_slot_cancels_an_in_flight_file_and_read_at_once_and_ignores_a_spent_abort() {
    run(async {
        for native in [false, true] {
            let (http, hold) = Hold::wrap(World::pass());
            let extra: &[(&str, &str)] = if native { &[("NATIVE_CALLS", "1")] } else { &[] };
            let w = World::build(extra, Opts { http: Some(http), layout: Layout::Data, me: None });
            let cloud = Rc::new(Cloud::default());
            cloud.folder.set(true);
            let c = cloud.clone();
            w.on(move |s| c.answer(s));
            w.on(|s| s.url.contains("/authsvc/").then(|| response(200, &[], r#"{"tokens":{"skypeToken":"test"},"regionGtms":{}}"#)));
            *w.chats.borrow_mut() = vec![chat_of(ANNA_ID, None, &[mri(OID_A), mri(PEER)])];
            assert!(read_list(&w.l).await);
            w.l.auth().await.expect("token");
            identified(&w);
            w.net.clear();

            let link_gate = hold.on(|r| r.url.ends_with("/createLink"));
            let feed_hits = Rc::new(Cell::new(0usize));
            let fh = feed_hits.clone();
            let feed_gate = hold.on(move |r| {
                if !r.url.contains("48%3Anotifications") {
                    return false;
                }
                let n = fh.get() + 1;
                fh.set(n);
                n >= 2
            });

            let id = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("a.pdf", 10)], ""));
            let abort = Abort::new();
            let running = tokio::task::spawn_local(run_light(w.l.clone(), abort.clone()));
            link_gate.parked(1).await;
            assert_eq!(status_of(&w, id), "running");
            w.l.due_activity.set(0);
            feed_gate.parked(1).await;

            abort.abort();
            tokio::time::timeout(Duration::from_millis(200), running)
                .await
                .expect("abort stops the slot without waiting for the held read or the file")
                .expect("joined");
            assert_eq!(status_of(&w, id), "running", "the interrupted command stays running until the next start");
            assert!(w.l.file_task.borrow().is_none());
            assert!(uploads_left(&w).is_empty());
            assert_eq!(cloud.names(), ["a.pdf"], "already uploaded remote item remains untouched");
            assert!(cloud.deleted.borrow().is_empty());
            if native {
                assert_eq!(*w.workers.borrow()[0].2.worker.kills.borrow(), [libc::SIGTERM]);
            }

            link_gate.release();
            feed_gate.release();
            settle().await;
            assert!(cloud.posts.borrow().is_empty(), "releasing after stop never posts");
            assert!(cloud.granted.borrow().is_empty(), "releasing after stop never grants");
            assert_eq!(status_of(&w, id), "running", "no stale finish_command after stop");

            let queued_after = w.l.store.enqueue("sendfile", &anna(), &stage(&w, &[("b.pdf", 10)], ""));
            pass(&w).await;
            assert_eq!(status_of(&w, queued_after), "pending", "an aborted light instance starts no new task");
            let spent = Abort::new();
            spent.abort();
            run_light(w.l.clone(), spent).await;
            assert_eq!(status_of(&w, queued_after), "pending");
            assert!(w.l.file_task.borrow().is_none());
        }
    });
}

#[test]
fn restarting_a_slot_in_the_host_marks_the_stopped_file_unconfirmed_and_never_overwrites_it() {
    use crate::agent::host::{SlotHost, Timing};

    run(async {
        // held in a struct: the test awaits with the lock taken, as `World` does
        struct EnvLock {
            _guard: std::sync::MutexGuard<'static, ()>,
        }
        let _env = EnvLock { _guard: crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner()) };
        let dir = temp_dir();
        let (data, slot_dir) = (dir.join("data"), dir.join("data").join("7"));
        std::fs::create_dir_all(slot_dir.join("uploads")).expect("slot dir");
        let net = Net::new();
        let cloud = Rc::new(Cloud::default());
        cloud.folder.set(true);
        let chats = vec![chat_of(ANNA_ID, None, &[mri(OID_A), mri(PEER)])];
        {
            let (c, chats) = (cloud.clone(), chats.clone());
            net.respond(move |s| {
                if let Some(r) = c.answer(s) {
                    return r;
                }
                let u = &s.url;
                if u.contains("/oauth2/v2.0/token") && s.text().contains("grant_type=refresh_token") {
                    return response(200, &[], &json!({ "access_token": jwt_of(OID_A), "expires_in": 3600 }).to_string());
                }
                if u.contains("/api/csa/") {
                    return response(200, &[], &json!({ "chats": chats }).to_string());
                }
                if u.contains("/beta/users/fetch") {
                    let people: Vec<Value> = s
                        .json()
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|m| {
                            let m = m.as_str().unwrap_or("");
                            let last = m.split(':').next_back().unwrap_or("");
                            json!({ "mri": m, "displayName": format!("Person {last}"), "givenName": last })
                        })
                        .collect();
                    return response(200, &[], &json!({ "value": people }).to_string());
                }
                if u.contains("getpresence") {
                    return response(200, &[], "[]");
                }
                if u.contains("48%3Anotifications") || u.contains("48%3Anotes") || u.contains("pageSize=50") {
                    return response(200, &[], r#"{"messages":[]}"#);
                }
                if u.contains("presence.teams.microsoft.com/v1/me/") {
                    return response(200, &[], "");
                }
                response(404, &[], "{}")
            });
        }
        let (http, hold) = Hold::wrap(net.http());
        let upload_gate = hold.on(|r| r.method == "PUT" && r.url.starts_with(UPLOAD));

        let db_path = slot_dir.join("messages.db");
        let app_db = data.join("app.db");
        {
            let store = Store::open(&db_path).expect("store");
            store.set_state(key::ME, r#"{"name":"Me Myself","email":"","tenant":"","av":"","logo":""}"#);
            store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":4000000000,"refused":false}"#);
        }
        StoredToken { refresh_token: "rt".into(), client_id: "client".into(), tenant_id: TID_A.into(), region: "emea".into(), expires_on: now_s() + 20 * 3600, capture_id: None }
            .save(&slot_dir.join("light-token.json"))
            .expect("token");

        let events: Rc<RefCell<Vec<Value>>> = Rc::default();
        let ev = events.clone();
        let runner_http = http.clone();
        let (runner_db, runner_app) = (db_path.clone(), app_db.clone());
        let runner: crate::agent::host::SlotRunner = Rc::new(move |_, mut env, abort| {
            env.insert("ACCOUNT".into(), "7".into());
            env.insert("DOMAIN".into(), "relay.example".into());
            env.insert("LIGHT_POLL".into(), "60".into());
            env.insert("DB_PATH".into(), runner_db.display().to_string());
            env.insert("APP_DB".into(), runner_app.display().to_string());
            let config = load(&env).expect("config");
            let store = Store::open(&config.db_path).expect("store");
            let (spawn, _) = spawner();
            let l = Light::new(Parts {
                token: Rc::new(Token::new(config.light_token_file.clone(), None, runner_http.clone())),
                config,
                store,
                notifier: Rc::new(FakeNotify::default()),
                http: runner_http.clone(),
                calls_wanted: Box::new(|| false),
                status: None,
                spawn,
            });
            Box::pin(async move {
                run_light(l, abort).await;
                Ok(())
            })
        });
        let fast = Timing { min_delay_ms: 10, max_delay_ms: 40, stable_ms: 1000, stop_grace_ms: 200 };
        let host = SlotHost::new(runner, Box::new(move |m| ev.borrow_mut().push(m)), fast);

        let control = Store::open(&db_path).expect("control store");
        let file_name = format!("{:016x}.bin", STAGED.fetch_add(1, Ordering::SeqCst));
        std::fs::write(slot_dir.join("uploads").join(&file_name), bytes(10)).expect("upload");
        let arg2 = json!({ "files": [{ "file": file_name, "name": "first.pdf" }], "text": "" }).to_string();
        let first = control.enqueue("sendfile", &anna(), &arg2);

        host.handle(json!({ "op": "start", "slot": 7, "env": { "GEN": "1" } })).await;
        upload_gate.parked(1).await;
        assert_eq!(control.command_status(first).as_deref(), Some("running"));

        // stop the slot while the upload is parked
        host.handle(json!({ "op": "stop", "slot": 7 })).await;
        assert!(events.borrow().contains(&json!({ "slot": 7, "event": "stopped" })));
        assert_eq!(control.command_status(first).as_deref(), Some("running"));

        // start the slot again: the interrupted file becomes unconfirmed, a new same-chat text goes out, and releasing
        // the old upload never completes the stopped file or overwrites unconfirmed
        let second = control.enqueue("send", &anna(), "after restart");
        host.handle(json!({ "op": "start", "slot": 7, "env": { "GEN": "2" } })).await;
        upload_gate.release();
        for _ in 0..200 {
            if control.command_status(second).as_deref() == Some("done") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        settle().await;
        assert_eq!(control.command_status(second).as_deref(), Some("done"));
        assert_eq!(control.command_status(first).as_deref(), Some("unconfirmed"), "never overwritten by a stale task");
        {
            let posts = cloud.posts.borrow();
            assert_eq!(posts.len(), 1, "only the text after the restart was posted");
            assert_eq!(posts[0].1["content"], "<p>after restart</p>");
        }

        host.shutdown(Duration::from_millis(200)).await;
    });
}

const SHARED_LINK: &str = "https://contoso.sharepoint.com/sites/x/Shared%20Documents/report.pdf";
const RAW: &str = "https://contoso.sharepoint.com/sites/x/_layouts/15/download.aspx?tempauth=";

/// The item behind `SHARED_LINK` and the bytes of its download address; `refused` answers 403 to that many ranges first.
fn file_behind_a_link(w: &World, content: &'static str, refused: usize) {
    let refused = Cell::new(refused);
    let asked = Cell::new(0);
    w.on(move |s| {
        if s.url == format!("{GRAPH_V1}/shares/{}/driveItem", crate::agent::files::share::share_id(SHARED_LINK)) {
            asked.set(asked.get() + 1);
            return ok(json!({ "size": content.len(), "file": {}, "@microsoft.graph.downloadUrl": format!("{RAW}{}", asked.get()) }));
        }
        if !s.url.starts_with(RAW) {
            return None;
        }
        let (at, end) = s.header("Range")?.strip_prefix("bytes=")?.split_once('-')?;
        let (at, end): (usize, usize) = (at.parse().ok()?, end.parse().ok()?);
        if at > 0 && refused.get() > 0 {
            refused.set(refused.get() - 1);
            return Some(response(403, &[], ""));
        }
        Some(response(206, &[("Content-Range", &format!("bytes {at}-{end}/{}", content.len()))], &content[at..=end]))
    });
}

fn downloaded_files(w: &World) -> Vec<String> {
    std::fs::read_dir(&w.l.config.files_dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
}

#[test]
fn a_light_account_downloads_a_file_into_the_files_folder_as_the_browser_agent_names_it() {
    run(async {
        let w = World::new(&[]);
        file_behind_a_link(&w, "0123456789", 0);
        let id = w.l.store.enqueue("download", SHARED_LINK, r#"{"name":"report.pdf"}"#);
        w.drain().await;
        assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        let file = crate::agent::web::media::download_file(SHARED_LINK, "report.pdf");
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(id)), json!({ "f": file }).to_string());
        assert_eq!(w.l.store.get_state(&crate::state::cmd_progress_key(id)), "100");
        assert_eq!(downloaded_files(&w), std::slice::from_ref(&file));
        assert_eq!(std::fs::read(w.l.config.files_dir.join(&file)).expect("file"), b"0123456789");
        let raw = w.requests("download.aspx");
        assert!(raw.len() == 1 && raw[0].header("Authorization").is_none(), "the download address takes no token");
        assert!(w.requests("/driveItem")[0].header("Authorization").is_some());
    });
}

#[test]
fn a_meeting_read_mints_once_renews_an_unchanged_observation_and_invalidates_a_changed_one() {
    paused(async {
        let mut j = joinable().await;
        let obs = meeting_obs(&j.w).await;
        let row = note(&j.w, CHAT);
        let mut keys: Vec<&str> = row.as_object().expect("row").keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["live", "obs", "ok", "ts"]);
        assert_eq!((row["live"].clone(), row["ok"].clone()), (json!(true), json!(true)));
        assert_eq!(obs.len(), 16);
        for secret in [THREAD, TENANT, ORGANIZER, THREAD_CODE, THREAD_PASS] {
            assert!(!row.to_string().contains(secret), "the note names nothing of the meeting");
        }
        let stamp = hold::sign_in(SLOT).expect("bound");
        assert_eq!(
            hold::observation(SLOT, &obs),
            Some(hold::Observed { chat: CHAT.into(), thread: THREAD.into(), owner: OWNER.into(), epoch: EPOCH, stamp })
        );
        assert_eq!(thread_reads(&j.w), 1);

        // an unchanged target keeps its handle and renews the expiry: the first timer (120 s) finds a newer generation
        tokio::time::sleep(Duration::from_secs(100)).await;
        assert_eq!(meeting_obs(&j.w).await, obs);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(hold::observation(SLOT, &obs).is_some(), "renewed at 100 s, alive at 130 s");
        tokio::time::sleep(Duration::from_secs(91)).await;
        assert!(hold::observation(SLOT, &obs).is_none(), "its own renewed timer, at 220 s, removed it");
        let first = meeting_obs(&j.w).await;
        assert_eq!(first.len(), 16);
        assert_ne!(first, obs, "a read after the expiry mints a new handle");

        // a changed thread that is not live: the handle goes at once and the note holds none
        j.threads.borrow_mut().insert(OTHER_THREAD.into(), (200, ended_thread()));
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), OTHER_THREAD.into());
        assert_eq!(meeting_obs(&j.w).await, "");
        assert!(hold::observation(SLOT, &first).is_none());
        assert_eq!((note(&j.w, CHAT)["live"].clone(), note(&j.w, CHAT)["ok"].clone()), (json!(false), json!(false)));
        // the chat maps to its thread again and the target is live: a new handle
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), THREAD.into());
        let second = meeting_obs(&j.w).await;
        assert_eq!(second.len(), 16);
        assert_ne!(second, first);

        // the meeting ended, then a live meeting without a target
        j.threads.borrow_mut().insert(THREAD.into(), (200, ended_thread()));
        assert_eq!(meeting_obs(&j.w).await, "");
        assert!(hold::observation(SLOT, &second).is_none());
        assert_eq!(note(&j.w, CHAT)["live"], json!(false));
        j.threads.borrow_mut().insert(THREAD.into(), (200, targetless_thread()));
        assert_eq!(meeting_obs(&j.w).await, "");
        assert_eq!((note(&j.w, CHAT)["live"].clone(), note(&j.w, CHAT)["ok"].clone()), (json!(true), json!(false)));
        j.threads.borrow_mut().insert(THREAD.into(), (200, live_thread()));
        let third = meeting_obs(&j.w).await;
        assert_ne!(third, second);

        // a sign-in change: nothing is read, the handle goes, and no handle comes back until a valid registration can publish
        let reads = thread_reads(&j.w);
        capture_to(&j.w.l, "capture-2");
        assert_eq!(meeting_obs(&j.w).await, "");
        assert!(hold::observation(SLOT, &third).is_none());
        assert_eq!(note(&j.w, CHAT)["ok"], json!(false));
        assert_eq!(thread_reads(&j.w), reads, "the sign-in is sampled before the thread is read");
        assert_eq!(meeting_obs(&j.w).await, "");
        rerun(&mut j).await;
        let fourth = meeting_obs(&j.w).await;
        assert_eq!(fourth.len(), 16);
        assert_ne!(fourth, third);
        assert_eq!(hold::observation(SLOT, &fourth).map(|o| o.stamp), hold::sign_in(SLOT));
    });
}

#[test]
fn a_chat_join_joins_the_observed_thread_rereads_it_and_sends_the_target_in_memory_only() {
    run(async {
        let j = joinable().await;
        crate::push::notify::tap();
        let obs = meeting_obs(&j.w).await;
        assert_eq!(thread_reads(&j.w), 1);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, done());
        assert_eq!(thread_reads(&j.w), 2, "the thread is read again at the tap");
        let ids = json!({ "thread": THREAD, "tenant": TENANT, "organizer": ORGANIZER, "data": { "meetingCode": THREAD_CODE, "passcode": THREAD_PASS } });
        assert_eq!(joins(&j.h), [json!({ "op": "join", "via": "chat", "target": ids, "name": CHAT, "expect": THREAD })]);
        let secrets = [TENANT, ORGANIZER, THREAD_CODE, THREAD_PASS];
        assert_eq!(found_in(&j.w, &secrets), Vec::<String>::new());
        let lines = crate::push::notify::tapped();
        assert!(!lines.iter().any(|l| secrets.iter().any(|s| l.contains(s))), "{lines:?}");
    });
}

#[test]
fn a_chat_join_whose_name_now_maps_to_another_chat_fails_with_stale_chat() {
    run(async {
        let j = joinable().await;
        let obs = meeting_obs(&j.w).await;
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), OTHER_THREAD.into());
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("stale-chat"));
        assert!(joins(&j.h).is_empty());
        assert_eq!(thread_reads(&j.w), 1, "nothing is read for a stale chat");
        // the list moves to another thread while the tap reads its own: the check after the read refuses
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), THREAD.into());
        let l = j.w.l.clone();
        j.w.on(move |s| {
            if s.url.contains("view=msnp24Equivalent") && !s.url.contains("/messages") {
                l.list.borrow_mut().ids.insert(CHAT.into(), OTHER_THREAD.into());
            }
            None
        });
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("stale-chat"));
        assert!(joins(&j.h).is_empty());
        assert_eq!(thread_reads(&j.w), 2, "the mapping moved during the read");
    });
}

#[test]
fn a_chat_join_whose_meeting_is_not_live_or_has_no_target_fails_with_its_reason() {
    run(async {
        let j = joinable().await;
        let obs = meeting_obs(&j.w).await;
        assert_eq!(note(&j.w, CHAT)["ok"], json!(true));
        j.threads.borrow_mut().insert(THREAD.into(), (200, ended_thread()));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("not-live"));
        assert_eq!(note(&j.w, CHAT)["ok"], json!(true), "the note says ok and the re-read decides");
        j.threads.borrow_mut().insert(THREAD.into(), (200, targetless_thread()));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("no-target"));
        j.threads.borrow_mut().remove(THREAD);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("not-live"), "an unreadable thread proves nothing");
        // a transport error during the re-read is an unreadable thread too: a reason, nothing sent
        j.w.net.fail("connection reset");
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("not-live"), "a failed read proves nothing");
        j.threads.borrow_mut().insert(THREAD.into(), (200, live_thread()));
        hold::forget_observation(SLOT, CHAT);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("expired"));
        assert!(joins(&j.h).is_empty());
    });
}

#[test]
fn a_link_join_takes_its_input_once_and_sends_the_target() {
    run(async {
        let j = joinable().await;
        let input = put(1, LINK);
        let args = link_args(&input);
        let id = queued(&j.w, "joinlink", "", args.clone()).await;
        assert_eq!(outcome(&j.w, id), done());
        assert_eq!(joins(&j.h), [json!({ "op": "join", "via": "link", "target": { "code": LINK_CODE, "passcode": LINK_PASS } })]);
        assert!(hold::take_input(SLOT, &input).is_none(), "the hold no longer has the input");
        let db = rusqlite::Connection::open(&j.w.l.config.db_path).expect("db");
        let (arg1, arg2): (String, String) = db.query_row("SELECT arg1, arg2 FROM commands WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).expect("row");
        assert_eq!((arg1.as_str(), arg2.as_str()), ("", args.to_string().as_str()), "the command row holds the id and nothing of the link");
        assert_eq!(run_command(&j.w, "joinlink", "", args).await, failed("expired"));
        assert_eq!(joins(&j.h).len(), 1);
    });
}

#[test]
fn an_expired_missing_or_revoked_input_fails_with_expired_and_a_bad_link_with_bad_link() {
    run(async {
        let j = joinable().await;
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input_id(2))).await, failed("expired"), "never put");
        assert_eq!(run_command(&j.w, "joinlink", "", link_args("")).await, failed("expired"), "no input named");
        assert_eq!(run_command(&j.w, "joinlink", "", json!({ "owner": OWNER, "epoch": EPOCH })).await, failed("expired"));
        let revoked = put(3, LINK);
        hold::revoke_input(SLOT, &revoked);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&revoked)).await, failed("expired"));
        let bad = put(4, BAD_LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&bad)).await, failed("bad-link"));
        assert!(hold::take_input(SLOT, &bad).is_none(), "a bad link is consumed too");
        assert!(joins(&j.h).is_empty());

        // the lanes: both joins run in the calls lane and the read in the other one, so a read of the chat list never holds a
        // join up. The refusal list names them too (plan-mandated: the handlers answer both kinds, so it changes nothing here).
        assert!(LIGHT_UNSUPPORTED.contains(&"join") && LIGHT_UNSUPPORTED.contains(&"joinlink"));
        let input = put(7, LINK);
        let obs = meeting_obs(&j.w).await;
        let join = j.w.l.store.enqueue("join", CHAT, &join_args(&obs).to_string());
        let joinlink = j.w.l.store.enqueue("joinlink", "", &link_args(&input).to_string());
        let read = j.w.l.store.enqueue("meeting", CHAT, "{}");
        let status = |id: i64| j.w.l.store.command_status(id).unwrap_or_default();
        run_light_commands(&j.w.l, &j.w.reads(), Lane::Other).await;
        assert_eq!((status(join).as_str(), status(joinlink).as_str(), status(read).as_str()), ("pending", "pending", "done"));
        assert!(joins(&j.h).is_empty());
        let read = j.w.l.store.enqueue("meeting", CHAT, "{}");
        run_light_commands(&j.w.l, &j.w.reads(), Lane::Calls).await;
        assert_eq!((status(join).as_str(), status(joinlink).as_str(), status(read).as_str()), ("done", "done", "pending"));
        assert_eq!(joins(&j.h).len(), 2);
    });
}

#[test]
fn a_changed_owner_or_epoch_fails_with_rebound_and_consumes_the_input() {
    run(async {
        let j = joinable().await;
        for (owner, epoch) in [("someone-else", EPOCH), (OWNER, EPOCH + 1)] {
            let input = put(5, LINK);
            assert_eq!(run_command(&j.w, "joinlink", "", json!({ "input": input, "owner": owner, "epoch": epoch })).await, failed("rebound"));
            assert!(hold::take_input(SLOT, &input).is_none());
        }
        // the slot row moved to another owner after the put
        let input = put(6, LINK);
        app_sql(&j.w, "UPDATE teams_accounts SET owner_id = 'moved'");
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, failed("rebound"));
        assert!(hold::take_input(SLOT, &input).is_none());
        app_sql(&j.w, &format!("UPDATE teams_accounts SET owner_id = '{OWNER}'"));
        j.calls.refresh_join();
        // the same for a chat join: the observation is forgotten
        let obs = meeting_obs(&j.w).await;
        assert_eq!(obs.len(), 16);
        assert_eq!(run_command(&j.w, "join", CHAT, json!({ "obs": obs, "owner": OWNER, "epoch": EPOCH + 1 })).await, failed("rebound"));
        assert!(hold::observation(SLOT, &obs).is_none());
        assert!(joins(&j.h).is_empty());
    });
}

/// A world on a shared Microsoft account whose token is of a Teams app, so that its calling worker starts.
fn broker_world() -> World {
    let w = World::new(&[
        ("NATIVE_CALLS", "1"),
        ("SHARED_BROKER_URL", "http://agent"),
        ("SHARED_BROKER_KEY", "k"),
        ("SHARED_BROKER_ACCOUNT", "me@example.com"),
        ("SHARED_BROKER_REGION", "emea"),
    ]);
    w.on(|s| {
        s.url.contains("/api/token-resource").then(|| {
            let claims = json!({ "appid": "1fec8e78-bce4-4aaf-ab1b-5451cc387264", "exp": 9_999_999_999i64 });
            let token = format!("x.{}.x", crate::js::base64_url(claims.to_string().as_bytes()));
            response(200, &[], &json!({ "token": token }).to_string())
        })
    });
    w
}

#[test]
fn without_a_capable_bound_child_a_meeting_read_is_unsupported_and_an_unminted_join_handle_is_expired() {
    run(async {
        let node = [("NATIVE_CALLS", "1"), ("CALLING_HOST", "/opt/calling-host.mjs")];
        for case in ["no caps", "caps without join", "node worker", "broker", "refused at start", "moved across authz"] {
            let plain = || World::new(&[("NATIVE_CALLS", "1")]);
            let (w, start, ready) = match case {
                "no caps" => (plain(), Start::Valid, Some(json!({ "stage": "worker-ready" }))),
                "caps without join" => (plain(), Start::Valid, Some(json!({ "stage": "worker-ready", "caps": ["other"] }))),
                "node worker" => (World::new(&node), Start::Valid, Some(json!({ "stage": "worker-ready" }))),
                "broker" => (broker_world(), Start::Valid, capable()),
                "refused at start" => (plain(), Start::Refused, capable()),
                _ => (plain(), Start::Moved, capable()),
            };
            let j = rig(w, start, ready).await;
            let listed = ChatEntry { name: CHAT.into(), kind: "meeting".into(), ..Default::default() };
            j.w.l.store.save_chats(&[listed], true).expect("chats");
            j.threads.borrow_mut().insert(THREAD.into(), (200, live_thread()));
            assert_eq!(j.w.l.store.get_state(key::CALL_AUDIO), "1", "{case}: ordinary calls keep call_audio");
            assert_eq!(j.w.l.store.get_state(key::CALL_JOIN), "0", "{case}");
            // a row that says "1" is a projection: only the binding of the current child decides
            j.w.l.store.set_state(key::CALL_JOIN, "1");
            assert_eq!(run_command(&j.w, "meeting", CHAT, json!({})).await, failed("unsupported"), "{case}");
            assert_eq!(note(&j.w, CHAT)["obs"], json!(""), "{case}");
            assert_eq!(run_command(&j.w, "join", CHAT, join_args("0123456789abcdef")).await, failed("expired"), "{case}");
            assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input_id(1))).await, failed("expired"), "{case}");
            assert_eq!(hold::count(), 0, "{case}: nothing is minted");
            assert_eq!(thread_reads(&j.w), 0, "{case}: nothing is read");
            assert!(j.h.worker.sent.borrow().is_empty(), "{case}: nothing is sent");
        }
        // a host with no native calls at all (the rollback build): both entries are unsupported
        let j = joinable().await;
        *j.w.l.calls.borrow_mut() = None;
        assert_eq!(run_command(&j.w, "meeting", CHAT, json!({})).await, failed("unsupported"));
        assert_eq!(note(&j.w, CHAT)["obs"], json!(""));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args("0123456789abcdef")).await, failed("unsupported"));
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input_id(1))).await, failed("unsupported"));
        assert!(joins(&j.h).is_empty());
    });
}

#[test]
fn the_refusal_of_the_worker_becomes_the_reason_of_the_command() {
    run(async {
        let j = joinable().await;
        let obs = meeting_obs(&j.w).await;
        for (text, chat, link) in [("call already active", "busy", "busy"), ("bad target", "no-target", "bad-link")] {
            j.reply.set(Some(text));
            assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed(chat), "{text}");
            let input = put(7, LINK);
            assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, failed(link), "{text}");
        }
        j.reply.set(Some("something else entirely"));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed(""), "other text gives no reason");
        let input = put(8, LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, failed(""));
        j.reply.set(Some(""));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed(""), "an answer without text gives none");
        assert_eq!(joins(&j.h).len(), 7, "every refusal was sent");
        j.reply.set(None);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, done());
    });
}

#[test]
fn no_outcome_leaves_the_link_in_any_state_row_database_file_wal_or_log_line() {
    run(async {
        crate::push::notify::tap();
        let j = joinable().await;
        let needles = [LINK, LINK_CODE, LINK_PASS, BAD_LINK, "Bad9Pass", MARKER];
        // the database file, its `-wal` and the lines the crate wrote, after each outcome
        let scan = |w: &World, what: &str| {
            assert_eq!(found_in(w, &needles[..5]), Vec::<String>::new(), "{what}");
            let lines = crate::push::notify::tapped();
            assert!(!lines.iter().any(|l| needles[..5].iter().any(|n| l.contains(n))), "{what}: {lines:?}");
            crate::push::notify::tap();
        };
        // the scanner finds a marker written on purpose to the same database
        assert_eq!(found_in(&j.w, &needles), Vec::<String>::new());
        j.w.l.store.set_state("control", MARKER);
        assert!(!found_in(&j.w, &[MARKER]).is_empty(), "the scan sees what the database holds");
        j.w.l.store.set_state("control", "");
        // sent, repeated, revoked, a bad link, a changed owner, a moved slot row, refused by the worker
        let sent = put(1, LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&sent)).await, done());
        scan(&j.w, "sent");
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&sent)).await, failed("expired"));
        scan(&j.w, "repeated");
        let revoked = put(2, LINK);
        hold::revoke_input(SLOT, &revoked);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&revoked)).await, failed("expired"));
        scan(&j.w, "revoked");
        let bad = put(3, BAD_LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&bad)).await, failed("bad-link"));
        scan(&j.w, "bad link");
        let moved = put(4, LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", json!({ "input": moved, "owner": "someone-else", "epoch": EPOCH })).await, failed("rebound"));
        scan(&j.w, "changed owner");
        let row = put(5, LINK);
        app_sql(&j.w, "UPDATE teams_accounts SET owner_id = 'moved'");
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&row)).await, failed("rebound"));
        scan(&j.w, "moved slot row");
        app_sql(&j.w, &format!("UPDATE teams_accounts SET owner_id = '{OWNER}'"));
        j.calls.refresh_join();
        j.reply.set(Some("call already active"));
        let refused = put(6, LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&refused)).await, failed("busy"));
        scan(&j.w, "refused by the worker");
        // a worker that cannot join
        let plain = rig(World::new(&[("NATIVE_CALLS", "1")]), Start::Valid, Some(json!({ "stage": "worker-ready" }))).await;
        assert_eq!(run_command(&plain.w, "joinlink", "", link_args(&input_id(7))).await, failed("expired"));
        scan(&plain.w, "a worker that cannot join");
    });
}

#[test]
fn a_meeting_read_that_fails_or_asks_about_another_kind_of_chat_keeps_the_note() {
    run(async {
        let j = joinable().await;
        let obs = meeting_obs(&j.w).await;
        let kept = j.w.l.store.get_state(&crate::state::meeting_key(CHAT));
        assert_eq!(obs.len(), 16);
        // the thread cannot be read and the sign-in is what it was: the note and the handle stay
        j.threads.borrow_mut().insert(THREAD.into(), (500, json!({})));
        let reads = thread_reads(&j.w);
        run_command(&j.w, "meeting", CHAT, json!({})).await;
        assert_eq!(thread_reads(&j.w), reads + 1);
        assert_eq!(j.w.l.store.get_state(&crate::state::meeting_key(CHAT)), kept);
        assert!(hold::observation(SLOT, &obs).is_some());
        assert!(hold::sign_in(SLOT).is_some(), "the sample is still valid");
        // another kind of chat: no read, the note is left as it is
        j.w.l.store.set_state(&crate::state::meeting_key("Person anna"), "sentinel");
        run_command(&j.w, "meeting", "Person anna", json!({})).await;
        assert_eq!(j.w.l.store.get_state(&crate::state::meeting_key("Person anna")), "sentinel");
        assert_eq!(thread_reads(&j.w), reads + 1);
        // the thread cannot be read and the sign-in changed under the read: nothing is kept
        let l = j.w.l.clone();
        j.w.on(move |s| {
            if s.url.contains("view=msnp24Equivalent") && !s.url.contains("/messages") {
                capture_to(&l, "capture-2");
            }
            None
        });
        run_command(&j.w, "meeting", CHAT, json!({})).await;
        assert_eq!((note(&j.w, CHAT)["ok"].clone(), note(&j.w, CHAT)["obs"].clone()), (json!(false), json!("")));
        assert!(hold::observation(SLOT, &obs).is_none());
    });
}

fn call_message(caller: &str, since: i64, ended: bool, meeting: Option<Value>) -> Value {
    let mut call = json!({ "caller": caller, "since": since, "seen": since + 5, "ringing": false, "active": !ended, "ended": ended, "answered": true, "muted": true });
    if let Some(m) = meeting {
        call["meeting"] = m;
    }
    json!({ "call": call })
}

fn row_of(w: &World, k: &str) -> Value {
    serde_json::from_str(&w.l.store.get_state(k)).unwrap_or(Value::Null)
}

#[test]
fn an_ended_meeting_call_leaves_one_end_row_and_no_names_and_an_ordinary_ended_call_leaves_none() {
    run(async {
        let j = joinable().await;
        let w = &j.w;
        // a member list that would name the caller of an ordinary call, and would rename a meeting by mistake
        w.l.list.borrow_mut().members.insert("19:other@thread.v2".into(), vec![format!("8:orgid:{CHAT}"), mri("stranger")]);
        w.l.list.borrow_mut().names.insert("19:other@thread.v2".into(), "Wrong Name".into());
        // an ordinary call keeps its lookup, and an ordinary end leaves no end row
        j.say(call_message(&mri("stranger"), 500, false, None)).await;
        assert_eq!(row_of(w, key::CALL)["caller"], "Wrong Name");
        j.say(call_message(&mri("stranger"), 500, true, None)).await;
        assert_eq!(w.l.store.get_state(key::MEETING_END), "");

        // a meeting call keeps the name the worker gave it
        let lobby = json!({ "phase": "lobby", "count": 2, "waiting": 1, "people": [{ "name": "Person Example", "muted": false, "lobby": false }] });
        j.say(call_message(CHAT, 600, false, Some(lobby.clone()))).await;
        assert_eq!(row_of(w, key::CALL)["caller"], CHAT);
        assert_eq!(row_of(w, key::IN_CALL)["meeting"], lobby);
        assert_eq!(w.l.store.get_state(key::MEETING_END), "");

        // the end: one row, the words of the contract, and the display rows without names
        let ended = json!({ "phase": "ended", "end": "denied", "count": 0, "waiting": 0, "people": [] });
        j.say(call_message(CHAT, 600, true, Some(ended.clone()))).await;
        let end = row_of(w, key::MEETING_END);
        assert_eq!((end["since"].clone(), end["caller"].clone(), end["end"].clone()), (json!(600), json!(CHAT), json!("denied")));
        let mut keys: Vec<&str> = end.as_object().expect("row").keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["caller", "end", "seen", "since"]);
        for k in [key::CALL, key::IN_CALL] {
            assert_eq!(row_of(w, k)["meeting"], ended, "{k}");
            assert!(!w.l.store.get_state(k).contains("Person Example"), "{k}");
        }
        // a later message of the same call writes no second row
        w.l.store.set_state(key::MEETING_END, "sentinel");
        j.say(call_message(CHAT, 600, true, Some(ended.clone()))).await;
        assert_eq!(w.l.store.get_state(key::MEETING_END), "sentinel");
        // a word that is not of the contract writes none, and another call writes its own
        w.l.store.set_state(key::MEETING_END, "");
        j.say(call_message(CHAT, 700, true, Some(json!({ "phase": "ended", "end": "bogus", "count": 0, "waiting": 0, "people": [] })))).await;
        assert_eq!(w.l.store.get_state(key::MEETING_END), "");
        j.say(call_message(CHAT, 800, true, Some(json!({ "phase": "ended", "end": "left", "count": 0, "waiting": 0, "people": [] })))).await;
        assert_eq!((row_of(w, key::MEETING_END)["since"].clone(), row_of(w, key::MEETING_END)["end"].clone()), (json!(800), json!("left")));
        // a worker that exits leaves rows without a meeting object
        j.h.exit(Some(0), None);
        settle().await;
        for k in [key::CALL, key::IN_CALL] {
            assert!(row_of(w, k).get("meeting").is_none(), "{k}");
        }
    });
}

#[test]
fn the_thread_properties_of_a_conversation_merge_both_places_and_nothing_else() {
    let body = json!({
        "id": THREAD,
        "members": [{ "mri": "8:orgid:someone" }],
        "version": 5,
        "properties": { "a": 1, "b": 2, "meeting": { "x": 1 } },
        "threadProperties": { "b": 3, "c": 4 }
    });
    assert_eq!(merge_thread_properties(&body), json!({ "a": 1, "b": 3, "c": 4, "meeting": { "x": 1 } }));
    assert_eq!(merge_thread_properties(&json!({ "properties": "text", "threadProperties": { "c": 1 } })), json!({ "c": 1 }));
    assert_eq!(merge_thread_properties(&json!({ "properties": { "a": 1 } })), json!({ "a": 1 }));
    assert_eq!(merge_thread_properties(&json!({ "id": THREAD })), json!({}));
    assert_eq!(merge_thread_properties(&json!("text")), json!({}));
    assert_eq!(merge_thread_properties(&Value::Null), json!({}));
}

#[test]
fn the_join_capability_row_requires_a_current_capable_bound_child() {
    run(async {
        let ready = crate::calling::serve::ready_message();
        assert_eq!(ready, json!({ "stage": "worker-ready", "caps": ["join"] }));
        let row = |j: &Join| j.w.l.store.get_state(key::CALL_JOIN);
        let audio = |j: &Join| j.w.l.store.get_state(key::CALL_AUDIO);

        // a stale persisted "1" is replaced when the child starts, and nothing is advertised before it is ready
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        w.l.store.set_state(key::CALL_JOIN, "1");
        let mut j = rig(w, Start::Valid, None).await;
        assert_eq!((row(&j), audio(&j) == "1"), ("0".to_string(), false));
        assert!(j.calls.join_binding().is_none());
        j.say(ready.clone()).await;
        assert_eq!((row(&j), audio(&j)), ("1".to_string(), "1".to_string()));
        assert!(j.calls.join_binding().is_some());

        // the owner or the epoch of the slot row replaced after readiness
        for (change, restore) in [
            ("UPDATE teams_accounts SET owner_id = 'moved'".to_string(), format!("UPDATE teams_accounts SET owner_id = '{OWNER}'")),
            (format!("UPDATE teams_accounts SET added = {}", EPOCH + 1), format!("UPDATE teams_accounts SET added = {EPOCH}")),
        ] {
            let held = put(1, LINK);
            app_sql(&j.w, &change);
            j.calls.refresh_join();
            assert_eq!(row(&j), "0", "{change}");
            assert!(hold::take_input(SLOT, &held).is_none(), "{change}: the held work went with the binding");
            assert_eq!(audio(&j), "1", "call_audio follows the ordinary path");
            app_sql(&j.w, &restore);
            j.calls.refresh_join();
            assert_eq!(row(&j), "1", "{change}: the same child, the same binding");
        }
        // the sign-in invalidated after readiness
        capture_to(&j.w.l, "capture-2");
        j.calls.refresh_join();
        assert_eq!(row(&j), "0");
        capture_to(&j.w.l, "capture-1");
        j.calls.refresh_join();
        assert_eq!(row(&j), "1");

        // an old child's delayed readiness and exit never touch the row of the newly validated child
        let old = j.h.clone();
        rerun(&mut j).await;
        assert_eq!(row(&j), "1", "the newly validated child");
        old.say.send(ready.clone()).expect("say");
        old.exit(Some(0), None);
        settle().await;
        assert_eq!(row(&j), "1");
        assert!(j.calls.join_binding().is_some());

        // stop and exit of the current child
        j.calls.stop();
        assert_eq!((row(&j), audio(&j)), ("0".to_string(), "0".to_string()));
        let w = World::new(&[("NATIVE_CALLS", "1")]);
        let j = rig(w, Start::Valid, capable()).await;
        assert_eq!(row(&j), "1");
        j.h.exit(Some(0), None);
        settle().await;
        assert_eq!((row(&j), audio(&j)), ("0".to_string(), "0".to_string()));

        // a readiness without Join, a Node worker, a broker-backed one, a child without a stamp: call_audio is set and Join is not
        let plain = || World::new(&[("NATIVE_CALLS", "1")]);
        for (case, w, m, start) in [
            ("no caps", plain(), json!({ "stage": "worker-ready" }), Start::Valid),
            ("empty caps", plain(), json!({ "stage": "worker-ready", "caps": [] }), Start::Valid),
            ("other caps", plain(), json!({ "stage": "worker-ready", "caps": ["other"] }), Start::Valid),
            ("node worker", World::new(&[("NATIVE_CALLS", "1"), ("CALLING_HOST", "/opt/calling-host.mjs")]), json!({ "stage": "worker-ready" }), Start::Valid),
            ("broker worker", broker_world(), ready.clone(), Start::Valid),
            ("refused at start", plain(), ready.clone(), Start::Refused),
            ("moved across authz", plain(), ready.clone(), Start::Moved),
        ] {
            let j = rig(w, start, Some(m)).await;
            assert_eq!((row(&j), audio(&j)), ("0".to_string(), "1".to_string()), "{case}");
            j.calls.refresh_join();
            assert_eq!(row(&j), "0", "{case}");
        }
    });
}

#[test]
fn a_tap_with_the_handle_of_the_previous_poll_joins_after_an_unchanged_refresh_and_is_refused_after_a_real_change() {
    run(async {
        let mut j = joinable().await;
        let first = meeting_obs(&j.w).await;
        assert_eq!(first.len(), 16);
        assert_eq!(meeting_obs(&j.w).await, first, "an unchanged refresh keeps the handle");
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&first)).await, done());
        assert_eq!(joins(&j.h).len(), 1);

        // the list now maps the name to another thread: the next read replaces the handle, and the old one is gone
        j.threads.borrow_mut().insert(OTHER_THREAD.into(), (200, live_thread()));
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), OTHER_THREAD.into());
        let second = meeting_obs(&j.w).await;
        assert_eq!(second.len(), 16);
        assert_ne!(second, first);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&first)).await, failed("expired"));
        assert_eq!(joins(&j.h).len(), 1);

        // the slot is stopped: a read gives no handle and the earlier one is refused
        j.w.l.list.borrow_mut().ids.insert(CHAT.into(), THREAD.into());
        let third = meeting_obs(&j.w).await;
        let reads = thread_reads(&j.w);
        hold::revoke_slot(SLOT);
        assert_eq!(meeting_obs(&j.w).await, "");
        assert_eq!(thread_reads(&j.w), reads, "no thread is read for a stopped slot");
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&third)).await, failed("expired"));
        assert_eq!(joins(&j.h).len(), 1);
        // run again: a new handle joins
        rerun(&mut j).await;
        let fresh = meeting_obs(&j.w).await;
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&third)).await, failed("expired"));
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&fresh)).await, done());
        assert_eq!(joins(&j.h).len(), 1);

        // the observation goes while the tap reads its thread: the check after the read refuses
        let armed = Rc::new(Cell::new(true));
        let a = armed.clone();
        j.w.on(move |s| {
            if a.get() && s.url.contains("view=msnp24Equivalent") && !s.url.contains("/messages") {
                hold::forget_observation(SLOT, CHAT);
            }
            None
        });
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&fresh)).await, failed("expired"));
        armed.set(false);
        assert_eq!(joins(&j.h).len(), 1);

        // handles minted under a capable child, then the child goes away: expired, never unsupported, nothing sent
        let again = meeting_obs(&j.w).await;
        let input = put(1, LINK);
        j.h.exit(Some(0), None);
        settle().await;
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&again)).await, failed("expired"));
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, failed("expired"));
        assert_eq!(joins(&j.h).len(), 1);
    });
}

#[test]
fn a_changed_or_unavailable_sign_in_cannot_dispatch_either_join() {
    run(async {
        let mut j = joinable().await;
        let l = j.w.l.clone();

        // a roll of the refresh token and a renewal of the same session keep the capture: both joins reach the worker
        StoredToken { refresh_token: "rolled".into(), ..StoredToken::load(&l.config.light_token_file).expect("token") }.save(&l.config.light_token_file).expect("token");
        l.store.set_state(key::LIGHT_TOKEN, r#"{"at":1,"expiresOn":9999999000,"refused":false,"session":true}"#);
        let obs = meeting_obs(&j.w).await;
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, done());
        let input = put(1, LINK);
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, done());
        assert_eq!(joins(&j.h).len(), 2);

        // the capture id flips during the thread read: the chat join is refused while the work is still held
        let flip = Rc::new(Cell::new(false));
        let (l2, f2) = (l.clone(), flip.clone());
        j.w.on(move |s| {
            if f2.get() && s.url.contains("view=msnp24Equivalent") && !s.url.contains("/messages") {
                capture_to(&l2, "capture-2");
            }
            None
        });
        let obs = meeting_obs(&j.w).await;
        let input = put(2, LINK);
        flip.set(true);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&obs)).await, failed("rebound"));
        flip.set(false);
        assert_eq!(l.store.get_state(key::CALL_JOIN), "0");
        assert!(hold::observation(SLOT, &obs).is_none());
        assert!(hold::take_input(SLOT, &input).is_none());
        assert_eq!(hold::count(), 0);
        assert_eq!(joins(&j.h).len(), 2, "nothing was sent");

        // the same capture comes back: the child still matches it
        capture_to(&l, "capture-1");
        j.calls.refresh_join();
        assert_eq!(l.store.get_state(key::CALL_JOIN), "1");

        // the capture id flips after a put: the link is consumed and nothing is sent
        let input = put(3, LINK);
        capture_to(&l, "capture-2");
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&input)).await, failed("rebound"));
        assert!(hold::take_input(SLOT, &input).is_none());
        assert_eq!(l.store.get_state(key::CALL_JOIN), "0");
        assert_eq!(joins(&j.h).len(), 2);

        // a missing sample at dispatch refuses even while the projection still says "1"
        capture_to(&l, "capture-1");
        j.calls.refresh_join();
        let stamp = hold::sign_in(SLOT).expect("bound");
        assert_eq!(l.store.get_state(key::CALL_JOIN), "1");
        capture_to(&l, "capture-2");
        assert_eq!(l.store.get_state(key::CALL_JOIN), "1", "the projection has not seen the change");
        assert_eq!(j.calls.join_with_binding(&stamp, Map::new()).await, Err(JoinDispatchError::Rebound));
        assert_eq!(l.store.get_state(key::CALL_JOIN), "0");
        assert_eq!(joins(&j.h).len(), 2);

        // a worker restart and a normal revocation make the old handles expired, and a valid new run can mint new ones
        capture_to(&l, "capture-1");
        j.calls.refresh_join();
        let old_stamp = hold::sign_in(SLOT).expect("bound");
        let old_obs = meeting_obs(&j.w).await;
        let old_input = put(4, LINK);
        rerun(&mut j).await;
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&old_obs)).await, failed("expired"));
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&old_input)).await, failed("expired"));
        assert_eq!(joins(&j.h).len(), 0, "the new child got nothing");
        // the stamp of the earlier run is not the new child's, whatever the sample says
        assert_eq!(j.calls.join_with_binding(&old_stamp, Map::new()).await, Err(JoinDispatchError::Rebound));
        assert_eq!(joins(&j.h).len(), 0);
        let new_obs = meeting_obs(&j.w).await;
        assert_ne!(new_obs, old_obs);
        let new_input = put(5, LINK);
        assert_eq!(run_command(&j.w, "join", CHAT, join_args(&new_obs)).await, done());
        assert_eq!(run_command(&j.w, "joinlink", "", link_args(&new_input)).await, done());
        assert_eq!(joins(&j.h).len(), 2);
    });
}

/// A case of `roster.json` by the part of its id before the first hyphen.
fn roster_case(id: &str) -> Value {
    let file: Value = serde_json::from_str(include_str!("../../calling/meeting/roster.json")).expect("roster.json");
    file["cases"].as_array().expect("cases").iter().find(|c| c["id"].as_str().unwrap_or("").split('-').next() == Some(id)).expect("the case").clone()
}

fn roster_step(case: &Value, n: u64) -> Value {
    case["steps"].as_array().expect("steps").iter().find(|s| s["n"] == n).expect("the step").clone()
}

/// Where in the state rows and the command rows any of the texts is, read through a second connection.
fn found_in_rows(w: &World, needles: &[&str]) -> Vec<String> {
    let c = rusqlite::Connection::open(&w.l.config.db_path).expect("db");
    let mut rows: Vec<String> = vec![];
    for (what, sql) in [("state", "SELECT k || '=' || COALESCE(v, '') FROM state"), ("commands", "SELECT COALESCE(type, '') || COALESCE(arg1, '') || COALESCE(arg2, '') || COALESCE(key, '') || COALESCE(status, '') FROM commands")] {
        let mut st = c.prepare(sql).expect("prepare");
        rows.extend(st.query_map([], |r| r.get::<_, String>(0)).expect("rows").map(|r| format!("{what}: {}", r.expect("row"))));
    }
    rows.into_iter().filter(|r| needles.iter().any(|n| r.contains(n))).collect()
}

#[test]
fn both_routes_go_from_the_command_row_to_the_entries_the_app_reads() {
    run(async {
        crate::push::notify::tap();
        // the messages of the worker are the data of S1 (lobby) and S5 (denied), by key
        let s1 = roster_case("S1");
        let lobby_step = roster_step(&s1, 1);
        assert_eq!(lobby_step["expect"]["session"]["phase"], "lobby");
        let lobby = lobby_step["expect"]["ui"]["meeting"].clone();
        let s5 = roster_case("S5");
        let end_step = roster_step(&s5, 3);
        let denied = end_step["expect"]["session_view"].clone();
        assert_eq!(end_step["expect"]["phone_event"]["end"], "denied");
        assert_eq!(denied["end"], "denied");
        // an admitted client: the roster of S1 step 5, then the removal of S4 step 3
        let inside = roster_step(&s1, 5)["expect"]["ui"]["meeting"].clone();
        assert_eq!(inside["phase"], "in");
        let removal = roster_step(&roster_case("S4"), 3);
        let removed = removal["expect"]["session_view"].clone();
        assert_eq!(removal["expect"]["phone_event"]["end"], "removed");
        assert_eq!(removed["end"], "removed");
        let needles = [LINK, LINK_CODE, LINK_PASS, THREAD_CODE, THREAD_PASS];
        // the lines of the rig's setup, kept for the first scan of the route while the control block reads the tap on its own
        let carried = RefCell::new(Vec::<String>::new());
        let scan = |w: &World, what: &str| {
            assert_eq!(found_in_rows(w, &needles), Vec::<String>::new(), "{what}: a state or command row");
            assert_eq!(found_in(w, &needles), Vec::<String>::new(), "{what}: the database file or its WAL");
            let mut lines = std::mem::take(&mut *carried.borrow_mut());
            lines.extend(crate::push::notify::tapped());
            assert!(!lines.iter().any(|l| needles.iter().any(|n| l.contains(n))), "{what}: a log line {lines:?}");
            crate::push::notify::tap();
        };
        // the message of the worker: not answered in the lobby or after a denial, seen when it is sent
        let message = |caller: &str, since: i64, ended: bool, meeting: &Value| {
            let mut m = call_message(caller, since, ended, Some(meeting.clone()));
            m["call"]["answered"] = json!(false);
            m["call"]["seen"] = json!(now_ms());
            m
        };
        for (route, caller) in [("chat", CHAT), ("link", "Teams meeting"), ("admitted", CHAT)] {
            let chat = route != "link";
            let j = joinable().await;
            // the scan finds a marker of its own in the rows, the file and the log, before it is trusted to find none
            *carried.borrow_mut() = crate::push::notify::tapped();
            crate::push::notify::tap();
            j.w.l.store.set_state("control", CONTROL);
            assert!(!found_in_rows(&j.w, &[CONTROL]).is_empty(), "{route}: the row scan sees a marker");
            assert!(!found_in(&j.w, &[CONTROL]).is_empty(), "{route}: the file scan sees a marker");
            crate::push::notify::info("test", CONTROL, &[]);
            assert!(crate::push::notify::tapped().iter().any(|l| l.contains(CONTROL)), "{route}: the log tap sees a marker");
            j.w.l.store.set_state("control", "");
            crate::push::notify::tap();
            // Join is advertised only through the ready message of the real worker
            assert_eq!(j.w.l.store.get_state(key::CALL_JOIN), "1", "{route}: join advertised by the ready message");
            scan(&j.w, route);
            let sent = if chat {
                let obs = meeting_obs(&j.w).await;
                run_command(&j.w, "join", CHAT, join_args(&obs)).await
            } else {
                let input = put(1, LINK);
                run_command(&j.w, "joinlink", "", link_args(&input)).await
            };
            assert_eq!(sent, done(), "{route}: the command ends done");
            // the chat reads its thread at the observation and again at the tap, the link never reads one
            assert_eq!(thread_reads(&j.w), if chat { 2 } else { 0 }, "{route}: thread reads");
            let sent_ops = joins(&j.h);
            assert_eq!(sent_ops.len(), 1, "{route}: the worker got one join");
            let op = &sent_ops[0];
            assert_eq!(op["via"], if chat { "chat" } else { "link" }, "{route}: via of the join op");
            assert_eq!(op.get("name").cloned(), chat.then(|| json!(CHAT)), "{route}: name of the join op");
            assert_eq!(op.get("expect").cloned(), chat.then(|| json!(THREAD)), "{route}: expect of the join op");
            scan(&j.w, &format!("{route}: after the command"));

            let reader = crate::slotdb::SlotReader::open(&j.w.l.config.db_path).expect("the slot database the host writes");
            let entry = || reader.in_call().and_then(|c| crate::state::call_entry(SLOT, &c, now_ms() as f64)).map(|e| e.to_string());
            let ended = || reader.meeting_end().and_then(|n| crate::state::ended_entry(SLOT, &n, now_ms() as f64)).map(|e| e.to_string());
            assert_eq!(entry(), None, "{route}: no call before the worker says so");

            let since = now_ms() - 1000;
            j.say(message(caller, since, false, &lobby)).await;
            let people = r#"[{"name":"Hana Example","muted":false,"lobby":false}]"#;
            assert_eq!(
                entry(),
                Some(format!(r#"{{"acc":{SLOT},"caller":"{caller}","since":{since},"muted":true,"active":true,"meeting":{{"phase":"lobby","count":1,"waiting":1,"people":{people}}}}}"#)),
                "{route}: the card of the lobby"
            );
            assert_eq!(ended(), None, "{route}: no end yet");
            assert!(reader.call_log().is_empty(), "{route}: no call in the log before it ends");
            scan(&j.w, &format!("{route}: in the lobby"));

            // the worker says what the client is to the meeting: let in (the card follows), then removed; else denied in the lobby
            let (view, word) = if route == "admitted" { (&removed, "removed") } else { (&denied, "denied") };
            let said = |ended: bool, view: &Value| {
                let mut m = message(caller, since, ended, view);
                if route == "admitted" {
                    m["call"]["answered"] = json!(true);
                }
                m
            };
            if route == "admitted" {
                j.say(said(false, &inside)).await;
                assert_eq!(
                    entry(),
                    Some(format!(r#"{{"acc":{SLOT},"caller":"{caller}","since":{since},"muted":true,"active":true,"meeting":{{"phase":"in","count":2,"waiting":0,"people":{people}}}}}"#)),
                    "{route}: the card of the meeting once let in"
                );
                assert_eq!(ended(), None, "{route}: no end while in the meeting");
                scan(&j.w, &format!("{route}: in the meeting"));
            }
            j.say(said(true, view)).await;
            assert_eq!(entry(), None, "{route}: a call that ended has no entry");
            assert_eq!(ended(), Some(format!(r#"{{"acc":{SLOT},"caller":"{caller}","since":{since},"end":"{word}"}}"#)), "{route}: the end");
            let log: Vec<Value> = reader.call_log().into_iter().map(Value::Object).collect();
            if route == "admitted" {
                assert_eq!(log.len(), 1, "{route}: one call in the log");
                assert_eq!((&log[0]["caller"], &log[0]["since"]), (&json!(caller), &json!(since)), "{route}: the call in the log");
                assert!(log[0]["seconds"].as_i64().is_some_and(|s| s >= 1), "{route}: an answered call has its length in the log: {:?}", log[0]);
            } else {
                assert_eq!(log, [json!({ "caller": caller, "since": since, "seconds": 0 })], "{route}: one call in the log, never answered");
            }
            scan(&j.w, &format!("{route}: after the end"));
        }
    });
}

#[test]
fn a_download_goes_range_by_range_and_asks_for_a_new_address_when_one_runs_out() {
    run(async {
        let w = World::new(&[]);
        file_behind_a_link(&w, "0123456789", 1);
        let pace = crate::agent::files::drive::Pace { chunk: 4, backoff: vec![] };
        let seen = RefCell::new(vec![]);
        let file = crate::agent::files::download::fetch(&w.l, SHARED_LINK, "report.pdf", &pace, |p| seen.borrow_mut().push(p)).await.expect("fetched");
        assert_eq!(*seen.borrow(), [40, 80, 100]);
        assert_eq!(std::fs::read(w.l.config.files_dir.join(&file)).expect("file"), b"0123456789");
        let ranges: Vec<String> =
            w.requests("download.aspx").iter().map(|s| format!("{} {}", &s.url[s.url.len() - 1..], s.header("Range").unwrap_or(""))).collect();
        assert_eq!(ranges, ["1 bytes=0-3", "1 bytes=4-7", "2 bytes=4-7", "2 bytes=8-9"]);
    });
}

#[test]
fn a_download_that_fails_gives_its_reason_and_leaves_no_file() {
    run(async {
        let w = World::new(&[]);
        w.on(|s| s.url.ends_with("/driveItem").then(|| response(404, &[], "{}")));
        let gone = w.l.store.enqueue("download", SHARED_LINK, r#"{"name":"report.pdf"}"#);
        w.drain().await;
        assert_eq!(w.l.store.command_status(gone).as_deref(), Some("failed"));
        assert_eq!(w.l.store.get_state(&crate::state::cmd_result_key(gone)), json!({ "error": crate::agent::files::download::GONE }).to_string());

        file_behind_a_link(&w, "0123456789", 9);
        let pace = crate::agent::files::drive::Pace { chunk: 4, backoff: vec![] };
        let cut = crate::agent::files::download::fetch(&w.l, SHARED_LINK, "report.pdf", &pace, |_| {}).await;
        assert_eq!(cut, Err(crate::agent::files::download::DENIED));
        assert!(downloaded_files(&w).is_empty(), "no part file stays");

        let elsewhere = crate::agent::files::download::fetch(&w.l, "https://example.test/a.pdf", "a.pdf", &pace, |_| {}).await;
        assert_eq!(elsewhere, Err(crate::agent::files::download::LINK));
    });
}

#[test]
fn a_download_waits_for_the_one_running_and_does_not_expire_while_it_waits() {
    run(async {
        let w = World::new(&[]);
        file_behind_a_link(&w, "0123456789", 0);
        let first = w.l.store.enqueue("download", SHARED_LINK, r#"{"name":"report.pdf"}"#);
        let second = w.l.store.enqueue("download", SHARED_LINK, r#"{"name":"report.pdf"}"#);
        w.commands().await;
        assert_eq!(w.l.store.command_status(second).as_deref(), Some("pending"));
        assert!(w.l.held.borrow().contains(&second));
        w.drain().await;
        for id in [first, second] {
            assert_eq!(w.l.store.command_status(id).as_deref(), Some("done"));
        }
        assert!(w.l.held.borrow().is_empty());

        let old = now_s() - crate::agent::commands::COMMAND_MAX_AGE - 1;
        let held = w.l.store.enqueue_at(old, "sendfile", "Anna", "{}");
        let late = w.l.store.enqueue_at(old, "sendfile", "Anna", "{}");
        let expired = w.l.store.expire_pending_commands(crate::agent::commands::COMMAND_MAX_AGE, &[held].into());
        assert_eq!(expired.iter().map(|c| c.id).collect::<Vec<_>>(), [late]);
        assert_eq!(w.l.store.command_status(held).as_deref(), Some("pending"));
    });
}
