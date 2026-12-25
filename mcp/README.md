# Communication MCP

One remote MCP endpoint for mail, calendars and chats: Outlook mail and calendars of every mailbox OE Copilot is signed in to (Outlook REST v2.0), Gmail and Google Chat through the OE Copilot agent, Teams through TeamsRelay `/mcp`, Slack through its Web API. Clients hold one bearer token; every backend credential stays on the server.

The server signs nothing in and stores no token on disk; the one file it writes is the list of scheduled mails. OE Copilot owns sign-in and renewal of every mailbox and Google grant, TeamsRelay owns the Teams sessions, the OE autologin keeps the Slack session in the slackcli workspace store.

Rust (`src/`), since 2026-11-14. It replaces the TypeScript server, kept in `ts/` as the reference it was checked against: same tools, input schemas (`src/tools.json` is the TypeScript `tools/list`), validation messages, resource handles and answers. One static binary in a `FROM scratch` image, under 1 MiB of memory at rest (the TypeScript server used 125 to 220 MiB).

```text
MCP client --HTTPS, Bearer MCP_HTTP_TOKEN--> TeamsRelay Caddy --> communication-mcp:8190/mcp
  communication-mcp --> agent:8180 (OE Copilot: token broker, Gmail and Google Chat API) --> Outlook REST, Google
  communication-mcp --> webapp:8090/mcp (TeamsRelay, its MCP_TOKEN) --> Teams
  communication-mcp --> webapp:8090/api/mail (the same) --> relay on a PC --> Outlook REST, with the sign-in of that PC
  communication-mcp --> https://<workspace>.slack.com/api (session from /slackcli/workspaces.json) --> Slack
```

## Remote server

Streamable HTTP, stateless, as the TypeScript SDK 2.4 served 2025-era clients: every POST is one exchange, requests are answered on an SSE stream (one event per answer, a `: keepalive` comment every 15 s), notifications and responses get 202.

Dual-era: a request whose `_meta` names `2026-07-28` is served by that revision (`src/mcp.rs`). `server/discover` advertises tools, resources and the skills extension (`io.modelcontextprotocol/skills`); results carry `resultType` and `serverInfo` in `_meta`, lists and reads `ttlMs` 300000 and `cacheScope: private`. One request per POST. Before it runs: an unsupported version is 400 `-32022`, an `MCP-Protocol-Version`, `Mcp-Method` or `Mcp-Name` header that disagrees with the body is 400 `-32020`, an unknown method is 404 `-32601`, all as plain JSON. A mirrored header the client leaves out is let through (nothing in front routes on them). Anything else, `initialize` included, gets the 2025-era answers.

Skills: the guides in `src/skills/<name>/SKILL.md` (`accounts`, `mail-sweep`, `safe-send`, `chats`) are built into the binary (`src/skills.rs`) and served by `skills/list`, `skills/get` and `resources/read` as `skill://<name>/SKILL.md`, each manifest computed from the bytes served. 2025-era clients see them through `resources/list` and `resources/read`. A new skill is a directory there plus a line in `FILES`. Claude Code shows them as `communication:<name>` (v2.1.331 or later). `npx @modelcontextprotocol/inspector --cli <url>/mcp --protocol-era modern --header "Authorization: Bearer <token>" --method skills/list --verify` checks digests and frontmatter.

