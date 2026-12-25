//! The browser agent in a real Chrome (CDP_CHROME), its pages served by the test on their real addresses: the sign-in
//! of a light account (test/agent/fresh-sign-in.test.ts, the capture of jobs/light-token.ts), the one press of Sign in
//! (sign-in-job.test.ts), the monitored-access notice of the proxy (page-mcas.test.ts).

use super::*;
use crate::agent::browser::testing::{chrome, open, route};
use crate::agent::config::{Env, load};
use crate::agent::mcas::mcas_session_file;
use crate::agent::session::{MicrosoftSession, TEAMS_WEB_CLIENT, session_file};
use crate::agent::store::{CaptureId, CaptureState, ChatEntry};
use crate::agent::testing::{Net, run, temp_dir};
use crate::agent::token::StoredToken;
use crate::state::key;
use futures_util::future::LocalBoxFuture;
use serde_json::json;

const EMAIL: &str = "test.user@contoso.example";

#[derive(Default)]
struct FakeNotify {
    log: RefCell<Vec<(String, String)>>,
}

impl Notify for FakeNotify {
    fn message<'a>(&'a self, title: &'a str, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, ()> {
        self.log.borrow_mut().push(("message".into(), title.into()));
        Box::pin(async {})
    }
    fn alert<'a>(&'a self, title: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("alert".into(), title.into()));
        Box::pin(async { 1 })
    }
    fn notice<'a>(&'a self, title: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("notice".into(), title.into()));
        Box::pin(async { 1 })
    }
    fn call<'a>(&'a self, caller: &'a str, _: &'a str, _: i64, _: i64, _: bool) -> LocalBoxFuture<'a, usize> {
        self.log.borrow_mut().push(("call".into(), caller.into()));
        Box::pin(async { 1 })
    }
    fn device_count(&self) -> usize {
        1
    }
}

/// An agent of slot 7 in a folder of its own, signed in as EMAIL, driving `page`.
fn agent(page: Rc<Page>) -> Rc<Agent> {
    let a = agent_without_page(crate::agent::http::slot_http());
    a.set_tp(Rc::new(TeamsPage::new(page, a.store.clone())));
    a
}

