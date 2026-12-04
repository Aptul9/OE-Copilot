# chat_send: reliable ack and human pacing

Date: 2026-12-04. Components: communication MCP (`mcp/src`, Rust) and TeamsRelay (`teams-relay/app`).

## Why

1. After every `chat_send` the agents read the chat again to check the message went out. That is one extra tool call and a chat's worth of tokens per message. The send answer should be the proof.
2. When the agent sends several messages in a row to the same person, they leave seconds apart. Nobody types that fast, so the account looks automated. Messages in a burst must be spaced by a delay that grows with their length.

## Goals

- `chat_send` answers with the message as the provider stored it (id, time, text), on Teams, Slack and Google Chat, so the agent never needs a read to confirm a send.
- When Teams cannot confirm at once, the relay checks for the message itself before answering, instead of telling the agent to read the chat.
- Consecutive sends to the same conversation are spaced by a typing delay, capped at 30 s.
- One `chat_send` call can carry a burst of up to 5 messages, sent in order with the delay between them.

## Non-goals

- No delay on the first message of a reply (customer writes, agent answers: goes out at once).
- No pacing for email, edits, reactions or deletes.
- No background queue: the call waits out the delay and answers once the message is out.
- No change to the TypeScript server in `mcp/ts/` (reference only, not deployed).

## Anti-goals

- A message sent twice. A retry after a partial batch must never resend what already went.
- A batch that keeps sending after the user stopped the agent.
- Messages to one conversation going out of order.
- A delay that blocks sends to other conversations.

## Approaches considered

- **A. Single sends, paced in the MCP.** Smallest; a burst is N tool calls, each waiting.
- **B. A plus a `messages` list on `chat_send`.** One call per burst, order guaranteed, one answer with an ack per message. Long calls (up to about 2.5 min).
- **Queue in the background, answer at once.** Rejected: the ack becomes a promise and the agent would read the chat again to check it, which is what point 1 removes.

