# Calling worker hardening

Date: 2026-12-14. Component: TeamsRelay calling worker (`teams-relay/app/webapp-rs/src/calling`, binary `teamsrelay-calling`).

## Why

The worker reaches Teams through one Trouter websocket and one registrar entry. Four gaps make calls drop or never ring:

1. A Trouter socket that ends stops the worker: `serve.rs` logs `calling: Trouter connection lost`, leaves its loop, and `stop()` leaves any call in progress. The light host starts a new worker 10 s later (`agent/calls.rs`). The `teams-browsers` log (container up since 2026-12-10 12:11Z) holds 9 such lines between 2026-12-12 15:11Z and 2026-12-13 00:07Z.
2. A socket that goes silent without closing (half-open) is never noticed: pings go out, nothing checks that frames come back, until the 45-minute idle recycle.
3. The registrar entry is made once per worker with `ttl` 3600 and never renewed. Teams web and Rusty Teams renew it every 40 minutes.
4. Only evt 107 rings (`Incoming::of`); evt 109 (group video call) is dropped. The offer is read only from the push and attach sends `requireMediaContent: false`, so a push without `mediaContent.blob` cannot be answered.

Two further costs: each answer fetches the relay (ECS settings, relay token, allocate probe) before ICE starts, and a call leaves one stderr line behind, so a failed call cannot be reconstructed.

The behaviour and constants come from Rusty Teams (MIT, `https://github.com/danieldaeschle/rusty-teams` at `45151b9`): `crates/chatsvc/src/realtime/native.rs`, `crates/chatsvc/src/realtime/liveness.rs`, `crates/calling/src/push.rs`, `crates/calling/src/engine.rs`, `crates/calling/src/relay.rs`, `crates/app-call-model/src/report/`. No code is copied.

## Goals

- A Trouter socket that ends or goes silent is replaced by a new one with the same endpoint id; the worker keeps running and a call in progress keeps its media.
- Silence longer than 100 s counts as a dead socket.
- The registrar entry is made again after every new socket and every 40 minutes.
- Evt 107 and evt 109 ring. A push without an offer is answered with the offer the attach answer carries. The same push twice within 120 s rings once. `cp` payloads decode as zlib, raw deflate or gzip.
- The relay is fetched while the call rings; an answer within 120 s of that fetch uses it.
- Every call leaves a JSON report in `<HOST_STATE>/call-reports/`, newest 30 kept.

## Non-goals

- Media: webrtc-rs, `media.rs`, `sdp.rs`, `codec.rs`, `bridge.rs` stay as they are. The switch to LiveKit libwebrtc is the next project.
- Answering re-offers of the far end (`mediaRenegotiation`): next project, with libwebrtc.
- Bearer ic3 tokens or flightproxy routing instead of the Skype token.
- Trouter in the light host, chat events in real time.
- Light host restart policy (10 s) and the 45-minute idle recycle.
- Deploy: a merge to `main` touching `teams-relay/**` deploys TeamsRelay; this work ends at an open PR.

## Anti-goals

- A regression of the 1:1 path proven with Teams desktop and mobile on 2026-11-15 and 2026-11-16: `suppressDialout: false`, answer mirrored on the offer, DTLS server role, TURN `ALTERNATE-SERVER` follow, `Content-Length: 0` on empty POSTs.
- Two registrar entries for one worker: the endpoint id never changes while the worker lives.
- A reconnect storm: backoff 1, 2, 4, 8, 16, 30 s, back to 1 s after a socket that reached `trouter.connected`.
- A token, a callback link or an SDP body in a log line or a report.

## Approaches considered

- **A. Patch the worker in place.** Reconnect, silence check and re-registration in `trouter.rs` and `signaling.rs`; push handling in `signaling.rs`; prefetch and report in `serve.rs`. Smallest diff; existing tests and `teams-relay/lab/calls` cover it.
- **B. Port the Rusty Teams Trouter client.** Their loop expects tokens from a browser page, Bearer ic3 and their own event channels: close to a rewrite, more code than the gaps need.
- **C. Trouter in the light host,** one socket per account for calls and chat, callbacks forwarded to the worker over IPC. Instant chat notifications, but the largest change, it touches all slots, and the chat event path is not traced.

