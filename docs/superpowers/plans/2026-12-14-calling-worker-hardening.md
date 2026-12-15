# Calling Worker Hardening Implementation Plan

Steps use checkbox (`- [ ]`) syntax for tracking: a box is checked when its result was observed. Tasks 1 to 7 are done and tested on oe-vm; the pull request (Task 7 step 6) and the live checks (Task 8) are open.

**Goal:** The TeamsRelay calling worker survives Trouter drops, keeps its registration fresh, rings for every incoming call kind, answers sooner and leaves a report per call.

**Architecture:** `trouter.rs` gets a supervisor task with reconnect, silence check and socket generations. `Endpoint` re-registers after a reconnect and every 40 minutes. `serve.rs` reacts to link events instead of exiting, ignores repeated pushes, fetches the relay while the call rings and writes a report per call through a new `report.rs`. Media is untouched.

**Tech Stack:** Rust 2024, tokio, tokio-tungstenite 0.26, reqwest 0.12, serde_json, flate2, webrtc-rs 0.17 (unchanged).

**Spec:** `docs/superpowers/specs/2026-12-14-calling-worker-hardening-design.md`

## Global Constraints

- Paths below are relative to `teams-relay/app/webapp-rs/` unless they start with `teams-relay/` or `docs/`.
- `src/calling/media.rs`, `sdp.rs`, `codec.rs`, `bridge.rs` unchanged. `create_body` keeps `"suppressDialout": false`; `Media` keeps `DTLSRole::Server`; `allocating()` unchanged.
- Constants: ping 30 s, silence 100 s, backoff 1, 2, 4, 8, 16, 30 s, connect timeout 20 s, re-register every 40 min (`ttl` 3600 unchanged), registrar retry 60 s, push dedupe 120 s, relay freshness 120 s, reports kept 30, report detail 200 characters.
- No token, callback link or SDP body in a log line or a report.
- Comment density and naming as in the surrounding files: module doc comment, one-line doc per public item, no comment on obvious lines.
- No merge to `main`: a merge touching `teams-relay/**` deploys TeamsRelay. The work ends at an open PR.
- Tests run on oe-vm in a throwaway `rust:1` container, never in WSL. Harness below.

### Test harness (scratch, not committed)

Save as `unit.sh` in a scratch directory outside the checkout (`$scratch` below):

```bash
set -e
rm -rf /var/tmp/hardening && mkdir -p /var/tmp/hardening
tar -xf /var/tmp/hardening.tar -C /var/tmp/hardening
sudo docker run --rm --cpus 2 \
  -v /var/tmp/hardening/teams-relay/app/webapp-rs:/webapp-rs:ro \
  -v hardening-cargo:/usr/local/cargo/registry \
  -w /webapp-rs -e CARGO_TARGET_DIR=/tmp/target -e CMAKE_POLICY_VERSION_MINIMUM=3.5 rust:1 \
  sh -c "apt-get update -qq && apt-get install -y -qq cmake >/dev/null && nice cargo test --locked ${FILTER} 2>&1 | grep -E '^test |test result|error|panicked|FAILED' | grep -v ' ok$' | tail -60 ${CLIPPY:+&& nice cargo clippy --locked --all-targets -- -D warnings 2>&1 | tail -30}"
```

Run from PowerShell in the worktree after each commit (`git archive` to a file, never through a PowerShell pipe):

```powershell
git archive -o "$scratch\src.tar" HEAD teams-relay/app/webapp-rs
scp "$scratch\src.tar" oe-vm:/var/tmp/hardening.tar
Get-Content -Raw "$scratch\unit.sh" | ssh oe-vm "tr -d '\r' | FILTER=calling:: bash -s"
```

Each run starts from a fresh copy and a fresh target dir, so a stale `include_str!` file from an earlier copy cannot leak in. `FILTER=calling::` runs the calling tests; `FILTER=` with `CLIPPY=1` runs everything plus clippy.

## Review Focus

