# TeamsRelay

Self-hosted bridge that mirrors Microsoft Teams chats to a phone web app with push notifications, for your own accounts. Not affiliated with Microsoft.

## Requirements

- Server: Linux with Docker Compose, a DNS name, ports 80 and 443.
- Local relay: Node 24+ and Chrome or Edge.

## Server (Docker Compose)

```bash
cp .env.example .env            # DOMAIN, BETTER_AUTH_SECRET, ADMIN_EMAIL, ADMIN_PASSWORD
docker run --rm -v "$PWD:/w" -w /w node:24-slim node app/scripts/gen-vapid.mjs vapid
docker compose up -d --build
```

Then open `https://<DOMAIN>` and sign in as `ADMIN_EMAIL`.

## Copying messages

- In the server web app, use **Copy message** from the desktop menu or touch actions. Selecting message text and pressing `Ctrl+C` copies the complete selected messages in conversation order.
- Copies use the Teams Supercopy layout: chat name, `[YYYY-MM-DD HH:mm] Author`, message text and `> in reply to Author: quote`. Times follow the device timezone. Quotes retain the author and text available in the saved message.
- The clipboard contains plain text and HTML. Supported browsers embed available original images in the HTML; plain text uses numbered image markers and attachment names. Unavailable images are labelled. Browsers without rich clipboard support copy text only.
- `Ctrl+Shift+C` or holding Shift during the browser's Copy action preserves the original selection. Composer text and selections extending outside the message feed are left unchanged.

## MCP for AI clients

`https://<DOMAIN>/mcp` (Streamable HTTP) gives an AI client the Teams accounts of a user. Two ways in:

- `Authorization: Bearer <MCP_TOKEN>` from `.env`: acts as `ADMIN_EMAIL`.
- OAuth: the client signs in to the app and asks the consent; revoke it in Settings, AI clients. It also gets the browser of the user's relays.

```bash
claude mcp add --scope user --transport http teamsrelay https://<DOMAIN>/mcp --header "Authorization: Bearer <MCP_TOKEN>"
```