/// The same agent with no page, going out on `http`.
fn agent_without_page(http: crate::agent::http::Http) -> Rc<Agent> {
    let dir = temp_dir();
    let mut env: Env = [("ACCOUNT", "7"), ("DOMAIN", "relay.example")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    env.insert("DB_PATH".into(), dir.join("messages.db").display().to_string());
    env.insert("APP_DB".into(), dir.join("app.db").display().to_string());
    let config = load(&env).expect("config");
    let store = Rc::new(Store::open(&config.db_path).expect("store"));
    store.set_state(key::ME, &json!({ "name": "Test User", "email": EMAIL, "tenant": "Contoso", "av": "", "logo": "" }).to_string());
    let notifier: Rc<dyn Notify> = Rc::new(FakeNotify::default());
    Agent::new(Parts { config, store, notifier, http, checked_only: Box::new(|| false), light_mode: Box::new(|| true) })
}

/// A refresh token of Teams web in the MSAL cache of the page (localStorage).
async fn seed_refresh_token(page: &Page, secret: &str, expires_on: i64) {
    let entry = json!({ "secret": secret, "clientId": TEAMS_WEB_CLIENT, "homeAccountId": "user.tenant", "expiresOn": expires_on }).to_string();
    let js = format!(
        "localStorage.setItem({}, {}); true",
        crate::js::stringify(&json!(format!("user.tenant-login.windows.net-refreshtoken-{TEAMS_WEB_CLIENT}----"))),
        crate::js::stringify(&json!(entry))
    );
    page.eval_js(&js).await.expect("seed");
}

fn stored(secret: &str, expires_on: i64) -> StoredToken {
    StoredToken { refresh_token: secret.into(), client_id: TEAMS_WEB_CLIENT.into(), tenant_id: "tenant".into(), region: "emea".into(), expires_on, capture_id: None }
}

fn state(a: &Agent, k: &str) -> Value {
    serde_json::from_str(&a.store.get_state(k)).unwrap_or(Value::Null)
}

#[test]
fn every_page_script_is_a_function() {
    assert_eq!(check_scripts(), 49);
}

#[test]
fn the_monitored_access_notice_lives_only_on_the_plain_gateway_address() {
    assert!(signin::notice_url("https://tenant.access.mcas.ms/aad_login"));
    for url in [
        "http://tenant.access.mcas.ms/aad_login",
        "https://user@tenant.access.mcas.ms/aad_login",
        "https://tenant.access.mcas.ms.evil.test/aad_login",
        "https://tenant.access.mcas.ms:444/aad_login",
        "https://tenant.access.mcas.ms/other",
    ] {
        assert!(!signin::notice_url(url), "{url}");
    }
}

#[test]
fn a_light_accounts_browser_is_sent_to_a_new_microsoft_sign_in_once_in_a_while() {
    run(async {
        let Some(c) = chrome().await else {
            eprintln!("CDP_CHROME not set: the browser test is skipped");
            return;
        };
        route(&c.page, |_| "<html><body>Teams</body></html>".into()).await;
        open(&c.page, "https://teams.cloud.microsoft/").await;
        seed_refresh_token(&c.page, "old-rt", 0).await;
        let now = now_s();
        let a = agent(c.page.clone());
        a.store.set_state(key::LIGHT_TOKEN, &json!({ "at": now - 90_000, "expiresOn": now - 3600, "refused": true }).to_string());
        stored("old-rt", now - 3600).save(&a.config.light_token_file).expect("token");
        assert!(signin::fresh_sign_in(&a).await);
        c.page
            .wait_for_js("location.search === '?loginHint=test.user%40contoso.example' && document.readyState === 'complete'", 5000)
            .await
            .expect("sent to the sign-in");
        assert_eq!(c.page.eval_js("localStorage.length").await.expect("storage"), json!(0), "the data of Teams cleared");
        assert!(a.store.get_state("fresh_sign_in").parse::<i64>().expect("when") >= now);
        assert!(!signin::fresh_sign_in(&a).await, "once in a while only");

        // a sign-in just done: Teams holds a new refresh token, the light-token job takes it
        seed_refresh_token(&c.page, "new-rt", 0).await;
        let b = agent(c.page.clone());
        b.store.set_state(key::LIGHT_TOKEN, &json!({ "at": now - 90_000, "expiresOn": now - 3600, "refused": true }).to_string());
        stored("old-rt", now - 3600).save(&b.config.light_token_file).expect("token");
        assert!(!signin::fresh_sign_in(&b).await);
        assert_eq!(b.store.get_state("fresh_sign_in"), "");

        // the sign-in holds, or a captured Microsoft session renews it over HTTP
        b.store.set_state(key::LIGHT_TOKEN, &json!({ "at": now - 60, "expiresOn": now + 80_000, "refused": false }).to_string());
        assert!(!signin::fresh_sign_in(&b).await);
        b.store.set_state(key::LIGHT_TOKEN, &json!({ "at": now - 86_400, "expiresOn": 1, "refused": false, "session": true }).to_string());
        assert!(!signin::fresh_sign_in(&b).await);
        assert_eq!(b.store.get_state("fresh_sign_in"), "");
    });
}

#[test]
fn the_sign_in_of_the_page_goes_to_the_light_host_with_its_microsoft_session() {
    run(async {
        let Some(c) = chrome().await else {
            eprintln!("CDP_CHROME not set: the browser test is skipped");
            return;
        };
        route(&c.page, |_| "<html><body>Teams</body></html>".into()).await;
        open(&c.page, "https://teams.cloud.microsoft/").await;
        seed_refresh_token(&c.page, "new-rt", 0).await;
        let now = now_s();
        let cookie = json!({ "name": "ESTSAUTHPERSISTENT", "value": "ests", "domain": ".login.microsoftonline.com", "path": "/", "secure": true, "httpOnly": true, "expires": now + 86_400 });
        c.browser.set_cookies(vec![cookie]).await.expect("cookie");
        let a = agent(c.page.clone());
        let file = a.config.light_token_file.clone();
        assert!(signin::capture_light_token(&a).await);
        let token = StoredToken::load(&file).expect("token saved");
        assert_eq!(
            (token.refresh_token.as_str(), token.client_id.as_str(), token.tenant_id.as_str(), token.region.as_str()),
            ("new-rt", TEAMS_WEB_CLIENT, "tenant", "emea")
        );
        assert!((token.expires_on - (now + 20 * 3600)).abs() < 5, "assumed 20 h without an expiry: {}", token.expires_on);
        let session = MicrosoftSession::load(&session_file(&file)).expect("session saved");
        assert_eq!((session.login_hint.as_str(), session.user_agent.as_str(), session.cookies.len()), (EMAIL, "TeamsRelayTest/1.0", 1));
        let row = state(&a, key::LIGHT_TOKEN);
        assert_eq!(row["refused"], json!(false));
        assert_eq!(row["session"], json!(true));
        assert_eq!(row["expiresOn"], json!(token.expires_on));
        assert!(row.get("browser").is_none() && row.get("mcas").is_none(), "{row}");
        assert!((row["at"].as_i64().expect("at") - now).abs() < 5);
        assert!(!signin::capture_light_token(&a).await, "the same sign-in is captured once");

        // a browser renewal about to end is not taken from a page that was not sent to a new sign-in
        let b = agent(c.page.clone());
        b.store.set_state(key::LIGHT_TOKEN, &json!({ "at": now - 80_000, "expiresOn": now + 30, "refused": false, "browser": true }).to_string());
        assert!(!signin::capture_light_token(&b).await);
        assert!(StoredToken::load(&b.config.light_token_file).is_none());
    });
}

/// The page of the sign-in fixture `template` shown, every click recorded in window.clicks by the text clicked.
fn microsoft_page(template: &str) -> String {
    let html =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test/agent/fixtures/sign-in-microsoft.html")).expect("fixture");
    format!(
        "{html}<body><script>document.body.append(document.getElementById('{template}').content.cloneNode(true)); window.clicks = []; addEventListener('click', (e) => clicks.push(e.target.closest('[role=button],button,input')?.innerText?.trim() || e.target.value || ''), true);</script></body>"
    )
}

#[test]
fn one_press_of_sign_in_in_teams_then_on_microsofts_page() {
    run(async {
        let Some(c) = chrome().await else {
            eprintln!("CDP_CHROME not set: the browser test is skipped");
            return;
        };
        let teams =
            std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test/agent/fixtures/sign-in-teams.html")).expect("fixture");
        let served = Rc::new(RefCell::new(teams));
        let s = served.clone();
        route(&c.page, move |_| {
            format!("{}<script>window.clicks = []; addEventListener('click', (e) => clicks.push(e.target.innerText.trim()), true);</script>", s.borrow())
        })
        .await;
        open(&c.page, "https://teams.cloud.microsoft/v2/").await;
        let a = agent(c.page.clone());
        let clicks = |p: Rc<Page>| async move { p.eval_js("clicks").await.expect("clicks") };
        let now = now_s();
        a.store.set_state(key::LOGIN_WATCH, &json!({ "since": now - 5, "alerted": false }).to_string());
        signin::try_sign_in(&a).await;
        assert_eq!(a.store.get_state("sign_in_try"), "", "nothing in the first 15 s");
        a.store.set_state(key::LOGIN_WATCH, &json!({ "since": now - 20, "alerted": false }).to_string());
        signin::try_sign_in(&a).await;
        assert_eq!(clicks(c.page.clone()).await, json!(["Sign in"]));
        let t = state(&a, "sign_in_try");
        assert_eq!((t["pressed"].clone(), t["microsoft"].clone()), (json!(["teams"]), json!(false)));
        signin::try_sign_in(&a).await;
        assert_eq!(clicks(c.page.clone()).await, json!(["Sign in"]), "one press per sign-out");

        // Teams' button opened Microsoft's page: this account's tile, at a look after the first
        let login = c.browser.new_page("about:blank").await.expect("tab");
        let shown = Rc::new(RefCell::new(microsoft_page("pick-account")));
        let s = shown.clone();
        route(&login, move |_| s.borrow().clone()).await;
        open(&login, "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=x").await;
        signin::try_sign_in(&a).await;
        assert_eq!(clicks(login.clone()).await, json!([]), "the first look only starts watching the owner");
        signin::try_sign_in(&a).await;
        let pressed = clicks(login.clone()).await;
        assert_eq!(pressed.as_array().map(Vec::len), Some(1));
        assert!(pressed[0].as_str().is_some_and(|t| t.contains(EMAIL)), "{pressed}");
        let t = state(&a, "sign_in_try");
        assert_eq!((t["pressed"].clone(), t["microsoft"].clone()), (json!(["teams", "account"]), json!(true)));
        signin::try_sign_in(&a).await;
        assert_eq!(clicks(login.clone()).await.as_array().map(Vec::len), Some(1), "one press on Microsoft's page");

        // a later sign-out whose Microsoft page asks for a password: nothing pressed, ever
        *served.borrow_mut() = "<html><body>Teams</body></html>".into();
        open(&c.page, "https://teams.cloud.microsoft/v2/").await;
        let b = agent(c.page.clone());
        b.store.set_state(key::LOGIN_WATCH, &json!({ "since": now - 20, "alerted": false }).to_string());
        *shown.borrow_mut() = microsoft_page("password");
        open(&login, "https://login.microsoftonline.com/common/login").await;
        for _ in 0..3 {
            signin::try_sign_in(&b).await;
        }
        assert_eq!(clicks(login.clone()).await, json!([]));
        let t = state(&b, "sign_in_try");
        assert_eq!((t["pressed"].clone(), t["microsoft"].clone()), (json!([]), json!(true)));
    });
}

// page-live-fixtures.test.ts and page-chat-list.test.ts through the Rust page layer: the captured chat list read and
// saved, and the header of a group chat without a name taken for its chat of the list
#[test]
fn the_captured_chat_list_saved_and_the_open_group_chat_recognized() {
    run(async {
        let Some(c) = chrome().await else {
            eprintln!("CDP_CHROME not set: the browser test is skipped");
            return;
        };
        crate::agent::browser::testing::fixture(&c.page, "chat-list.html").await;
        let a = agent(c.page.clone());
        let rows = jobs::read_list(&a).await.expect("list");
        assert_eq!(rows.len(), 40);
        assert_eq!(rows.iter().map(|r| r.entry.name.as_str()).collect::<HashSet<_>>().len(), 40);
        let presences: HashSet<&str> = rows.iter().map(|r| r.entry.presence.as_str()).filter(|p| !p.is_empty()).collect();
        assert_eq!(presences, ["available", "away", "offline", "ooo"].into_iter().collect::<HashSet<&str>>());
        assert!(rows.iter().filter(|r| !r.entry.presence.is_empty()).all(|r| r.entry.kind == "one"));
        assert!(jobs::read_chats(&a, false).await.expect("read"));
        assert_eq!(a.store.chats().len(), 40);
        assert!(a.store.get_state("last_scan_ts").parse::<i64>().is_ok_and(|t| t >= now_s() - 5));

        let person = |n: u32, name: &str| {
            format!(
                r#"<li role="listitem" data-tid="chat-topic-menu-list-item"><span data-tid="participant-8:orgid:{n}"><span id="chat-topic-person-8:orgid:{n}">{name}</span></span><div data-tid="presence"></div></li>"#
            )
        };
        let header = format!(
            r#"<h2 data-tid="chat-title"><div><ul role="list" data-tid="chat-topic-menu">{}{}{}</ul><span>+3</span></div></h2><button data-tid="chat-header-participant-count" aria-label="View and add participants, 6 participants">6</button>"#,
            person(1, "Mohamed, Faraz"),
            person(2, "P, Pravin"),
            person(3, "Renton, John")
        );
        crate::agent::browser::testing::set_content(&c.page, &header).await;
        let mohamed = ChatEntry { name: "Mohamed, Faraz, P, Pravin, +4".into(), ..ChatEntry::default() };
        let one = ChatEntry { name: "Mohamed, Faraz".into(), ..ChatEntry::default() };
        a.store.save_chats(&[mohamed, one], true).expect("chats");
        let tp = a.tp().expect("page");
        assert!(tp.is_open("Mohamed, Faraz, P, Pravin, +4").await.expect("header"));
        assert!(!tp.is_open("Mohamed, Faraz").await.expect("header"));
    });
}

const NORMAL: &str = r#"{"TITLE_ID":"PROXYWEB_MONITORED_ACCESS_MESSAGE","DESCRIPTION_ID":"PROXYWEB_MONITORED_ACCESS_DESCRIPTION","DISPLAY_DISCLAIMER":true,"REDIRECT_TO_SUFFIX_METHOD":"POST"}"#;
const GATEWAY: &str = "https://tenant.access.mcas.ms/aad_login";

fn notice(context: &str, buttons: usize) -> String {
    format!(
        "<script>window.context={context}</script><p>Access is monitored</p><label><input type=\"checkbox\">Don't show this message again for a week</label>{}",
        "<button onclick=\"document.body.dataset.continued='yes'\">Continue</button>".repeat(buttons)
    )
}

#[test]
fn the_monitored_access_notice_continued_once_per_document_never_under_the_owner() {
    run(async {
        let Some(c) = chrome().await else {
            eprintln!("CDP_CHROME not set: the browser test is skipped");
            return;
        };
        let p = c.page.clone();
        let shown = Rc::new(RefCell::new(notice(NORMAL, 1)));
        let s = shown.clone();
        route(&p, move |_| s.borrow().clone()).await;
        let continued = || async { p.eval_js("document.body.dataset.continued || null").await.expect("body") };
        open(&p, GATEWAY).await;
        assert!(!signin::continue_mcas(&p).await, "the first look starts watching the owner");
        assert!(signin::continue_mcas(&p).await);
        assert_eq!(continued().await, json!("yes"));
        assert_eq!(p.eval_js("document.querySelector('input[type=checkbox]').checked").await.expect("box"), json!(true));
        assert!(!signin::continue_mcas(&p).await, "once per document");

        for (url, context) in [
            (GATEWAY, NORMAL.replace("\"POST\"", "\"POST\",\"CUSTOMIZED_BODY\":\"terms\"")),
            ("https://tenant.access.mcas.ms.evil.test/aad_login", NORMAL.to_string()),
        ] {
            *shown.borrow_mut() = notice(&context, 1);
            open(&p, url).await;
            signin::continue_mcas(&p).await;
            assert!(!signin::continue_mcas(&p).await, "{url}");
            assert_eq!(continued().await, Value::Null, "{url}");
        }

        // two Continue: neither pressed
        *shown.borrow_mut() = notice(NORMAL, 2);
        open(&p, GATEWAY).await;
        signin::continue_mcas(&p).await;
        assert!(!signin::continue_mcas(&p).await);
        assert_eq!(continued().await, Value::Null);

        // the owner clicks on the notice: it is theirs
        *shown.borrow_mut() = notice(NORMAL, 1);
        open(&p, GATEWAY).await;
        signin::continue_mcas(&p).await;
        sleep(1100).await;
        p.mouse_click(5.0, 5.0).await.expect("owner click");
        assert!(!signin::continue_mcas(&p).await);
        assert_eq!(continued().await, Value::Null);
    });
}

// The persistence of a capture (decisions 23 and 24 of the meeting join design), driven through the production
// `capture_with` with the page and the browser replaced by synthetic input: no Chrome, no network.

const NOW: i64 = 1_793_700_000;
const EXPIRES: i64 = NOW + 80_000;

type Hook = Box<dyn Fn(&str)>;
/// What a test reads at a write boundary: the stage, the fence, the status, the token and whether the session exists.
type Boundary = (String, Option<CaptureState>, String, Option<StoredToken>, bool);

/// What the page and the browser give the capture; every call and every write boundary recorded.
#[derive(Default)]
struct Fake {
    url: String,
    entries: Vec<signin::MsalEntry>,
    cookies: Vec<Value>,
    mcas: bool,
    mcas_calls: Cell<usize>,
    stages: RefCell<Vec<String>>,
    warned: RefCell<Vec<String>>,
    hook: RefCell<Option<Hook>>,
}

impl signin::CaptureSource for Fake {
    fn url(&self) -> String {
        self.url.clone()
    }

    fn refresh_tokens(&self) -> LocalBoxFuture<'_, Vec<signin::MsalEntry>> {
        Box::pin(async move { self.entries.clone() })
    }

    fn cookies(&self) -> LocalBoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { Ok(self.cookies.clone()) })
    }

    fn user_agent(&self) -> LocalBoxFuture<'_, Result<String, String>> {
        Box::pin(async { Ok("TeamsRelayTest/1.0".to_string()) })
    }

    fn capture_mcas<'a>(&'a self, _: &'a std::path::Path, _: &'a crate::agent::http::Http, _: &'a str, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, bool> {
        self.mcas_calls.set(self.mcas_calls.get() + 1);
        Box::pin(async move { self.mcas })
    }

    fn warn(&self, message: &str) {
        self.warned.borrow_mut().push(message.into());
    }

    fn before(&self, write: &str) {
        self.stages.borrow_mut().push(write.into());
        if let Some(hook) = &*self.hook.borrow() {
            hook(write);
        }
    }
}