- A Trouter reconnect while a call rings, before any answer: the `end` callback may go to the dead socket; the ring must still end within `RING_FOR` (60 s) and the report must say `trouter-lost` during the ring. Live check in Task 8.
- A reconnect with an expired Skype token: `trouter.unauthorized` must lead to a token refresh and then a reconnect, never to endless retries with the old token. Tests in Task 3 (Trouter side) and Task 5 (worker forces the refresh).
- The same 107 pushed again after the call ended, within 120 s: no second ring. Test in Task 5.
- A group call whose mixer offer webrtc-rs cannot answer: the answer command fails with the reason, the call ends locally without a decline, the report says `answer failed`. Behaviour in Task 5, live check in Task 8.
- Registrar answering 5xx on a renewal: the worker keeps running and tries again 60 s later, not every 500 ms tick. Test in Task 4.

---

### Task 1: Group video pushes and every `cp` encoding

**Files:**
- Modify: `src/calling/signaling.rs` (`notification_payload`, `Incoming`, `Incoming::of`, tests)

**Interfaces:**
- Produces: `pub const EVT_CALL: i64 = 107;`, `pub const EVT_GROUP_VIDEO_CALL: i64 = 109;`, `Incoming` gains `pub group: bool` and `pub video: bool`, `notification_payload(body: &Value) -> R<Value>` keeps its signature.

- [x] **Step 1: Write the failing tests** in `signaling.rs` `mod tests`. Test helpers: `payload() -> Value` holding `callNotification` (from `8:orgid:caller`, links with `attach`, `to.participantId`), `conversationInvitation`, `debugContent.callId = "call-1"`; `b64(&[u8]) -> String`; `zlib`, `deflate`, `gzip` taking `&Value` and returning the compressed JSON bytes (`flate2` encoders):

```rust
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
}
```

- [x] **Step 2: Run** the harness with `FILTER=calling::signaling`. Expected: the four tests fail (109 returns None, no `group`/`video` fields, raw deflate and gzip fail).
- [x] **Step 3: Implement.** `Incoming::of` accepts `EVT_CALL` and `EVT_GROUP_VIDEO_CALL`; `group` from `conversationInvitation.isMultiParty`, `video` = evt 109 or `callNotification.callModalities` holding `"Video"`. `notification_payload` tries `ZlibDecoder`, then `DeflateDecoder`, then `GzDecoder` on the `cp` bytes, each read through `take(1 << 20)`; the 1,400,000-character cap on the base64 stays.
- [x] **Step 4: Run** the harness with `FILTER=calling::signaling`. Expected: all pass, existing tests included.
- [x] **Step 5: Commit** `fix(teams-relay): ring for group video calls and decode every cp encoding`.

### Task 2: Answer a push that carries no offer

**Files:**
- Modify: `src/calling/signaling.rs` (`attach`, `Attached`, tests), `src/calling/serve.rs` (`command`, op `answer`)

**Interfaces:**
- Consumes: `Incoming` from Task 1.
- Produces: `pub fn require_media(inc: &Incoming) -> bool` (true when `inc.offer` is empty), `pub fn attached_from(v: &Value, inc: &Incoming) -> Attached`, `Attached` gains `pub offer: Option<String>`.

- [x] **Step 1: Write the failing tests:**

```rust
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
```

- [x] **Step 2: Run** with `FILTER=calling::signaling`. Expected: compile failure (`require_media`, `attached_from`, `offer` missing).
- [x] **Step 3: Implement.** `attach` sends `"requireMediaContent": require_media(inc)` and parses its answer with `attached_from`. In `serve.rs` op `answer`: the offer is `attached.offer` when non-empty, else `inc.offer`; both empty gives the error `no offer to answer`.
- [x] **Step 4: Run** with `FILTER=calling::`. Expected: all pass.
- [x] **Step 5: Commit** `fix(teams-relay): answer calls whose push carries no offer`.

### Task 3: Trouter supervisor with reconnect

**Files:**
- Modify: `src/calling/trouter.rs`

**Interfaces:**
- Produces:

```rust
pub struct Timing { pub ping: Duration, pub silence: Duration, pub backoff: Vec<Duration>, pub connect: Duration }
impl Default for Timing { /* 30 s, 100 s, [1, 2, 4, 8, 16, 30] s, 20 s */ }

#[derive(Clone, Debug, PartialEq)]
pub enum Link { Up { surl: String, reconnected: bool }, Lost { reason: String, retry_in: Duration } }

// Request gains: pub generation: u64

impl Trouter {
    pub async fn start(trouter_url: &str, epid: &str, token: Arc<std::sync::RwLock<String>>, timing: Timing)
        -> R<(Trouter, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>)>;
    pub fn surl(&self) -> String;
    pub fn answer(&self, req: &Request, status: u16, body: &str); // dropped when req.generation is not the current socket
    pub fn close(&self);
    pub fn alive(&self) -> bool;
}

pub fn socket_url(base: &url::Url, epid: &str, now_ms: u128) -> String; // wss for https, ws for http, port kept, query as today
```