| Path | Answer |
|---|---|
| `POST /mcp` | MCP. Needs `Authorization: Bearer <MCP_HTTP_TOKEN>` (constant-time compare), a `Host` listed in `MCP_HTTP_HOSTS` (421 otherwise: DNS rebinding), no `Origin` header (403: no browser callers), body up to 40 MiB (413; a tool call with 5 files at the 6,000,000-character cap is ~31.7 MB), `Content-Type: application/json` (415), `Accept` with both `application/json` and `text/event-stream` (406) |
| `GET`, `DELETE /mcp` | 405 `Method not allowed.`: no sessions |
| `GET /healthz` | `{"ok":true}`, no auth, no backend call |
| `/everflow/*` | Read-only routes for Everflow, `Authorization: Bearer <EVERFLOW_TOKEN>`; see "Everflow" |
| `POST /relay/calendar` | One calendar read of a mailbox on a relay, for the OE Copilot agent: `Authorization: Bearer <OUTLOOK_MCP_BROKER_KEY>`, body and answer as its `/api/communication/read`, paths under `me/calendars` and `me/calendarview`. From the container network only: 404 with `X-Forwarded-For` |
| `GET /files/<ticket>` | One attachment through a download link (see "Download links"): no bearer, same `Host` and `Origin` rules as `/mcp`. 404 unknown link, 410 expired, 400 `{code, message}` for a tool error, 502 provider failure |
| `PUT /files/<ticket>` | One file of any size for a Teams chat through an upload link (see "Upload links"): the same `Host` and `Origin` rules, no bearer. 200 the receipt of `chat_send`, 202 `PENDING`, 409 `NOT_SENT` or `LINK_USED`, 410 expired, 404 unknown link, 502 `PROVIDER_ERROR`; errors as `{code, message}` |