fn entry(secret: &str) -> signin::MsalEntry {
    signin::MsalEntry { secret: secret.into(), client_id: TEAMS_WEB_CLIENT.into(), home_account_id: "user.tenant".into(), expires_on: EXPIRES }
}

fn ests(value: &str) -> Value {
    json!({ "name": "ESTSAUTHPERSISTENT", "value": value, "domain": ".login.microsoftonline.com", "path": "/", "secure": true, "httpOnly": true, "expires": now_s() + 86_400 })
}

fn fake(entries: Vec<signin::MsalEntry>, cookies: Vec<Value>) -> Fake {
    Fake { url: "https://teams.cloud.microsoft/".into(), entries, cookies, ..Fake::default() }
}

/// An agent with no page whose network allows no request at all.
struct Rig {
    a: Rc<Agent>,
    net: Net,
    file: std::path::PathBuf,
    session: std::path::PathBuf,
}

fn rig() -> Rig {
    rig_with(Net::new())
}

fn rig_with(net: Net) -> Rig {
    let a = agent_without_page(net.http());
    let file = a.config.light_token_file.clone();
    let session = session_file(&file);
    Rig { a, net, file, session }
}

fn sql(r: &Rig, text: &str) {
    rusqlite::Connection::open(&r.a.config.db_path).expect("database").execute_batch(text).expect("sql");
}

