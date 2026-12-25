import { z } from "zod";
import { parseState } from "./state";

// Commands the web app queues in the commands table and the agent runs on the Teams page.
// arg1 is the chat name (the file URL for download); arg2 is the text for send, JSON for the others below.
// New types go at the end, names never change: an agent of an earlier release ends an unknown type as done.
export const COMMAND_TYPES = [
  "open",
  "send",
  "reply",
  "react",
  "edit",
  "delete",
  "undodelete",
  "download",
  "activity",
  "resync",
  "recheck",
  "sendimage",
  "members",
  "sendmentions",
  // an account checked every N hours: the whole chat list and the Activity feed, then one push if something is new
  "check",
  // the incoming call (arg1 the caller, AnswerArgs) and the call in progress: run by the call watch of the agent, not
  // by the loop, since a round of the loop can take longer than a call rings
  "answer",
  "hangup",
  // Teams' own mute of the call in progress (arg1 the caller, MuteArgs), run by the call watch as well
  "mute",
  // a 1:1 audio call to the person of the chat arg1: run by the loop, which opens the chat (src/agent/commands/call.ts)
  "call",
  // edit with people tagged (EditMentionArgs), queued by the local relay for an edit that carries mentions
  "editmentions",
  // files for a chat, through OneDrive (FileArgs): run by the light agent and by a relay on the Node engine, the other
  // agents end it as failed
  "sendfile",
  // a meeting to join: that of the chat arg1 as it was observed (JoinArgs obs), that of a link the server holds (input);
  // and the observation of the meeting chat arg1 (src/agent/light/meeting.ts). Of a light account or a relay without a
  // Teams page only: the agent of a page ends them as failed
  "join",
  "joinlink",
  "meeting",
] as const;
export type CommandType = (typeof COMMAND_TYPES)[number];

export const CALL_COMMANDS: readonly CommandType[] = ["answer", "hangup", "mute"];
// What waits for no other command, message or file: the calls and the joins
export const CALL_LANE: readonly CommandType[] = ["call", ...CALL_COMMANDS, "join", "joinlink"];

// The commands a light account (no browser of its own, src/agent/light) cannot run: they need the Teams page (a file
// downloaded with the session of the page) or its calls
export const LIGHT_UNSUPPORTED: readonly CommandType[] = ["download", ...CALL_LANE];

// pending: queued; done: Teams shows the change; failed: not applied on Teams. Later additions, written by the agent
// only: running, on Teams now; unconfirmed, the agent stopped while it ran and does not run it again, as it may
// have reached Teams already. The web app reports them as pending and failed (src/lib/slotdb.ts).
export const COMMAND_STATUSES = ["pending", "done", "failed", "running", "unconfirmed"] as const;
export type CommandStatus = (typeof COMMAND_STATUSES)[number];

// Key an app may give a command (commands.key): the same key queues it once, so an app that sends a command again
// because the answer got lost on the way does not queue it twice
export const COMMAND_KEY = /^[A-Za-z0-9_-]{8,64}$/;

export const REACTIONS = ["like", "heart", "laugh", "surprised", "cry", "angry"] as const;
export type ReactionName = (typeof REACTIONS)[number];

// A field of the wrong type reads as empty, as a missing one: the command then fails on Teams, not in parsing
const text = z.string().catch("");

// delete, undodelete
export const MessageArgs = z.object({ mid: text });
export type MessageArgs = z.infer<typeof MessageArgs>;

// reply, edit
export const TextArgs = z.object({ mid: text, text });
export type TextArgs = z.infer<typeof TextArgs>;

// react: one of REACTIONS in emoji, or pill, the emoji of a reaction already under the message
export const ReactArgs = z.object({ mid: text, emoji: text.optional(), pill: text.optional() });
export type ReactArgs = z.infer<typeof ReactArgs>;

export const DownloadArgs = z.object({ name: text });
export type DownloadArgs = z.infer<typeof DownloadArgs>;

// sendimage: file in data/N/uploads, written by the web app and deleted by the agent once sent; text is the
// caption, possibly empty
export const ImageArgs = z.object({ file: text, text });
export type ImageArgs = z.infer<typeof ImageArgs>;

// sendfile: the files the web app left in data/N/uploads (file: 16 hex characters and .bin) with the name each shows,
// and the caption, possibly empty. The agent deletes the uploads whatever happened.
export const FILE_UPLOAD = /^[0-9a-f]{16}\.bin$/;
export const FileArgs = z.object({ files: z.array(z.object({ file: text, name: text })).catch([]), text });
export type FileArgs = z.infer<typeof FileArgs>;
// The uploads a sendfile names, the ones this command owns
export const stagedUploads = (arg2: string | null | undefined): string[] => parseArgs(FileArgs, arg2).files.map((f) => f.file).filter((f) => FILE_UPLOAD.test(f));