- `Trouter::connect` is removed. Reasons in `Link::Lost`: `"closed"` (close frame or socket end), `"silent"`, `"unauthorized"`, `"error: <first 80 chars>"`.

- [x] **Step 1: Write the failing tests** with a local server on `127.0.0.1:0` (`tokio_tungstenite::accept_async`) that sends `1::`, reads `5:::{"name":"user.authenticate",...}`, answers `5:1::{"name":"trouter.connected","args":[{"surl":"https://s/v4/f/<n>/"}]}` (`<n>` = connection number) and then follows each test's script. `Timing { ping: 100 ms, silence: 300 ms, backoff: vec![10 ms], connect: 2 s }`:

```rust
#[tokio::test]
async fn a_closed_socket_reconnects_with_the_same_epid() {
    // server: closes connection 1 right after trouter.connected
    // expect links: Lost { reason: "closed", .. }, then Up { surl: "https://s/v4/f/2/", reconnected: true }
    // both connect URLs carry "epid=ep-1"; trouter.surl() == "https://s/v4/f/2/"
}

#[tokio::test]
async fn a_silent_socket_is_replaced() {
    // server: after trouter.connected sends nothing and ignores pings on connection 1
    // expect Lost { reason: "silent", .. } within 1 s, then Up { reconnected: true }
}

#[tokio::test]
async fn an_answer_to_a_request_of_an_old_socket_is_dropped() {
    // server: sends a 3::: request on connection 1, then closes; on connection 2 sends another request
    // answer(request 1) after the reconnect: connection 2 receives no 3::: frame within 200 ms
    // answer(request 2): connection 2 receives "3:::" with "id": request 2's id
}

#[tokio::test]
async fn unauthorized_is_reported_and_the_new_token_is_used() {
    // server: connection 2 answers user.authenticate with 5:::{"name":"trouter.unauthorized"}
    // expect Lost { reason: "unauthorized", .. }; the test then writes "new" into the token lock
    // connection 3 receives user.authenticate with "X-Skypetoken":"new"
}

#[tokio::test]
async fn the_first_connect_failure_is_returned() {
    // nothing listens on the port: Trouter::start returns Err
}

#[test]
fn socket_url_keeps_scheme_port_and_epid() {
    let u = socket_url(&url::Url::parse("http://127.0.0.1:4567/v4/a").unwrap(), "ep-1", 42);
    assert!(u.starts_with("ws://127.0.0.1:4567/v4/c?tc="));
    assert!(u.contains("&epid=ep-1&") && u.contains("con_num=42_1"));
    assert!(socket_url(&url::Url::parse("https://go-eu.trouter.teams.microsoft.com/v4/a").unwrap(), "e", 1).starts_with("wss://go-eu.trouter.teams.microsoft.com/v4/c?"));
}
```

The existing `frames_of_the_socket` and `requests_answers_and_gzip_bodies` stay; the latter sets `generation: 0` in its `Request`.

- [x] **Step 2: Run** with `FILTER=calling::trouter`. Expected: compile failure (`Timing`, `Link`, `start`, `socket_url`, `generation` missing).
- [x] **Step 3: Implement** the supervisor. One task owns the socket and the reconnect loop. The current writer and generation live behind a shared handle that `answer()` reads. The read loop stamps `last_frame` on every frame (pings and heartbeats included); the ping tick closes the socket when `last_frame` is older than `timing.silence`. Backoff index resets to 0 after a socket reaches `trouter.connected`. Requests keep going to the one channel created by `start`; the `Link` channel gets every state change. `close()` stops the loop and sends `0::`.
- [x] **Step 4: Run** with `FILTER=calling::trouter`. Expected: all pass, each test under 2 s.
- [x] **Step 5: Commit** `fix(teams-relay): reconnect the calling Trouter socket instead of ending the worker`.

### Task 4: Registration after a reconnect and every 40 minutes

**Files:**
- Modify: `src/calling/signaling.rs` (`Endpoint`, tests), `src/calling/mod.rs` (`echo`)