fn ready(a: &Agent, id: &str) {
    let id = CaptureId::parse(id).expect("id");
    a.store.begin_meeting_capture(&id).expect("begin");
    a.store.finish_meeting_capture(&id).expect("finish");
}

/// A saved sign-in of capture `seed`, its session, its MCAS session and its status, the fence ready.
fn seed(r: &Rig) {
    StoredToken { capture_id: Some(json!("seed")), ..stored("rt-1", EXPIRES) }.save(&r.file).expect("token");
    let cookie = ests("ests").as_object().cloned().expect("cookie");
    MicrosoftSession::save(&r.session, &MicrosoftSession { user_agent: "ua".into(), login_hint: String::new(), cookies: vec![cookie] }).expect("session");
    std::fs::write(mcas_session_file(&r.file), b"{\"seed\":true}").expect("mcas");
    ready(&r.a, "seed");
    r.a.store.set_state(key::LIGHT_TOKEN, &json!({ "at": NOW - 5, "expiresOn": EXPIRES, "refused": false, "session": true }).to_string());
}

/// Everything a capture can write.
#[derive(Debug, PartialEq)]
struct Disk {
    fence: Option<CaptureState>,
    status: String,
    session: Option<Vec<u8>>,
    mcas: Option<Vec<u8>>,
    token: Option<Vec<u8>>,
    captured: Option<String>,
}

