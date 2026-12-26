// Why a file was not sent, the vocabulary of webapp-rs (src/agent/files/mod.rs), which has the sentence of each reason.
// Only unknown can have posted a message.
export type Reason =
  | "no-light"
  | "shared-account"
  | "mcas"
  | "no-grant"
  | "policy"
  | "no-drive"
  | "binding"
  | "recipients"
  | "share-denied"
  | "empty"
  | "upload"
  | "rejected"
  | "unknown";

// An HTTP status or a fixed word: the type keeps names, addresses and tokens out of what the app is told
export type Detail =
  | ""
  | `status ${number}`
  | `HTTP ${number}`
  | "account unknown"
  | "scope"
  | "session control"
  | "tenant"
  | "oid"
  | "client"
  | "drive gave no answer"
  | "no drive id"
  | "driveType"
  | "drive owner"
  | "empty"
  | "input"
  | "deadline"
  | "network"
  | "timeout"
  | "no room"
  | "not from the server"
  | "not-folder"
  | "folder"
  | "names"
  | "session"
  | "range"
  | "last-range"
  | "item"
  | "url"
  | "account"
  | "member"
  | "self"
  | "count"
  | "members"
  | "partial"
  | "chat-list"
  | "chat"
  | "changed"
  | "shape"
  | "type"
  | "link"
  | "permission"
  | "inherited"
  | "identities"
  | "identity"
  | "duplicate"
  | "extra"
  | "missing";

export class FileFail extends Error {
  constructor(
    readonly reason: Reason,
    readonly detail: Detail,
  ) {
    super(detail ? `${reason}: ${detail}` : reason);
  }
}