**Interfaces:**
- Consumes: `Trouter::start`, `Link`, `Timing` (Task 3).
- Produces:

```rust
pub const REREGISTER_EVERY: Duration = Duration::from_secs(40 * 60);
pub const REGISTER_RETRY: Duration = Duration::from_secs(60);
pub fn registration_due(last_ok: Instant, last_try: Instant, now: Instant) -> bool;

impl Endpoint {
    pub async fn start(account: Account) -> R<(Endpoint, mpsc::UnboundedReceiver<Request>, mpsc::UnboundedReceiver<Link>)>;
    pub async fn register(&self) -> R<()>;   // POST registrar with trouter.surl(); records last try, and last success on 2xx
    pub fn registration_due_now(&self) -> bool;
}
```

- `Endpoint.token` becomes `Arc<std::sync::RwLock<String>>`, shared with the Trouter. `Endpoint::link` uses `self.trouter.surl()`.

- [x] **Step 1: Write the failing test:**

```rust
#[test]
fn registration_is_due_after_forty_minutes_and_not_again_within_a_minute_of_a_try() {
    let t0 = Instant::now();
    assert!(!registration_due(t0, t0, t0 + Duration::from_secs(39 * 60)));
    assert!(registration_due(t0, t0, t0 + Duration::from_secs(40 * 60 + 1)));
    let tried = t0 + Duration::from_secs(41 * 60);
    assert!(!registration_due(t0, tried, tried + Duration::from_secs(59)));
    assert!(registration_due(t0, tried, tried + Duration::from_secs(61)));
}
```

- [x] **Step 2: Run** with `FILTER=calling::signaling`. Expected: compile failure.
- [x] **Step 3: Implement.** `start` calls `Trouter::start(.., Timing::default())` then `register()`; a first registration failure still closes the Trouter and returns `registrar <status>`. `echo` in `mod.rs` takes the new triple and ignores the `Link` receiver; its `registered` step reads `e.trouter.surl()`.
- [x] **Step 4: Run** with `FILTER=calling::`. Expected: all pass.
- [x] **Step 5: Commit** `fix(teams-relay): renew the calling registration every 40 minutes and after a reconnect`.

### Task 5: The worker keeps its call through a reconnect

**Files:**
- Modify: `src/calling/serve.rs`

**Interfaces:**
- Consumes: `Endpoint::start`, `register`, `registration_due_now` (Task 4), `Link` (Task 3), `Incoming.group` / `video` (Task 1).
- Produces: `fn first_time(seen: &mut HashMap<(String, String), Instant>, inc: &Incoming, now: Instant) -> bool` (prunes entries older than 120 s), `Worker::fresh_token(&mut self, inbox: &mut mpsc::UnboundedReceiver<Value>, force: bool)`.

- [x] **Step 1: Write the failing test** in a new `#[cfg(test)] mod tests` in `serve.rs`:

```rust
#[test]
fn a_push_rings_once_per_two_minutes() {
    let mut seen = HashMap::new();
    let t0 = Instant::now();
    let inc = incoming("call-1", "p-1");
    assert!(first_time(&mut seen, &inc, t0));
    assert!(!first_time(&mut seen, &inc, t0 + Duration::from_secs(119)));
    assert!(first_time(&mut seen, &incoming("call-1", "p-2"), t0 + Duration::from_secs(1)));
    assert!(first_time(&mut seen, &inc, t0 + Duration::from_secs(121)));
}
```

- [x] **Step 2: Run** with `FILTER=calling::serve`. Expected: compile failure.
- [x] **Step 3: Implement** in `serve()` and `Worker`:
  - `select!` gets `links.recv()`. `Up { reconnected: true, .. }`: `register()` (failure logged), and with a call in progress `call.links = CallLinks::new(&self.e)`, then `keep_alive` at once, `call.kept` reset. `Lost { reason, retry_in }`: log `calling: trouter lost ({reason}), next try in {n} s`; `"unauthorized"` calls `fresh_token(inbox, true)`.
  - `requests.recv()` returning `None` (supervisor stopped) still ends the worker; `Lost` never does.
  - `tick()` calls `register()` when `registration_due_now()`. Every successful registration logs `calling: registered (<start|reconnect|renewal>)`; a failed one logs `calling: registration failed (<status>)`.
  - `on_request` drops a push that `first_time` has seen.
  - Op `answer`: when `accept_offer` or `accept` fails, the call state becomes `Ended` locally (no `decline`), the command answers the error.
  - `fresh_token` with `force` asks the light host even when the token is not near expiry.