fn disk(r: &Rig) -> Disk {
    Disk {
        fence: r.a.store.meeting_capture().expect("fence"),
        status: r.a.store.get_state(key::LIGHT_TOKEN),
        session: std::fs::read(&r.session).ok(),
        mcas: std::fs::read(mcas_session_file(&r.file)).ok(),
        token: std::fs::read(&r.file).ok(),
        captured: r.a.captured.borrow().clone(),
    }
}

fn pending(r: &Rig) -> CaptureId {
    match r.a.store.meeting_capture().expect("fence") {
        Some(CaptureState::Pending(id)) => id,
        other => panic!("pending expected: {other:?}"),
    }
}

fn ready_id(r: &Rig) -> CaptureId {
    match r.a.store.meeting_capture().expect("fence") {
        Some(CaptureState::Ready(id)) => id,
        other => panic!("ready expected: {other:?}"),
    }
}

fn token_of(r: &Rig) -> StoredToken {
    StoredToken::load(&r.file).expect("token saved")
}

fn status_of(r: &Rig) -> Value {
    state(&r.a, key::LIGHT_TOKEN)
}

#[test]
fn capture_persists_pending_session_token_status_and_ready_in_order() {
    run(async {
        let r = rig();
        let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
        let seen: Rc<RefCell<Vec<Boundary>>> = Rc::default();
        let (a, file, session, log) = (r.a.clone(), r.file.clone(), r.session.clone(), seen.clone());
        *f.hook.borrow_mut() = Some(Box::new(move |stage| {
            log.borrow_mut().push((
                stage.to_string(),
                a.store.meeting_capture().expect("fence"),
                a.store.get_state(key::LIGHT_TOKEN),
                StoredToken::load(&file),
                session.exists(),
            ));
        }));
        assert!(signin::capture_with(&r.a, &f, NOW).await.expect("captured"));
        let first = ready_id(&r);
        let boundaries = seen.take();
        assert_eq!(boundaries.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["begin", "session", "token", "status", "commit"]);
        let pending = Some(CaptureState::Pending(first.clone()));
        // nothing written when the capture begins, then the pending row alone, the session, the token with its id, the status
        let at = |i: usize| (boundaries[i].1.clone(), boundaries[i].2.clone(), boundaries[i].3.as_ref().map(|t| t.capture_id.clone()), boundaries[i].4);
        assert_eq!(at(0), (None, String::new(), None, false));
        assert_eq!(at(1), (pending.clone(), String::new(), None, false));
        assert_eq!(at(2), (pending.clone(), String::new(), None, true));
        assert_eq!(at(3), (pending.clone(), String::new(), Some(Some(json!(first.as_str()))), true));
        assert_eq!((boundaries[4].1.clone(), boundaries[4].4), (pending, true));
        assert_eq!(serde_json::from_str::<Value>(&boundaries[4].2).expect("status"), json!({ "at": NOW, "expiresOn": EXPIRES, "refused": false, "session": true }));

        let one = token_of(&r);
        assert_eq!(
            (one.refresh_token.as_str(), one.client_id.as_str(), one.tenant_id.as_str(), one.expires_on, one.capture_id.clone()),
            ("rt-1", TEAMS_WEB_CLIENT, "tenant", EXPIRES, Some(json!(first.as_str())))
        );
        assert_eq!(status_of(&r), json!({ "at": NOW, "expiresOn": EXPIRES, "refused": false, "session": true }));
        assert_eq!(r.a.captured.borrow().as_deref(), Some("rt-1"));
        assert_eq!(f.mcas_calls.get(), 0);
        assert!(f.warned.borrow().is_empty() && r.net.requests().is_empty());

        // the same inputs saved again, as after a restart of the agent: the same tenant, client, time and expiry, another id
        *r.a.captured.borrow_mut() = None;
        let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
        assert!(signin::capture_with(&r.a, &f, NOW).await.expect("captured again"));
        let second = ready_id(&r);
        let two = token_of(&r);
        assert_ne!(first, second);
        assert_eq!(two.capture_id, Some(json!(second.as_str())));
        assert_eq!(StoredToken { capture_id: None, ..two.clone() }, StoredToken { capture_id: None, ..one.clone() });
        assert_eq!(status_of(&r), json!({ "at": NOW, "expiresOn": EXPIRES, "refused": false, "session": true }));

        // no new input, a session saved: the record of the file is kept with an id of its own, `captured` stays as it was
        *r.a.captured.borrow_mut() = None;
        let f = fake(vec![], vec![ests("ests-2")]);
        assert!(signin::capture_with(&r.a, &f, NOW).await.expect("session saved"));
        let third = ready_id(&r);
        assert!(third != first && third != second);
        let three = token_of(&r);
        assert_eq!(three.capture_id, Some(json!(third.as_str())));
        assert_eq!(StoredToken { capture_id: None, ..three }, StoredToken { capture_id: None, ..one });
        assert_eq!(r.a.captured.borrow().clone(), None);
        assert!(MicrosoftSession::load(&r.session).expect("session").cookies.iter().any(|c| c["value"] == json!("ests-2")));

        // the previous record kept when the MCAS renewal is unavailable: its id is replaced like any other
        let r = rig();
        StoredToken { capture_id: Some(json!("old-capture")), ..stored("rt-old", EXPIRES) }.save(&r.file).expect("token");
        r.a.store.set_state(key::LIGHT_TOKEN, &json!({ "at": NOW - 100, "expiresOn": EXPIRES, "refused": false, "mcas": true }).to_string());
        let f = Fake { mcas: true, ..fake(vec![entry("rt-new")], vec![ests("ests")]) };
        assert!(signin::capture_with(&r.a, &f, NOW).await.expect("captured"));
        let id = ready_id(&r);
        assert_eq!(f.mcas_calls.get(), 1);
        let t = token_of(&r);
        assert_eq!((t.refresh_token.as_str(), t.expires_on, t.capture_id), ("rt-old", EXPIRES, Some(json!(id.as_str()))));
        assert_eq!(r.a.captured.borrow().as_deref(), Some("rt-new"));
        assert_eq!(f.stages.borrow().as_slice(), ["begin", "session", "token", "status", "commit"]);

        // a stored MCAS session whose renewal succeeds: the renewed token takes the new id like any other
        let net = Net::new();
        let answer = crate::agent::mcas::tests::responder(Default::default());
        net.respond(move |s| answer(s));
        let r = rig_with(net);
        crate::agent::mcas::tests::write_session(&mcas_session_file(&r.file), now_s() + 86_400);
        let tenant = crate::agent::mcas::tests::TENANT;
        StoredToken { capture_id: Some(json!("old-capture")), tenant_id: tenant.into(), ..stored("rt-old", EXPIRES) }.save(&r.file).expect("token");
        r.a.store.set_state(key::LIGHT_TOKEN, &json!({ "at": NOW - 100, "expiresOn": EXPIRES, "refused": false, "mcas": true }).to_string());
        let renewed = signin::MsalEntry { home_account_id: format!("user.{tenant}"), ..entry("rt-new") };
        let f = Fake { mcas: true, ..fake(vec![renewed], vec![ests("ests")]) };
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true));
        let id = ready_id(&r);
        let t = token_of(&r);
        assert_eq!((t.refresh_token.as_str(), t.capture_id), ("new-rt", Some(json!(id.as_str()))));
        assert!((t.expires_on - (now_s() + 86_400)).abs() <= 5, "the expiry of the renewal: {}", t.expires_on);
        assert!(!r.net.requests().is_empty());
        assert_eq!(status_of(&r)["mcas"], json!(true));
        assert_eq!(r.a.captured.borrow().as_deref(), Some("rt-new"));

        // the renewal unavailable and no MCAS sign-in recorded: the previous record is not chosen, the new input is saved
        let r = rig();
        StoredToken { capture_id: Some(json!("old-capture")), ..stored("rt-old", EXPIRES) }.save(&r.file).expect("token");
        r.a.store.set_state(key::LIGHT_TOKEN, &json!({ "at": NOW - 100, "expiresOn": EXPIRES, "refused": false }).to_string());
        let f = Fake { url: "https://tenant.access.mcas.ms/aad_login".into(), mcas: true, ..fake(vec![entry("rt-new")], vec![ests("ests")]) };
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true));
        let id = ready_id(&r);
        let t = token_of(&r);
        assert_eq!((f.mcas_calls.get(), t.refresh_token.as_str(), t.capture_id), (1, "rt-new", Some(json!(id.as_str()))));
        assert_eq!(status_of(&r)["browser"], json!(true));
    });
}

