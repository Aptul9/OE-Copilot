import type { AgentHealth } from "@/shared/slot-db/state";
import type { Config } from "../config";
import type { RelayFiles } from "../files/relay";
import type { NewMessageDetector } from "../logic/new-messages";
import type { Media } from "../media";
import type { Notify } from "../push/notifier";
import type { SlotStore } from "../store/slot-store";
import type { LightApi, Person } from "./api";
import type { StatusCollector } from "./status";
import type { LightToken } from "./token";

// What the light agent (an account with no browser of its own) works with
export type Light = {
  calls?: import("./native-calls").NativeCalls;
  // the pasted link of a meeting the server holds for a relay, once, by its input; null when it holds none any more
  meetingLink?: (input: string) => Promise<string | null>;
  // calls switched on for this account in Settings (app.db); absent: on
  callsWanted?: () => boolean;
  config: Config;
  store: SlotStore;
  notifier: Notify;
  // the images of messages (data/N/media)
  media: Media;
  detector: NewMessageDetector;
  api: LightApi;
  token: LightToken;
  // you: object id (the mri is 8:orgid:<oid>) and name, from the access token
  me: { oid: string; name: string };
  // the last chat list read: chat name to conversation id, conversation id to chat name, the other people (mri) of each
  // conversation
  list: { ids: Map<string, string>; names: Map<string, string>; members: Map<string, string[]> };
  // names of people, kept for the life of the process; the conversations whose messages were read for a name, with the
  // last message they had then
  people: Map<string, Person>;
  authorsRead: Map<string, string>;
  // conversations with a mention of you the feed shows unread
  mentioned: Set<string>;
  // when the next chat list and Activity reads are due (ms), 0: at once
  due: { list: number; activity: number };
  // the last chat list read that worked (ms), the last error, Microsoft refused the sign-in
  scanAt: number;
  error: string;
  signedOut: boolean;
  health: AgentHealth | null;
  // when the process started (ms), and whether it read the feed once (src/agent/light/loop.ts)
  startedAt: number;
  feedRead: boolean;
  // a relay joined to a server: what it moves files with
  files?: RelayFiles;
  // the status of the people of the status pages of this account, polled after each read of the chat list
  status?: StatusCollector;
};