**Chosen: B** (user's choice). Single sends keep working and are paced the same way.

## Design

### 1. Pacing (Rust MCP)

- State in `Communication` (one instance, held by `Arc<App>`): per key `(account_id, native conversation id)`, the instant the last send there finished, and an async mutex.
- Before a send to a key, take its mutex, then wait `max(0, typing(text) − elapsed since last send to that key)`. No previous send in memory = no wait. After the send, record the instant. Release.
- `typing(text) = 2 s + chars / 5 per second`, ±20 % random, capped at 30 s. For a file-only message, count only the caption text.
- Applies to `chat_send` on every chat provider (Teams, Slack, Google Chat), single or batch. Different keys never wait on each other.
- State is in memory only: lost on restart (no wait after a restart is fine). Entries older than the cap can be pruned.
- Only our own sends are tracked (builder's call, user to confirm): if the other person answers inside the window and the agent replies, that reply still waits `typing − elapsed`. Resetting on incoming messages would couple reads and sends on three providers for a wait of at most 30 s.
- Tests must not sleep: the constants (base, chars per second, jitter, cap) are configurable so the test suite runs them at zero or near zero.

### 2. Batch: `messages` on `chat_send`

- New optional input `messages`: array of 1 to 5 strings, each 1 to 20000 characters.
- Exactly one of `text`/`files` or `messages`. `messages` is refused together with `text`, `files`, `message_id` and `mentions` (`INVALID_INPUT`). `thread_id` is allowed: every message goes to that thread.
- Sent in order, each through the same path as a single send, with the pacing above between them.
- Stops at the first failure. Answer: `sent` (one ack per message that went out, in order) and, on a failure, `failed: {index, code, message}` and `not_sent` (the indexes after it). A failed message whose outcome is unknown says so in `failed`, as single sends do today (`PROVIDER_ERROR` = outcome unknown).
- A cut call stops the batch (user's choice: they need to be able to stop it by force). When the client goes away (the user stops the agent, a client timeout, a network drop) or the MCP restarts, nothing more is sent: a pacing wait in progress ends, the next message never starts. A send already handed to the provider is not taken back. The agent gets no answer; the skill says to read the chat before trying again and to resend only what is missing. `http.rs` already drops running calls when the client goes away; the pacing wait must be a cancellable await so it ends with them.
- Teams `pending` (the relay agent did not pick the command up within 45 s, it may still run within 120 s) stops the batch: `failed` with code `PENDING`, outcome unknown, the rest in `not_sent`. The skill says to wait and read the chat before sending anything else there, so a late message cannot land after the rest. A single send answers the same way. (Design-review call.)
- A failure known to have sent nothing (the relay refused before queueing: no such chat, agent not running, invalid input) is reported as `NOT_SENT`, safe to retry; everything else stays `PROVIDER_ERROR`, outcome unknown. This needs the relay to mark its pre-queue refusals in a machine-readable way and `teams.rs` to map them. (Design-review call.)
- The schema change goes in `mcp/src/tools.json` and the validation in `schema.rs`; the README "Differences from the TypeScript server" lists it.

### 3. Ack on every provider

Every successful `chat_send` answer carries `message: {id, time, text}`: `id` is the `chat_message` handle (usable by edit, delete, react), `time` ISO 8601, `text` as sent. Existing fields stay.

- Slack: built from the `chat.postMessage` answer (`ts`, channel).
- Google Chat: from the agent's write answer.
- Teams: see 4.
- File sends (Slack, Google Chat): the ack carries what the provider answers and may lack `id` and `time` (Slack's upload returns file ids, not a message `ts`; the Google agent in `calendar/server/agente-rs` is out of scope). Text sends are the ones that must carry the full ack. (Design-review call.)

### 4. Teams: the real id, and the relay's own recheck

Today the fast path (`chatsvc.ts` `sendTextMessage`, `replyTextMessage`, `sendMentionsMessage`, `sendImageMessage`) gets the message id from Teams and drops it (`actions.ts` answers only `"sent"`), and `outcome()` in `lib/mcp/tools.ts` answers the last own message of the saved chat, which can be an older one or none. When the agent answers `unconfirmed`, `run()` maps it to failed and the tool tells the agent to read the chat.

Changes:

- The send actions return the message id alongside the result, on the fast path and, where the page can give it, on the DOM path. The send handlers (`agent/commands/send.ts`, `reply.ts`, `send-mentions.ts`, `send-image.ts`, and the light agent's `agent/light/commands.ts`) store it as the command result (`cmd_result:<id>`, as `download` does).
- `outcome()` looks the message up by that id. Found in the saved chat: answer it. Not saved yet: answer the ack built from the send (id, time from the id, text sent) with `saved: false`. No id at all: the old lookup, but only an own message newer than the moment the command was queued and with the same text.
- `unconfirmed`: before answering, the relay looks for an own message with the same text newer than the queue time, in the saved chat, for up to about 10 s. Found: answer it as confirmed. Not found: the error says the outcome is unknown and not to resend blindly (as now), so the agent only reads in that rare case.

### 5. Skills and descriptions

- `chat_send` description and the `chats` and `safe-send` skills: the answer is the proof of sending, no read needed after a send; `messages` sends a burst; the user approves the whole list before the call; after a partial batch, resend only `not_sent`.

## Constraints

- Teams drops a command queued more than 120 s (`COMMAND_MAX_AGE`); pacing happens in the MCP before the command is queued, so it does not count against that.
- A 5-message batch can take about 2.5 min in one tool call. The SSE keepalive (15 s) keeps the connection open; the client tool timeouts must allow it (see "Left to the builder").
- A push on `main` touching `mcp/**` deploys the MCP; TeamsRelay has its own deploy workflow. Nothing is pushed without the user's OK.
- Checks: `scripts/check.sh mcp` (cargo tests in a Linux Rust image or WSL, plus `ts/`) and the TeamsRelay test suite.

## Left to the builder

- Data structure and pruning for the pacing state; how the constants are made configurable for tests.
- Exact field names of the batch answer beyond those above.
- Whether Teams `OriginalArrivalTime` equals the `mid` the agent saves (it should: Teams ids are the message milliseconds); if not, the `saved: false` ack covers it.
- Checking that Claude Code and OpenCode tool timeouts allow a 2.5-minute call, and documenting the setting in the README if a default is lower.