#[test]
fn capture_no_ops_and_failed_begin_leave_all_persistence_untouched() {
    run(async {
        let r = rig();
        seed(&r);
        *r.a.captured.borrow_mut() = Some("rt-1".into());
        sql(&r, "CREATE TRIGGER begin_refused BEFORE INSERT ON state WHEN NEW.k = 'meeting_capture' BEGIN SELECT RAISE(ABORT, 'begin refused'); END;");
        let before = disk(&r);

        // the guard: this input was captured already and its session is saved
        let f = fake(vec![entry("rt-1")], vec![ests("ests-new")]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(false));
        assert_eq!(disk(&r), before);
        assert!(f.stages.borrow().is_empty() && f.mcas_calls.get() == 0);

        // unchanged input and no cookie of the Microsoft session: nothing to save
        *r.a.captured.borrow_mut() = None;
        let before = disk(&r);
        let f = fake(vec![entry("rt-1")], vec![]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(false));
        assert_eq!(disk(&r), before);
        assert!(f.stages.borrow().is_empty() && f.mcas_calls.get() == 0);

        // a write that cannot begin: the fixed error before the session, MCAS, token and status writes
        let f = fake(vec![entry("rt-1")], vec![ests("ests-new")]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Err("meeting capture begin failed".to_string()));
        assert_eq!(disk(&r), before);
        assert_eq!(f.stages.borrow().as_slice(), ["begin"]);
        assert!(f.mcas_calls.get() == 0 && f.warned.borrow().is_empty());

        // changed input without a cookie of the session: the first write would be the MCAS one, then the token
        let url = "https://tenant.access.mcas.ms/aad_login".to_string();
        let f = Fake { url: url.clone(), mcas: true, ..fake(vec![entry("rt-2")], vec![]) };
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Err("meeting capture begin failed".to_string()));
        assert_eq!(disk(&r), before);
        assert_eq!(f.stages.borrow().as_slice(), ["begin"]);
        assert_eq!(f.mcas_calls.get(), 0);

        // the same input with begin working does write: the faulted runs above were real write paths
        sql(&r, "DROP TRIGGER begin_refused");
        let f = Fake { url, mcas: true, ..fake(vec![entry("rt-2")], vec![]) };
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true));
        assert_eq!(f.mcas_calls.get(), 1);
        let id = ready_id(&r);
        assert_ne!(id.as_str(), "seed");
        assert_eq!(token_of(&r).capture_id, Some(json!(id.as_str())));
        assert_eq!(token_of(&r).refresh_token, "rt-2");
        assert_eq!(std::fs::read(&r.session).ok(), before.session);
    });
}

