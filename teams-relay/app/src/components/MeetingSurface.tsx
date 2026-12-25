"use client";

import { useEffect, useState, type ReactNode } from "react";
import { toast } from "sonner";
import { accountLabel } from "./CallAlert";
import { JoinLink } from "./JoinLink";
import { JoinMeeting } from "./JoinMeeting";
import { CALL_CMD_EVERY, CALL_CMD_TRIES, followCmd, post, type Account, type RingingCall } from "@/lib/client";
import { joinChat, joinLink, type JoinEffects } from "@/lib/join-flow";
import { chatJoinable, linkJoinable, NOTE_FRESH_MS, type MeetingNote, type Placing } from "@/lib/meeting";
import { CallEndToasts, MeetingPoller } from "@/lib/meeting-feed";
import type { MeetingEnd } from "@/shared/slot-db/state";

// The ends that tell the user something went wrong show as errors, the others (the meeting is over, removed, not let in)
// as plain notices
const FAILED_ENDS: readonly MeetingEnd[] = ["not-found", "mismatch", "refused", "media", "timeout", "error"];

// The account of an asked meeting gets this long to be able to join: its list and its call worker may still be on their way
const ASKED_WAIT_MS = 10_000;

// Everything the page does to join a meeting, in one place: Join on the chat on screen (entry A, with the poll that tells
// whether the meeting is live) and Join with a pasted link (entry B), the toast of a meeting that ended, and the banner of
// a join on its way. The app gives the sound, the placing state it shares with calls, the calls and the event stream; the
// surface gives back the two controls where the layout has room for them: the one of the header of the chat, and the one of
// the sidebar header. Each is there only while Join is offered, and the state of each goes with it.
export function MeetingSurface({
  acc,
  account,
  chat,
  calls,
  placing,
  setPlacing,
  streamUp,
  visible,
  callEnds,
  startSound,
  stopSound,
  asked = "",
  onAsked,
  children,
}: {
  // the selected account (0: none) and its summary
  acc: number;
  account: Account | undefined;
  // the chat on screen in the main pane, if any, with its kind
  chat: { name: string; kind: string } | null;
  calls: RingingCall[];
  placing: Placing | null;
  setPlacing: JoinEffects["setPlacing"];
  // the account list is fresh: the stream has not dropped since the last one arrived
  streamUp: boolean;
  // the page is on screen
  visible: boolean;
  // the last callend event of the stream
  callEnds: unknown;
  startSound: JoinEffects["startSound"];
  stopSound: JoinEffects["stopSound"];
  // the link of a meeting another page asked to join, until its dialog closes
  asked?: string;
  onAsked?: () => void;
  children: (joins: { headerJoin: ReactNode; sidebarJoin: ReactNode }) => ReactNode;
}) {
  // the last note of the chat on screen and when the phone received it (its own clock, read in the poll callback), and
  // the time now, which moves when a reply arrives and once at the expiry of the held note
  const [held, setHeld] = useState<{ note: MeetingNote | null; at: number }>({ note: null, at: 0 });
  const [now, setNow] = useState(() => Date.now());
  const [poller] = useState(
    () =>
      new MeetingPoller({
        read: (name, n) => post<MeetingNote>("/api/meeting", { name }, n),
        onNote: (n) => {
          const t = Date.now();
          setHeld({ note: n, at: t });
          setNow(t);
        },
      }),
  );
  const [ended] = useState(
    () =>
      new CallEndToasts((n, end) => {
        if (FAILED_ENDS.includes(end)) toast.error(n.title, { description: n.description });
        else toast.info(n.title, { description: n.description });
      }),
  );
  useEffect(() => {
    ended.update(callEnds);
  }, [ended, callEnds]);
  // one timer at the expiry of the held note renders once more, so that a note whose poll stalled goes stale even when the
  // page clock was set back meanwhile; a new note re-arms it, and a dropped one (hidden page, switch, loss of Join, unmount)
  // clears it
  useEffect(() => {
    if (!held.note) return;
    const t = setTimeout(() => setNow(Math.max(Date.now(), held.at + NOTE_FRESH_MS + 1)), Math.max(0, held.at + NOTE_FRESH_MS - Date.now() + 1));
    return () => clearTimeout(t);
  }, [held]);

  const rules = { acc, account, streamUp, calls, placing: !!placing };
  const linkOk = linkJoinable(rules);
  // an account that cannot join a while after a meeting was asked for says so instead of showing nothing
  const label = accountLabel(account, acc);
  useEffect(() => {
    if (!asked || linkOk) return;
    const t = setTimeout(() => {
      toast.error("Meeting not joined", { description: `${label} cannot join a meeting from here now.` });
      onAsked?.();
    }, ASKED_WAIT_MS);
    return () => clearTimeout(t);
  }, [asked, linkOk, label, onAsked]);
  const chatName = chat?.name ?? "";
  const chatKind = chat?.kind ?? "";
  // the poll runs while the chat is a meeting on screen and the account can join; an account switch, another chat, a hidden
  // page or the loss of Join stops it and drops the note
  useEffect(() => {
    poller.watch(chatName ? { acc, chat: chatName, kind: chatKind, visible, available: linkOk } : null);
  }, [poller, acc, chatName, chatKind, visible, linkOk]);
  useEffect(() => () => poller.watch(null), [poller]);

  const fx: JoinEffects = {
    startSound,
    stopSound,
    post: (path, body, n) => post<{ id: number }>(path, body, n),
    follow: (id, n) => followCmd(id, n, CALL_CMD_TRIES, CALL_CMD_EVERY),
    toast: (kind, title, description) => {
      toast[kind](title, { description });
    },
    setPlacing,
  };
  const headerJoin =
    chat && chatJoinable({ ...rules, chat, note: held.note, receivedAt: held.at, now }) ? (
      <JoinMeeting
        chat={chat.name}
        onJoin={() => {
          // the handle of the last reply, which the web app still holds while the tap races a refresh
          const obs = poller.latest()?.obs;
          if (obs) void joinChat(fx, acc, chat.name, obs);
        }}
      />
    ) : null;
  const sidebarJoin = linkOk ? (
    <JoinLink
      key={`${acc}${asked}`}
      acc={acc}
      accountName={label}
      onJoin={(link, n) => {
        onAsked?.();
        return joinLink(fx, n, link);
      }}
      asked={asked}
      onAsked={onAsked}
    />
  ) : null;
  return children({ headerJoin, sidebarJoin });
}