| Tool | What it does |
|---|---|
| `list_accounts` | Accounts of the user: slot, name, Teams state, unread chats |
| `list_chats` | Chat list as Teams shows it |
| `read_chat` | Saved messages of a chat: id, author, text, quote, reactions, images, files |
| `refresh_chat` | Opens the chat in Teams, then reads it (marks it read) |
| `list_activity` | Activity feed |
| `send_message` | Text, reply with quote (`reply_to`), people tagged (`mentions`), image in base64 with caption, up to 5 files (`files`: name, mime type, base64, 10 MB each; an account with its own light sign-in, or a relay with `RELAY_ENGINE=node`, stored in the sender's OneDrive and shared with the members of the chat; waits up to 100 s, on a relay two more for each MB; a failure answers `files-<reason>: <sentence>`). One PNG, JPEG, GIF or WebP goes inline |
| `react_message` | `like`, `heart`, `laugh`, `surprised`, `cry`, `angry`, or an emoji already under the message; your own is taken away |
| `edit_message`, `delete_message`, `undo_delete` | On your own messages |
| `get_attachment` | Images of a message inline, text files as text, other files up to 8 MB as resources; SharePoint files downloaded with the Teams session |

One MCP for Teams, mail and calendars: the Outlook-MCP remote server (repo `Aptul9/Outlook-MCP`, `ts/compose.yml`) runs on the same host, joins this compose network as `communication-mcp`, forwards these tools as `teams_*`, and answers at `https://<DOMAIN>/communication/mcp` with its own bearer token.

`chat` is the name as `list_chats` gives it, `message_id` the id of `read_chat`, `account` the slot (default: the first). The write tools queue the same command as the app and wait up to 45 s for Teams to show it, 100 s for a message with files. Shared accounts cannot download SharePoint files.

## OneDrive for files sent to Teams

Sending a file to a chat from an account without a browser uses the account's own OneDrive, reached with the Teams sign-in the account already has, redeemed for Microsoft Graph as Teams web does. There is nothing to set up or to connect. A tenant that gives that sign-in no file access refuses the send (`no-grant`, or `policy` for a refusal of the drive itself), and the Teams sign-in stays as it is.

Sending a file:

- File send is available for an account with its own light sign-in (no browser, not a shared account), and for an account on another computer whose relay runs `RELAY_ENGINE=node` ("Files through the relay" below). The attach button of any other account takes images only and says why.
- The phone app sends one file at a time, of any size: the server writes it to its disk as it arrives and refuses it only when less than 5 GB would stay free. The app shows a percentage (first half the upload to the server, second half to OneDrive) and follows the command while it moves. The relay MCP sends up to 5 files of 10 MB each and waits 100 s. The phone shows a file name with at most 150 UTF-16 units and keeps its extension.
- One PNG, JPEG, GIF or WebP stays an inline image through the existing image path and needs no OneDrive. The picker still offers images, and an image refused as inline is not turned into a file send.
- The account must be identified for the sign-in in use: after another sign-in of the same slot a send is refused with `binding` / `account unknown` until the next read of the chat list identifies the account again.
- The work before the message has 80 s plus the time of the files at 1 MB/s, the message 15 s and the cleanup after a failure 20 s. A send that fails or reaches its deadline before the message removes only the items it made, within the cleanup budget, and only then reports the result. A command with no verdict 105 s after it last moved is shown as not confirmed: check the chat before sending again, nothing is retried. A message whose answer did not arrive may have been posted and its files stay in OneDrive.
- A command that waited more than 120 s for the agent ends as failed without running, and the files staged for it are deleted. What waits behind a file going up, a text of the same chat included, does not count as waiting for the agent.
- A file received, of any size, downloads on every account but a shared one. An account without a browser fetches it from Microsoft Graph in 8 MB ranges straight to its files folder, one download after another, and the file card shows the percentage.
- A slot that stops while a command runs leaves it as unconfirmed: it is not run again and its result is never replayed. The same holds for a round of any other command that was running; the round is dropped, not completed later.
- The automated proof of this feature is offline: the unit tests and an end-to-end run against simulated Entra, Graph and Teams chat services. It does not show the behavior of the real Graph grant or of a real Teams chat.

## Local relay (one account, no server)

```bash
cd app && npm ci
npm run relay:setup             # writes relay.env and the API token
npm run relay:login             # sign in once
npm run relay                   # start
```

On a Windows PC the tray app in `windows/` brings the relay with it, runs it on a data folder, shows its state and updates both: `windows/README.md`.

### Rust engine (Windows)

`RELAY_ENGINE=rust` in `relay.env`: the engine of `app/webapp-rs` reads Teams and runs the commands and the calls, with no Teams window. The browser of the relay only renews the Microsoft sign-in, headless, half a day before it ends. Default `browser`; both work on the same `STATE_DIR`, one at a time.

```powershell
cd app/webapp-rs                # CMake on PATH, CMAKE_POLICY_VERSION_MINIMUM=3.5
cargo build --release --locked --bin teamsrelay-light --bin teamsrelay-calling
```

- The app of `windows/` brings both `.exe`. Without it: copy them from `target/release` to `app/dist`, or name their folder in `RELAY_ENGINE_DIR`.
- `relay.env` and `state/` are those of the working folder; `dist/`, `node_modules/`, `public/` and `src/local/web/` are found from `dist/relay.cjs`. The app can sit in a folder it cannot write to.
- `npm run relay:login` works while the relay runs: it stops its engine, waits for the sign-in and goes on with it.
- `RELAY_CALLS=0` leaves the calls to the other devices of the account. `LIGHT_POLL`: seconds between two reads of the chat list.
- `STATE_DIR/status.json` says what the relay is doing, with either engine: `state` is `connected`, `connecting`, `signin`, `offline` or `failed`; `busy` is true while a call rings or is in progress. It is written again at least every 30 s and removed when the relay stops.

### Files through the relay

A relay joined to a server sends and downloads files of any size, with `RELAY_ENGINE=node`. The other two engines send images only, and their downloads stop at 100 MB.

- The files go with the relay's own Teams sign-in (`STATE_DIR/light-token.json`), redeemed for Microsoft Graph as Teams web does. There is nothing else to sign in to, and no token goes to the server.
- The relay tells the server whether files can go (`send_files` in the state of the account), after a check of the grant against the account signed in, every half hour and after each refusal. Where Microsoft or the tenant refuses, the send is refused with `no-grant` or `policy`. No other way is tried. A relay of an earlier version says nothing and stays refused.
- Defender for Cloud Apps: when the browser of a sign-in, a renewal or `relay:login` meets its proxy (an address or a cookie under `mcas.ms` and the like), nothing is sent or downloaded (`mcas`) until a `relay:login` that does not meet it. Until a sign-in has looked, which is within 12 hours of an update or right after `relay:login`, files are refused too.
- Microsoft Edge can protect the session with no proxy to meet, so with `BROWSER_CHANNEL=msedge` files are off. To switch them on, open Teams with the account in Edge on that PC and click the lock icon in the address bar: a suitcase symbol means a protected session, leave them off; without it set `RELAY_FILES=1`, which overrides nothing the relay meets later and no refusal of Microsoft. `RELAY_FILES=0` switches files off with any browser.
- A send goes from the server to a file on the relay's disk, then to the account's OneDrive in ranges, then as one message: the percentage of the app covers both halves. A download goes from SharePoint (Graph gives the address) to the disk in 8 MB ranges, then to the server. Neither is ever whole in memory, and the relay keeps 5 GB of its disk free, like the server.
- A connection to the server that is cut goes on from the bytes already there (server to relay) or starts the file again (relay to server), up to 8 times in a row without a byte more. A file that is not moving for 105 s is shown as not confirmed, though it may still arrive.
- Syncs and the other chats go on meanwhile. `relay:login` does not stop a file on its way: it goes on without the browser, the account is checked again before each step, and another account ends the send and takes its files back. A stop of the relay leaves the command unconfirmed, never run again.
- The work before the message has 80 s plus the time of the files at 250 kB/s, for the upload line of a home.
- The copies on the relay go as soon as the command is over, whatever its end, and at the next start after a crash; the one of the server goes when the relay says the command is over.
- An attachment the owner asked for and still waits for has no size limit on the server but its free disk, and does not count in `RELAY_QUOTA_MB`. Everything else a relay sends keeps to that room: images 10 MB each, other files 100 MB each.

### Calls through the relay

With `RELAY_ENGINE=node`, joined to a server, the calls of the account ring in the app and are answered, placed, muted and ended there, with the sound in the app. A worker of its own does it (`calling/calling-live-host.mjs` beside `dist/`), a Node script the relay starts with its own Node.

- `npm run build:relay` puts its scripts in `calling/`, and the app of `windows/` brings them with `@roamhq/wrtc`, its binary for Windows, `opusscript` and `ws`. Without one of them, or with `RELAY_CALLS=0`, the relay does the rest as before and the app offers no calls. A line `calling:` at the start of its log says which.
- The worker also runs two pinned files of Teams. No package has them, they are Microsoft's: a relay with calls on fetches them from Microsoft into `STATE_DIR/calling` and checks their SHA-256. Until they are there calls stay off, with a line in the log, and it tries again after 1, 2, 4 minutes and so on, up to 30.
- `node dist/relay.cjs --check-calls` says in one line of JSON whether a PC can carry calls: the sound library with a tone from one end to the other, the two files (fetched into a temporary folder), and `media`, the ms the media relays of Teams took to answer on UDP 3478 to 3481 and TCP 443, `null` for no answer. Behind the public name some ports may never answer: one that does is enough. It needs no account and no `relay.env`, touches no state and can run beside a relay.
- The sound goes over a websocket of its own to the server (`/api/call/audio/socket`), with the token of the relay.
- **Join a meeting** shows once the worker says that it joins meetings. The account joins muted, with sound only. The server keeps a pasted link in its memory, for a minute at most, and gives it to the relay once; it is written nowhere.
- `npm run relay:login`, and a stop of the relay, end a call in progress. An answer, a call or a join older than 25 s, asked while the PC slept, is not run.

### Mail through the relay

An organization can refuse a Microsoft sign-in on the server and take it only on its own PC. The relay joined to a server then serves the mailbox of its account too: the communication MCP (`mcp/README.md`, "Mailboxes on a relay") reads and sends its mail and reads its calendars, with either engine.

- The sign-in stays on the PC. The hidden browser that signs in to Teams signs in to Outlook web in the same run (with `RELAY_ENGINE=browser`: a tab of the relay's browser, in the background); the refresh token is in `STATE_DIR/mail-token.json`, for 24 hours, renewed half a day ahead.
- The relay opens a websocket to the server (`/api/relay/mail/socket`, its own token). The server sends request descriptions; the relay checks each (`src/local/mail-rules.ts`), asks Outlook and sends back status and body. No token crosses it, nor the address of an attachment upload, which carries one: the server gets a name for it.
- Allowed: `me/...` of Outlook REST v2.0, mail read and written, calendars read only. Four requests at a time, 60 seconds each, 48 MiB an answer. The server checks the same rules first (`webapp-rs/src/mailhub.rs`); both are tested on `webapp-rs/src/mail-rules.json`.
- An account serves one mailbox, the first its relay names, and no mailbox another account serves. **New token** in the account's settings lets it name one again.
- On by default. `RELAY_MAIL=0` in `relay.env` turns it off. `mail` in `status.json`: `ok`, `off`, `signin` (relay:login), `failed` (Outlook or the server do not answer, or the server does not take the mailbox). It never changes `state`, which is Teams'.
- On the server, `/api/mail/accounts` and `/api/mail/request` are for the communication service on the container network, with `MCP_TOKEN`; Caddy answers 404 on them. Only the Rust web app has them. A relay from before this, or a server from before it, goes on without mail.

## Fleet (optional, multi-host)

```bash
cd app
npm run fleet:agent             # agent, from fleet.env (or fleet.config.json)
npm run fleet -- status all     # control hosts in fleet.hosts.json: exec | update | status
```

Each host's cmdapi tunnel claims the first free VM port from `vmPort` up to `vmPort + vmPortSpan - 1` (default 6). A host that wakes from sleep is back at once, on the next port, while the VM still holds its old session. `fleet` finds the host by trying that pool with the host's token (`span` in `fleet.hosts.json`), so keep the hosts' ports at least a span apart. The ssh component keeps one fixed port.

The agent logs one line per tunnel event, for example `fleet: tunnel cmdapi connected vm=oracle-vm port=8767`. Watch it with `npm run fleet:agent` in a terminal, or `npx pm2 logs teamsrelay-fleet` when pm2 runs it.

The VM needs `ClientAliveInterval 30` and `ClientAliveCountMax 3` in sshd, so a dead session clears in two to three minutes instead of two hours.

A host picks up a new agent with `npm run build:fleet-agent` and `npx pm2 restart teamsrelay-fleet`, run on the host: `fleet update` rebuilds and restarts the relay only.

## Development

```bash
cd app && npm ci
npm run dev                     # next dev on :8090
npm test
npm run typecheck
npm run lint
npm run build
```

Config: `.env.example` (server), `app/relay.env.example` (local relay), `app/fleet.env.example`, `app/fleet.config.example.json` and `app/fleet.hosts.example.json` (fleet).