#[test]
fn capture_status_or_commit_failure_keeps_ordinary_success_and_does_not_repeat_the_save() {
    run(async {
        for (kind, trigger, warning) in [
            ("status", "BEFORE INSERT ON state WHEN NEW.k = 'light_token'", "meeting capture status failed"),
            ("commit", "BEFORE UPDATE ON state WHEN NEW.k = 'meeting_capture' AND NEW.v LIKE '%ready%'", "meeting capture commit failed"),
        ] {
            let trigger = format!("CREATE TRIGGER {kind}_refused {trigger} BEGIN SELECT RAISE(ABORT, 'refused'); END;");

            // a new input with the session cookie: saved, published or not, once
            let r = rig();
            sql(&r, &trigger);
            let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
            assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true), "{kind}");
            let id = pending(&r);
            assert_eq!(token_of(&r).capture_id, Some(json!(id.as_str())), "{kind}");
            assert_eq!(f.warned.borrow().as_slice(), [warning], "{kind}");
            let expect: &[&str] = if kind == "status" { &["begin", "session", "token", "status"] } else { &["begin", "session", "token", "status", "commit"] };
            assert_eq!(f.stages.borrow().as_slice(), expect, "{kind}");
            let written = json!({ "at": NOW, "expiresOn": EXPIRES, "refused": false, "session": true });
            assert_eq!(status_of(&r), if kind == "status" { Value::Null } else { written }, "{kind}");
            assert_eq!(r.a.captured.borrow().as_deref(), Some("rt-1"), "{kind}");
            let after_first = disk(&r);
            let again = fake(vec![entry("rt-1")], vec![ests("ests")]);
            assert_eq!(signin::capture_with(&r.a, &again, NOW).await, Ok(false), "{kind}");
            assert_eq!(disk(&r), after_first, "{kind}");
            assert!(again.stages.borrow().is_empty() && again.mcas_calls.get() == 0, "{kind}");

            // a token saved without a session cookie: the next unchanged pass without the cookie is the no-op
            let r = rig();
            sql(&r, &trigger);
            let f = fake(vec![entry("rt-1")], vec![]);
            assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true), "{kind}");
            assert_eq!(f.warned.borrow().as_slice(), [warning], "{kind}");
            assert!(!r.session.exists() && r.a.captured.borrow().as_deref() == Some("rt-1"), "{kind}");
            let id = pending(&r);
            assert_eq!(token_of(&r).capture_id, Some(json!(id.as_str())), "{kind}");
            let after_first = disk(&r);
            let again = fake(vec![entry("rt-1")], vec![]);
            assert_eq!(signin::capture_with(&r.a, &again, NOW).await, Ok(false), "{kind}");
            assert_eq!(disk(&r), after_first, "{kind}");
            assert!(again.stages.borrow().is_empty() && again.mcas_calls.get() == 0, "{kind}");

            // no new input: `captured` stays empty as it does when everything is published, so the ordinary guard saves again
            let r = rig();
            StoredToken { capture_id: Some(json!("seed")), ..stored("rt-1", EXPIRES) }.save(&r.file).expect("token");
            sql(&r, &trigger);
            let f = fake(vec![], vec![ests("ests")]);
            assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true), "{kind}");
            assert_eq!(f.warned.borrow().as_slice(), [warning], "{kind}");
            assert_eq!(r.a.captured.borrow().clone(), None, "{kind}");
            let first = pending(&r);
            assert_eq!(token_of(&r).capture_id, Some(json!(first.as_str())), "{kind}");
            let row = json!({ "at": 0, "expiresOn": EXPIRES, "refused": false, "session": true });
            assert_eq!(status_of(&r), if kind == "status" { Value::Null } else { row }, "{kind}");
            let again = fake(vec![], vec![ests("ests")]);
            assert_eq!(signin::capture_with(&r.a, &again, NOW).await, Ok(true), "{kind}");
            assert_eq!(again.warned.borrow().as_slice(), [warning], "{kind}");
            assert_ne!(pending(&r), first, "{kind}");
            assert_eq!(r.net.requests().len(), 0, "{kind}");
        }

        // the control: with nothing failing the same input saves again on the next pass, and each save is ready
        let r = rig();
        StoredToken { capture_id: Some(json!("seed")), ..stored("rt-1", EXPIRES) }.save(&r.file).expect("token");
        let f = fake(vec![], vec![ests("ests")]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true));
        let first = ready_id(&r);
        assert_eq!(token_of(&r).capture_id, Some(json!(first.as_str())));
        assert!(f.warned.borrow().is_empty());
        let again = fake(vec![], vec![ests("ests")]);
        assert_eq!(signin::capture_with(&r.a, &again, NOW).await, Ok(true));
        assert_ne!(ready_id(&r), first);
        assert!(again.warned.borrow().is_empty());
    });
}