// sendmentions: the message in order, text and people tagged with @ (their names as the members list shows them).
// members (arg1 the chat) needs no argument: the names go to the state row members:<chat>.
const MentionPart = z.union([z.object({ text: z.string() }), z.object({ mention: z.string() })]);
export type MentionPart = z.infer<typeof MentionPart>;
export const MentionArgs = z.object({ parts: z.array(MentionPart).catch([]) });
export type MentionArgs = z.infer<typeof MentionArgs>;
export const EditMentionArgs = z.object({ mid: text, parts: z.array(MentionPart).catch([]) });
export type EditMentionArgs = z.infer<typeof EditMentionArgs>;

// answer: the call, by when it started ringing (since of the call state, ms)
export const AnswerArgs = z.object({ since: z.number().catch(0) });
export type AnswerArgs = z.infer<typeof AnswerArgs>;
// an answer or a call of an account on another computer whose sound goes to the app (src/local/call-bridge.ts)
export const WithAudio = z.object({ audio: z.boolean().catch(false) });

// join: the observation of the chat (obs); joinlink: the id of the link the server holds (input)
export const JoinArgs = z.object({ obs: text, input: text });
export type JoinArgs = z.infer<typeof JoinArgs>;

// mute: the state asked for, muted (true) or not; the shortcut of Teams toggles, so a state, never a toggle. Anything
// else is null, which the agent refuses: a broken command never unmutes.
export const MuteArgs = z.object({ on: z.boolean().nullable().catch(null) });
export type MuteArgs = z.infer<typeof MuteArgs>;

// Result of a download, in the state row cmd_result:<id>: file name in data/N/files
export const DownloadResult = z.object({ f: z.string() });
export type DownloadResult = z.infer<typeof DownloadResult>;

// Result of a send, in the state row cmd_result:<id>: the id Teams gave the message
export const SentResult = z.object({ mid: z.string() });
export type SentResult = z.infer<typeof SentResult>;

// Why Teams did not show the chat an open asked for: no row of that name in its list, or a row clicked that showed
// another chat
export const OPEN_PROBLEMS = ["not-listed", "not-shown"] as const;
export type OpenProblem = (typeof OPEN_PROBLEMS)[number];
// Result of an open that failed, in the state row cmd_result:<id>: Teams signed out (nothing touched), the chat not
// shown, shown with messages that could not be read, or with messages Teams keeps from the account (no longer a member,
// as after leaving a meeting of another organization). An open that failed without one waited too long (Teams showed
// no chat list for 2 minutes) or was cut by a restart of the agent.
export const OPEN_REASONS = ["signed-out", ...OPEN_PROBLEMS, "unreadable", "no-access"] as const;
export type OpenReason = (typeof OPEN_REASONS)[number];
export const OpenResult = z.object({ reason: z.enum(OPEN_REASONS) });
export type OpenResult = z.infer<typeof OpenResult>;

// Why a call asked from the app was not placed, in the state row cmd_result:<id>: asked too long ago, a call ringing
// or in progress (one ringing right before the keys included), Teams signed out, the chat not shown (as for open), not
// a 1:1 chat, or Teams did not start the call (the page never recorded). A call failed without one waited too long in
// the queue or was cut by a restart of the agent.
export const CALL_REASONS = ["late", "busy", "signed-out", ...OPEN_PROBLEMS, "not-one", "no-call"] as const;
export type CallReason = (typeof CALL_REASONS)[number];
export const CallResult = z.object({ reason: z.enum(CALL_REASONS) });
export type CallResult = z.infer<typeof CallResult>;
// Why a meeting join asked from the app did not start, in the state row cmd_result:<id>: a call rings or is on, the
// meeting is not live or gave no target, the chat changed, the link is not a meeting link, the observation or the link
// was lost, the account changed, or it cannot join meetings
export const JOIN_REASONS = ["busy", "not-live", "no-target", "stale-chat", "bad-link", "expired", "rebound", "unsupported"] as const;
export type JoinReason = (typeof JOIN_REASONS)[number];
export const JoinResult = z.object({ reason: z.enum(JOIN_REASONS) });
export type JoinResult = z.infer<typeof JoinResult>;
// The last open of a chat as the app follows it, in the messages event of the event stream (src/lib/slotdb.ts)
export type OpenStatus = { id: number; status: "pending" | "done" | "failed"; reason?: OpenReason };

// arg2 that is not JSON, or not an object, gives the empty arguments
export const parseArgs = <T>(schema: z.ZodType<T>, arg2: string | null | undefined): T => parseState(schema, arg2);
