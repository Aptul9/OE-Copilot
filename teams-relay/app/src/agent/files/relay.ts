import type { Sender } from "./send";

// What a relay joined to a server moves files with (src/local/relay-files.ts, src/local/server-link.ts): one for the life
// of the relay. Its engine may stop and start again meanwhile (relay:login): a file on its way goes on.
export type RelayFiles = Sender & {
  link: FileLink;
  // Microsoft refused this account its files: looked at again now, not at the next check
  recheck(): void;
  // the file on its way to a chat, the attachment on its way to the server, and the commands that wait for one of them
  sending: { chat: string; done: Promise<void> } | null;
  downloading: Promise<void> | null;
  held: Set<number>;
};

// A refusal in the words the app shows
export class SaysNo extends Error {}

// onShare: how much of the file has moved, 0 to 1. Both go on after a connection that is cut.
export type FileLink = {
  // an upload of the app, whole in `target` once it returns
  fetchUpload(file: string, target: string, onShare: (share: number) => void): Promise<void>;
  // whether the server has this attachment
  hasFile(name: string): Promise<boolean>;
  storeFile(name: string, file: string, onShare: (share: number) => void): Promise<void>;
};