#[test]
fn capture_failure_does_not_replace_a_newer_fence_or_hide_a_source_error() {
    run(async {
        // another capture takes the fence before the status write of the older one, or between its status and its commit
        for (at, finished) in [("status", true), ("status", false), ("commit", false), ("commit", true)] {
            let r = rig();
            let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
            let newer = json!({ "at": NOW + 1, "expiresOn": EXPIRES + 1, "refused": false, "session": true, "browser": true }).to_string();
            let (a, status) = (r.a.clone(), newer.clone());
            *f.hook.borrow_mut() = Some(Box::new(move |stage| {
                if stage != at {
                    return;
                }
                let id = CaptureId::parse("newer").expect("id");
                a.store.begin_meeting_capture(&id).expect("begin");
                if finished {
                    a.store.set_light_token_status(&id, &status).expect("status");
                    a.store.finish_meeting_capture(&id).expect("finish");
                }
            }));
            assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Ok(true), "{at} {finished}");
            let newer_id = CaptureId::parse("newer").expect("id");
            let row = r.a.store.meeting_capture().expect("fence");
            assert_eq!(row, Some(if finished { CaptureState::Ready(newer_id) } else { CaptureState::Pending(newer_id) }), "{at} {finished}");
            let warned = if at == "status" { "meeting capture status failed" } else { "meeting capture commit failed" };
            assert_eq!(f.warned.borrow().as_slice(), [warned], "{at} {finished}");
            assert_eq!(f.stages.borrow().last().map(String::as_str), Some(at), "{at} {finished}");
            if finished {
                assert_eq!(status_of(&r), serde_json::from_str::<Value>(&newer).expect("status"), "{at} {finished}");
            } else if at == "status" {
                assert_eq!(status_of(&r), Value::Null, "{at} {finished}");
            } else {
                assert_eq!(status_of(&r), json!({ "at": NOW, "expiresOn": EXPIRES, "refused": false, "session": true }), "{at} {finished}");
            }
            assert_ne!(token_of(&r).capture_id, Some(json!("newer")), "{at} {finished}");
        }

        // a session file that cannot be saved: the original error, the fence still pending, no ready, no status
        let r = rig();
        std::fs::create_dir_all(&r.session).expect("dir");
        let expected = crate::agent::text_of(
            &MicrosoftSession::save(&r.session, &MicrosoftSession { user_agent: "ua".into(), login_hint: String::new(), cookies: vec![] }).unwrap_err(),
        );
        let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Err(expected));
        pending(&r);
        assert_eq!(f.stages.borrow().as_slice(), ["begin", "session"]);
        assert!(!r.file.exists() && r.a.captured.borrow().is_none() && r.a.store.get_state(key::LIGHT_TOKEN).is_empty());
        assert!(f.warned.borrow().is_empty());

        // a token file that cannot be saved: the same
        let r = rig();
        std::fs::create_dir_all(&r.file).expect("dir");
        let expected = crate::agent::text_of(&stored("rt-1", EXPIRES).save(&r.file).unwrap_err());
        let f = fake(vec![entry("rt-1")], vec![ests("ests")]);
        assert_eq!(signin::capture_with(&r.a, &f, NOW).await, Err(expected));
        pending(&r);
        assert_eq!(f.stages.borrow().as_slice(), ["begin", "session", "token"]);
        assert!(r.a.captured.borrow().is_none() && r.a.store.get_state(key::LIGHT_TOKEN).is_empty());
        assert!(f.warned.borrow().is_empty());
    });
}