- [x] **Step 4: Run** with `FILTER=calling::`. Expected: all pass.
- [x] **Step 5: Commit** `fix(teams-relay): keep calls through a Trouter reconnect and ring once per push`.

### Task 6: Fetch the relay while the phone rings

**Files:**
- Modify: `src/calling/signaling.rs` (`Relay` derives `Clone`), `src/calling/serve.rs` (`ring`, `media`)

**Interfaces:**
- Produces: `pub const RELAY_FRESH: Duration = Duration::from_secs(120);`, `fn fresh_relay(cached: &Option<(Relay, Instant)>, now: Instant) -> Option<Relay>`, `Worker.relay: Arc<std::sync::Mutex<Option<(Relay, Instant)>>>`.

- [x] **Step 1: Write the failing test** in `serve.rs` tests:

```rust
#[test]
fn a_relay_fetched_while_ringing_serves_the_answer_for_two_minutes() {
    let t0 = Instant::now();
    let cached = Some((relay("turn.example"), t0));
    assert_eq!(fresh_relay(&cached, t0 + Duration::from_secs(119)).map(|r| r.fqdn), Some("turn.example".into()));
    assert!(fresh_relay(&cached, t0 + Duration::from_secs(121)).is_none());
    assert!(fresh_relay(&None, t0).is_none());
}
```

- [x] **Step 2: Run** with `FILTER=calling::serve`. Expected: compile failure.
- [x] **Step 3: Implement.** After `ringing()`, `ring` spawns a task that runs `signaling::relay(&http, &account)` and stores `(relay, Instant::now())`; a failure stores nothing and is logged. `media()` takes `fresh_relay(..)` when present, else fetches as today. Outgoing calls unchanged.
- [x] **Step 4: Run** with `FILTER=calling::`. Expected: all pass.
- [x] **Step 5: Commit** `perf(teams-relay): fetch the call relay while the phone rings`.

### Task 7: A report for every call

**Files:**
- Create: `src/calling/report.rs`
- Modify: `src/calling/mod.rs` (`pub mod report;`), `src/calling/serve.rs` (`Call` holds a `Report`, steps recorded, written when the call ends)

**Interfaces:**
- Produces:

```rust
pub const KEPT: usize = 30;
pub struct Report { /* since, direction, peer, group, video, t0: Instant, steps: Vec<(u64, String, String)>, trouter_lost: u32 */ }
impl Report {
    pub fn new(since: i64, direction: &'static str, peer: &str, group: bool, video: bool) -> Report;
    pub fn step(&mut self, name: &str, detail: &str); // detail cut at 200 characters
    pub fn lost(&mut self);
    pub fn finish(&self, state_dir: &Path, end: &str, answered: bool, media: Value) -> std::io::Result<PathBuf>;
}
```

- File `<state_dir>/call-reports/<since>-<direction>.json`, mode 0600 through `crate::agent::write_private`; after writing, files beyond the newest 30 by name are removed.
- JSON keys: `since`, `direction`, `peer`, `group`, `video`, `steps`, `trouterLost`, `answered`, `end`, plus the `media` object (`codec`, `pair`, `rtp: {sent, received, undecoded}`, `decodedMs`) built in `serve.rs` from `Media` and its counters.
- Steps recorded by `serve.rs`: `ring`, `attached`, `ringing-sent`, `relay` (`cached` or `fetched`), `answer`, `accepted` (codec), `trouter-lost` (reason), `trouter-up` (`surl changed` or `same surl`), `keepalive`, `end` (reason).

- [x] **Step 1: Write the failing tests** in `report.rs`:

```rust
#[test]
fn a_report_is_written_private_with_its_fields() {
    let dir = crate::agent::testing::temp_dir();
    let mut r = Report::new(1_700_000_000_000, "in", "8:orgid:abc", true, false);
    r.step("ring", "");
    r.lost();
    let path = r.finish(&dir, "callEnd", true, json!({ "codec": "opus" })).expect("written");
    assert!(path.ends_with("call-reports/1700000000000-in.json"));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!((v["direction"].clone(), v["group"].clone(), v["trouterLost"].clone(), v["end"].clone()), (json!("in"), json!(true), json!(1), json!("callEnd")));
    assert_eq!(v["steps"][0][1], "ring");
    assert_eq!(v["media"]["codec"], "opus");
}

#[test]
fn only_the_newest_30_reports_stay() {
    // 31 files 1000000000000-in.json .. 1000000000030-in.json in call-reports, then finish() of since 2000000000000:
    // 30 files left; 1000000000000-in.json and 1000000000001-in.json gone; 2000000000000-in.json present
}

#[test]
fn a_detail_is_cut_at_200_characters() {
    let mut r = Report::new(1, "out", "8:orgid:abc", false, false);
    r.step("end", &"x".repeat(500));
    // finish(), read back: steps[0][2] has 200 characters
}
```

- [x] **Step 2: Run** with `FILTER=calling::report`. Expected: compile failure (module missing).
- [x] **Step 3: Implement** `report.rs`, then record the steps in `serve.rs` and call `finish` where `tick()` handles `State::Ended` today (next to the existing stderr summary, which stays). A report that fails to write is logged and does not stop the worker.
- [x] **Step 4: Run** the full suite: `FILTER=` with `CLIPPY=1`. Expected: every test passes and clippy reports nothing in `calling/`; the findings in `everid_form.rs`, `routes/events.rs` and `routes/everflow.rs` are the ones `main` already has.
- [x] **Step 5: Commit** `feat(teams-relay): write a report for every call`.
- [ ] **Step 6: Push the branch and open the PR.** Title `fix(teams-relay): calling worker survives Trouter drops`, empty body. Do not merge.
- [ ] **Step 7: Clean up the scratch** on oe-vm: `rm -rf /var/tmp/hardening /var/tmp/hardening.tar` and `sudo docker volume rm hardening-cargo`.

### Task 8: Live checks (open; production slot 6's worker is off during the test, so it needs approval first)

**Files:**
- None committed. The results are recorded outside the repository, with the receipts of each check.

Static worker build without WSL, on oe-vm, from the branch tarball of the harness:

```bash
sudo docker run --rm --cpus 2 -v /var/tmp/hardening/teams-relay/app/webapp-rs:/src:ro -v /var/tmp:/out -w /src \
  -e CARGO_TARGET_DIR=/tmp/target -e CMAKE_POLICY_VERSION_MINIMUM=3.5 rust:1-alpine \
  sh -c "apk add --no-cache musl-dev cmake make >/dev/null && cargo build --release --locked --bin teamsrelay-calling && cp /tmp/target/release/teamsrelay-calling /out/teamsrelay-calling-dbg"
```

Then `teams-relay/lab/calls/incoming.sh` (slot `SLOT=6`) with `/tmp/teamsrelay-calling-dbg`, as its README describes.

- [ ] **Step 1: Incoming 1:1, no regression.** Laptop Teams calls slot 6 (`msteams:/l/call/0/0?users=<upn>`, `uia-press.ps1`), answer, talk 20 s, hang up from the laptop. Expected: audio both ways, `end` callback, report file with `answered: true`.
- [ ] **Step 2: Trouter drop during a call.** In the harness container, kill the Trouter TCP connection during an answered call (`ss -K dst <trouter ip>`, container started with `--cap-add NET_ADMIN`). Expected: RTP counters keep growing, `calling: trouter lost (closed)`, `trouter-up` step, keepalive 2xx. Record whether the new `surl` differs from the old one, then hang up from the laptop and record whether `end` reaches the worker.
- [ ] **Step 3: Drop while ringing.** Same kill before answering. Expected: the ring ends within 60 s.
- [ ] **Step 4: Group video call.** Laptop starts a group video call that includes the slot 6 account. Expected: it rings (`group: true`, `video: true` in the report). Answer and record the result: success, or `answer failed: <reason>` with the call ended locally.
- [ ] **Step 5: Registration renewal.** Leave the test worker idle 42 minutes (it recycles itself at 45). Expected: one `calling: registered (renewal)` line at about 40 minutes, and a call from the laptop at minute 41 rings.
- [ ] **Step 6: Clean up** with `teams-relay/lab/calls/cleanup.sh` (slot 6 worker back on, calls flags printed) and record the results.