| Variable | Default | Meaning |
|---|---|---|
| `MCP_HTTP_TOKEN` | | Client bearer token, at least 32 characters |
| `EVERFLOW_TOKEN` | | Bearer of `/everflow/*`, at least 32 characters, different from `MCP_HTTP_TOKEN`; unset = those routes answer 404 |
| `MCP_HTTP_HOSTS` | | Comma-separated `Host` values accepted on `/mcp` |
| `OUTLOOK_MCP_BROKER_URL` | | OE Copilot token broker (`http://agent:8180/api/token-posta`); Gmail and Google Chat go to the same origin |
| `OUTLOOK_MCP_BROKER_KEY` | | Agent `API_KEY` |
| `OUTLOOK_MCP_TEAMS_URL`, `OUTLOOK_MCP_TEAMS_TOKEN` | | TeamsRelay `/mcp` and its `MCP_TOKEN`; empty URL = no Teams |
| `OUTLOOK_MCP_CALENDAR_URL` | `http://gateway:3000` | OE Copilot calendar gateway of `/everflow/calls`, reached with `OUTLOOK_MCP_BROKER_KEY` (the gateway's `AGENTE_CHIAVE`); an invalid address turns that route off |
| `SLACK_WORKSPACES` | `/slackcli/workspaces.json` (image) | slackcli workspace store; unset = no Slack |
| `COMMUNICATION_ID_KEY` | | Key of the resource handles; compose sets it to `MCP_HTTP_TOKEN`, so handles survive restarts |
| `MCP_PUBLIC_URL` | `https://<first non-loopback MCP_HTTP_HOSTS name>/communication` | Public base of the download and upload links |
| `SCHEDULE_FILE` | `/state/scheduled.json` (image) | The scheduled mails, on the volume `communication-mcp_state`; unset or unreadable = scheduling off (`SCHEDULE_UNAVAILABLE`), the rest works |
| `PORT` | `8190` | Listen port |
| `BIND_HOST` | `127.0.0.1` (`0.0.0.0` in the image) | Listen address |

Backend addresses that receive a credential must be https, or plain http to loopback or to a single-label container name. No redirect is followed with a credential. The Outlook API address is fixed in the code: a broker answer or a pagination link cannot send a token anywhere else.

`communication-mcp --health` asks the running server for `/healthz` (the container healthcheck: the image has no shell and no curl).

### Deployment

`compose.yml`, on the host of OE Copilot and TeamsRelay (`oe-vm`, `/opt/communication-mcp`). The container joins `oe-copilot_default` and `teamsrelay_default`, reaches `agent:8180` and `webapp:8090` there, mounts `/opt/communication-mcp-state/slackcli` read-only at `/slackcli`, and listens on `127.0.0.1:8190` only. A push on `main` touching `mcp/**` deploys it (`.github/workflows/mcp.yml`: rsync, `.env` from the `mcp` environment, `docker compose up -d --build mcp` in the one compose project of oe-vm (`deploy/stack/README.md`), health check, rollback to the previous tree on failure). The first build compiles the dependencies (a few minutes); BuildKit cache mounts keep later builds incremental.

Public address: a path on the TeamsRelay name, `/communication/*`, which the TeamsRelay Caddy strips; `MCP_HTTP_HOSTS` lists that name.

Client registration, OpenCode (`opencode.jsonc`):

```jsonc
"mcp": {
  "communication": {
    "type": "remote",
    "url": "https://teams.example.com/communication/mcp",
    "headers": { "Authorization": "Bearer {env:COMMUNICATION_MCP_TOKEN}" }
  }
}
```

Claude Code: `claude mcp add --transport http --scope user communication https://teams.example.com/communication/mcp --header "Authorization: Bearer <token>"`.

### Everflow

Everflow reads every source it takes from this host through five routes, with one read-only token (`src/everflow.rs`). `EVERFLOW_TOKEN` opens only these routes and `MCP_HTTP_TOKEN` never does; `Host` and `Origin` rules are those of `/mcp`. The routes forward the requests Everflow already speaks, so its parsers see the same bodies as before.

| Route | Request | Answer |
|---|---|---|
| `POST /everflow/agent` | `{"requests": [{"path", "body"?}]}`, at most 100. Paths: `/api/communication/accounts` (no body), `/api/communication/read`, `/api/communication/gmail/read`, `/api/communication/gchat/read` (object body). Anything else: 400 before any call | `{"responses": [{"status", "body"}]}` in request order: the agent's status and body as text; agent unreachable = 502 for that request |
| `POST /everflow/slack` | `{"workspace": "T...", "requests": [{"method", "params"?}]}`, at most 100, string params, never a `token` param (400). Methods: `auth.test`, `client.counts`, `subscriptions.thread.getView`, `conversations.history`, `conversations.replies`, `conversations.info`, `users.info`. Unknown workspace: 404; a workspace whose stored session cannot be used: 502 `slack session unusable` | The same shape, Slack's status and body; the session comes from the slackcli store, through the Slack limiter, no retry |
| `GET /everflow/teams?since=<ms>&max_rows=<n>` | `max_rows` 1 to 100000 | TeamsRelay `GET /api/everflow/saved` with its `MCP_TOKEN`, body unchanged on 200; any other status or no answer = 502 `{"error"}` |
| `GET /everflow/teams/attachment?slot=<n>&chat=<name>&mid=<id>&index=<n>` | `slot` and `mid` digits, `chat` as saved (1 to 400 characters), `index` 1 to 1000: the images of the message first, then its files, as `get_attachment`. Anything else: 400 before any call | TeamsRelay `GET /api/everflow/attachment` with its `MCP_TOKEN`. 200: the bytes, with `content-type` and `content-disposition` (`inline; filename*=UTF-8''<name>`). 404 (no such account, message or index), 409 (cannot be given now: account without a browser, download still queued, image not saved yet) and 413 (over 20 MB): the relay's `{"error"}`. Any other status or no answer = 502 `{"error"}`; above 20 MiB = 507 |
| `GET /everflow/calls?from=<iso>&to=<iso>` | Both ISO date-times, 1 to 64 characters; missing: 400 before any call. The calendar checks the range (at most 31 days) | The calendar gateway's `GET /api/chiamate-preparate?da=&a=` with `OUTLOOK_MCP_BROKER_KEY`: the calls flagged with "Prepara call", `{"completo", "chiamate": [...]}`, body unchanged on 200; any other status or no answer = 502 `{"error"}` |

A mailbox on a relay (below) is in the agent's list and answered in its place, in the same shape, so Everflow needs its address in `accounts` and nothing else. Its reads run together, 25 seconds at most, apart from the agent's. PC off: status `errore` in the list, 503 on a read; sign-in ended: 409. Everflow then marks that mailbox failed, reads the others and goes back to where it was once the PC answers.

An answer above 64 MiB stops the call with 507 `{"error":"answer too large"}` (Everflow: `<source>.result-limit`), never a cut body. A backend that is off (no Teams, no Slack, no agent, no calendar address) answers 404 on its route.

### Mailboxes on a relay

`src/relayed.rs`. A mailbox whose Microsoft sign-in works only on a PC with a Teams relay (`teams-relay/README.md`, "Mail through the relay") is an `outlook:<address>` account like the others: `Outlook::request` is the one place that chooses between the token broker and the relay, so every mail tool, the form, receipts, scheduled mail, attachments, download links and calendar reads work on it. No setting: the address and token of TeamsRelay are those of the Teams tools.

- A mailbox the OE Copilot agent lists, with a working sign-in or not, is never taken from a relay. While the agent has never answered since the start, no relayed mailbox is served.
- `status` in `communication_accounts`: `ok`, `offline`, `signin`, `failed`, with `message`. The list is kept 5 seconds.
- `MAILBOX_OFFLINE` (PC off, not connected, or TeamsRelay down) and `MAILBOX_SIGN_IN`: Outlook was not asked. A connection lost with a request open is `PROVIDER_ERROR`, outcome unknown.
- A scheduled mail due while the PC is off goes if it is back within the hour, as after any outage.

## Unified contract

Tools: `communication_accounts`, `email_folders|list|search|read|thread|send|reply|reply_all|forward|draft_update|draft_send|draft_delete|scheduled_list|scheduled_cancel|manage|attachments|attachment`, `chat_list|search|read|send|edit|delete|react|attachment`, `calendar_list`, `calendar_events`. Every data operation requires an exact `account_id` from the inventory. Resource ids are signed handles bound to one account and one kind; native ids cannot be substituted. Unsupported operations return `UNSUPPORTED_CAPABILITY`. No write is retried after an ambiguous transport failure.

Mail compose, same schema for Outlook and Gmail: `email_send` (to, cc, bcc, reply_to, files, draft; HTML body when the text looks like HTML), `email_reply` and `email_reply_all` (thread kept, original quoted, to/cc added to the original recipients), `email_forward` (comment, original attachments kept), `email_draft_update` (recipient lists replace, text replaces the author part and keeps the quote, files added), `email_draft_send`, `email_draft_delete`. `email_send.message_id` is the old reply path (recipients replace the original ones, no quote).

### Approval and receipt

`src/approval.rs`. A call that would send a mail (`email_send`, `email_reply`, `email_reply_all`, `email_forward` without `draft: true`, `email_draft_send`) answers `resultType: input_required` with a form (`elicitation/create`, MCP 2026-07-28). The client shows it and repeats the call with `inputResponses` and `requestState`. Chat messages go without a form. Only `action: accept` with `decision: send`, `send_hour` or a valid `time` after `send_time` sends: OpenCode accepts a form without fields by itself, so an accept alone is no yes.

- The text is in the form's `message` and again in the description of its first field, escaped as Markdown: OpenChamber draws only the fields.
- A mail is saved as a draft first and read back from the mailbox for the form; the yes sends that draft. A no deletes a draft the call itself saved.
- `send_hour` also lets the same OpenCode session (`_meta["ai.opencode/sessionID"]`) send mail for one hour without a form, from any mailbox. `send_time` opens a second page (another `input_required` round) where the user types the time: a whole number and `m`, `h` or `d`, at most 7 days; anything else asks again and nothing goes meanwhile. Both choices are offered only when the client names its session. Kept in memory: a restart asks again.
- `requestState` is signed with the handle key and holds the tool, a digest of the arguments, the draft and a digest of its content, a nonce and an expiry (12 hours). A draft that changed meanwhile is shown again. Each state sends once; the used ones are kept in memory, so a restart forgets them.
- A client that does not declare form elicitation in the request, 2025-era clients included, gets `APPROVAL_UNAVAILABLE` and nothing is sent.
- The gate stops mistakes, not a hostile holder of `MCP_HTTP_TOKEN`: whoever holds the token can answer its own form.

The answer is a receipt: `status` (`confirmed`, `unconfirmed`, `partial` for a burst), `sent_at`, `message_id`, `text_matches`, for mail also subject, recipients, file names and `no_form_until` while the hour runs. Outlook: the message with the draft's Message-ID, looked up in Sent for up to 15 seconds. Gmail: the sent message, once labelled `SENT`. Teams, Slack and Google Chat: the message in the provider's own answer.

### Scheduled mail

`src/schedule.rs`. `send_at` on `email_send`, `email_reply`, `email_reply_all`, `email_forward` and `email_draft_send`: a local date and time in Italian time, or one with an offset, at most a year ahead. The form shows the time in full; the yes schedules the draft it shows and the receipt says `scheduled`. A yes more than five minutes after the time schedules nothing (`SCHEDULE_PASSED`).

- Both providers go this way, since the Gmail API has no scheduled send. The mail waits as a draft in its mailbox; `SCHEDULE_FILE` holds account, draft handle, time, subject, recipients and a digest of what was approved, never the text. It is written before a change counts and survives a deploy.
- Every five seconds the server sends what is due, by the path of any approved mail. A failure is tried again every minute for an hour, and a mail due while the server was down goes when it is back, within the same hour.
- Not sent: a draft whose recipients, subject, own text or file names changed after the yes, or one more than an hour late. It stays in Drafts and the mailbox gets a note, `Not sent: <subject>`, from itself.
- A draft deleted or sent by hand is over, without a note. `email_scheduled_cancel` keeps the draft. `email_draft_update` on a scheduled draft is refused (`SCHEDULED`).
- A finished mail stays in `email_scheduled_list` for 7 days. A new `MCP_HTTP_TOKEN` makes the saved handles unreadable: the mails waiting then are not sent.

Outlook files: under 3,000,000 bytes in one POST on `attachments`; from there up to Outlook's 150 MB, through an upload session (`attachments/createUploadSession`, then PUT ranges of 3 MiB to its pre-authenticated `UploadUrl`, no token, until 201). A new message whose files reach 3,000,000 bytes in total is built as a draft, its files attached one by one, then sent (`sendmail` carries them inline in one request; with the approval every mail goes as a draft anyway). A draft this call made is deleted when a later step fails. An Outlook refusal is the tool error `PROVIDER_ERROR` with Outlook's status, error code and message (`Outlook answered 413 on POST me/messages/{id}/attachments: ErrorX: ...`).

Outlook lists follow same-collection pagination links (at most 20 pages) and report `has_more`, `incomplete` and `stop_reason`. Teams reads its saved chat window: no search, no threads. Google Chat search scans recent topics.

### Download links

`email_attachment` and `chat_attachment` take `download: true`: the answer is `{download_url, expires_at}` in place of the bytes, at once, so the bytes never pass through the model. The client saves the file with `curl -fsSL -o <file> <url>`. The link works ten minutes, with no token: it is the tool call itself, signed with the handle key and its expiry (`src/files.rs`, `identity::ticket`). The server keeps nothing; the GET fetches the attachment from the provider and answers it with its type and, when the provider gives it, its name. Outlook attached items and links have no file (`NO_FILE`); Teams gives one attachment per link, `index` picks it.

### Upload links

`chat_send` on a Teams account takes `upload: "<file name>"`, with `text` as the optional caption, for a file too large to pass through the model (about 1 MB and up). Nothing is sent by that call: it answers `{upload_url, expires_at}`, and `curl -sS --fail-with-body -T <file> "<upload_url>"` sends the file and prints the receipt of `chat_send`, or `{code, message}`. `--fail-with-body` (curl 7.76) keeps the reason that `-f` alone would drop. The MCP passes the body to TeamsRelay as it arrives (`PUT /api/everflow/file`), TeamsRelay writes it to disk, and neither holds it in memory or caps its size; TeamsRelay keeps 5 GB of its disk free.

The link is signed like a download link but is its own kind, takes one upload, and the upload must start within ten minutes. The call behind it is kept in memory, so a restart voids the links given. An upload cut half way sends nothing and uses the link up. The answer waits as long as TeamsRelay's agent gives the file, 100 seconds and one more per megabyte (two for an account on a relay, where it moves twice); past that it is `PENDING`. Uploads are not paced, and always go through OneDrive, images too.

Slack: the calls slackcli 0.19.1 made, from the same workspace store (browser session: `xoxc` token and `d` cookie, sent only to the https `*.slack.com` workspace origin), with its pacing (two calls at a time, 200 ms between starts) and retries (a 429 for any call, a 5xx or network failure for reads only). Answers keep the slackcli `--json` shapes. Edit and delete check that the message is the user's own.

## Differences from the TypeScript server

- No local mode: no stdio entry, no SSH or service-gateway token source, no local file attachments. `ts/` still has them.
- Slack without the slackcli subprocess: a failed Slack call reads `Slack request failed; write outcome may be unknown`; an uploaded file keeps its name (slackcli saw it as `0-<name>`).
- `serverInfo.version` is `5.0.0`.
- Outlook upload sessions for files of 3 MB or more, a 40 MiB body limit (4 MiB there), and Outlook's status and message in its tool errors exist only here.
- Download links (`download` on `email_attachment` and `chat_attachment`, `GET /files/*`) exist only here.
- Upload links (`upload` on a Teams `chat_send`, `PUT /files/*`) exist only here.
- The 2026-07-28 protocol revision, skills, resources, the approval form, the receipts and scheduled mail exist only here. The descriptions of the sending tools say so; the others match (`NOTES` in `ts/src/communication.ts`).
- `chat_send` with `files` on a Teams account exists only here (the TypeScript server answers `UNSUPPORTED_CAPABILITY`): the TeamsRelay `send_message` tool gets `files` and the optional caption `text`, and waits for it up to 100 seconds, on a relay two more for each megabyte (`FILES_TIMEOUT` is 220 seconds). The relay sends the files through the OneDrive of the account, with its own Teams sign-in and nothing to set up, shared read-only with the people in the chat at the moment of sending (a member added later cannot open the file); one PNG, JPEG, GIF or WebP file with an `image/*` type goes inline instead. `message_id` and `mentions` with files are `INVALID_INPUT`. A relay error `files-<reason>: <sentence>` (13 reasons, the optional ` (<detail>)` kept) is `NOT_SENT` (`files-no-grant`: Microsoft gave the account no file access), except `files-unknown` (the message may have posted), which is `PROVIDER_ERROR`; `status: pending` stays `PENDING`; any other relay error is `Teams request failed`. Nothing is retried and no text is sent in place of a file. The limits (5 files, 6,000,000 base64 characters each) and the typing pace (the caption only) are unchanged.

## Checks

`scripts/check.sh mcp` runs `cargo test --locked` (unit tests, and `tests/server.rs`: the whole server over HTTP against fake broker, Outlook, agent, TeamsRelay and Slack; `tests/relayed.rs`: the mailboxes on a relay) and the TypeScript suite in `ts/`; `--docker` builds the image. Cargo in a Linux Rust image or WSL: the Windows GNU toolchain has no C compiler for ring.

`scripts/relay-mail-e2e/run.mjs` runs the mail of a relay end to end on a Windows PC with WSL: the real relay, web app, MCP and calendar agent, a fake Microsoft, Everflow's own mail source as reader.