**Chosen: A** (owner's choice, 2026-12-14).

## Design

### 1. Trouter with reconnect (`trouter.rs`)

- `Trouter` becomes a supervisor task that owns the socket. The first connect happens inside `start` and its failure is returned, as today, so a worker that cannot reach Trouter at all still exits and the light host retries it.
- After that: socket ended, close frame (`0::`) or 100 s without any frame gives `Lost{reason, retry_in}`; after the backoff step the supervisor connects again with the same `epid`, authenticates with the current token, waits for `trouter.connected` and gives `Up{surl, reconnected: true}`.
- `trouter.unauthorized` gives `Lost{reason: "unauthorized"}`; the worker refreshes the Skype token before the next attempt.
- Requests of every socket go into one channel. Each request carries the generation of the socket that delivered it; an answer to a request of an older socket is dropped.
- `surl()` returns the callback base of the current socket.
- Ping every 30 s stays. Timing (ping, silence, backoff, connect timeout) is a parameter so tests run in milliseconds.

### 2. Registration (`signaling.rs`, `Endpoint`)

- `register()` posts the registration with the current `surl`. Called at start, after every `Up{reconnected: true}`, and from the worker tick when the last success is older than 40 minutes. A failure is logged and tried again after 60 s, not on every tick.
- The endpoint id and the `owned-registration.json` marker stay as they are.

### 3. Worker (`serve.rs`)

- `Lost` no longer ends the worker; it is logged as `calling: trouter lost (<reason>), next try in <n> s`.
- `Up{reconnected: true}` with a call in progress: `CallLinks` rebuilt on the new `surl`, then the existing keepalive (`callParticipantUpdate` on the call leg, `notificationLinks` on the conversation) sent at once, to point the call at the new socket. Whether call-leg callbacks follow is checked live.
- An answer that fails (for instance webrtc-rs on a group call's mixer offer) ends the call locally, without a decline, so other devices keep ringing; the report carries the reason.
- The worker ends on SIGTERM, when its IPC channel closes, when the Trouter supervisor stops, or after 45 idle minutes, as today.

### 4. Incoming pushes (`signaling.rs`)

- `Incoming::of` accepts evt 107 and 109, and keeps `group` (`conversationInvitation.isMultiParty`) and `video` (evt 109, or `callNotification.callModalities` holding `Video`) for the report.
- `notification_payload` decodes `cp` with zlib, then raw deflate, then gzip; size caps unchanged.
- Attach sends `requireMediaContent: true` when the push has no offer; `Attached` keeps `callInvitation.mediaContent.blob`, and the answer uses it when the push had none.
- The worker keeps the (call id, participant id) of each push for 120 s and ignores a repeat.

### 5. Relay prefetch (`serve.rs`)

- On a ring, the relay (`signaling::relay`) is fetched in a background task and kept with its time. `media()` uses it when younger than 120 s, else fetches as today. Outgoing calls keep fetching at call time.

### 6. Call report (`calling/report.rs`)

- One file per call: `<HOST_STATE>/call-reports/<since>-<in|out>.json`, mode 0600, newest 30 kept.
- Fields: `since`, `direction`, `peer` (MRI), `group`, `video`, `steps` (`[ms since start, step, detail]`), `trouterLost`, `answered`, `end`, and `media`: an object `{codec, pair, rtp: {sent, received, undecoded}, decodedMs}`, `null` for a call that never had a media session.
- Never a token, a link or an SDP body; details cut at 200 characters.

## Constraints

- Rust edition 2024; the `rust:1-alpine` musl build stage of the image is unchanged.
- Tests run in a throwaway `rust:1` container on oe-vm (owner: no WSL), as `scripts/check.sh` runs them: `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`. `cargo fmt --check` already fails on `main` in files outside `calling/` (left as is).
- A merge to `main` touching `teams-relay/**` deploys TeamsRelay: not part of this work.

## Left to the builder

- Internal names of the supervisor and its channels beyond the interfaces in the plan; backoff jitter (none, or up to 20 %).
- Log wording beyond the line in section 3.

## To check live

Owner's yes needed at that point: the test switches a production slot's worker off for its duration.

- Whether a new socket with the same `epid` gets a new `surl`, and whether the `end` callback of a call in progress reaches the new socket after the keepalive re-post.

Whether the registrar enforces `ttl` 3600 stays unknown; with the renewal in place the answer no longer changes the behaviour.
