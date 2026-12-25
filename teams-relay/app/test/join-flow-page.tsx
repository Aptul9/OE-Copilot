// The meeting join of the web app on a page of its own, for test/join-flow.test.ts: the real MeetingSurface with both join
// controls, the real CallBanner and toasts, and the real AnsweredCalls and CallAudio, whose socket is a fake that says at
// once that the sound flows (the relay of the account). Every request goes to the routes of the test. The accounts, the
// chat on screen and the stream's answers come from window.setView, window.setCalls (and its callend twin
// window.setCallEnds); a click on a card of the banner lands in window.selected. window.order lists in the order they
// happened the start and stop of the sound and each request as it leaves, window.fetched the same requests with the time
// of the page clock, window.contexts the audio contexts the sound opened and window.sockets the sockets it opened.
// window.startSoundNow starts the sound of an account outside a tap, for the negative control of the sound, and
// window.speaker is the speaker saved on the device the sound starts on ("" is the default one).
// The control of the chat sits in a stand-in of its header: the Conversation markup is not part of this page.
//
// This page is not App.tsx. Copied from it (src/components/App.tsx): `startRelayAudio` (:229-239, without the checks of
// callAudioSupported and of the relay flag, since the page is the relay case), the `callsRef` and `answered.inProgress`
// effect (:245-249), `stopMeetingSound` (:251-257), `setJoinPlacing` (:259-262), the `placingAfter` step of the `calls`
// event (:388-391), the hang-up and mute calls of `hangUpCall` (:566) and `muteCall` (:578), and the props of `MeetingSurface` (:771-783).
// Dropped: the answer path (`answerCall`, `onAnswer`), the ringer, the call devices panel, the mutes map and tap to hear
// (`onTapToHear`), the desktop sound (`startCallAudio`, `carriesSound`), the accounts and chat lists, and everything
// else of the page.
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";
import { CallBanner } from "@/components/CallAlert";
import { MeetingSurface } from "@/components/MeetingSurface";
import { Toaster } from "@/components/ui/sonner";
import { AnsweredCalls } from "@/lib/call-audio/answered";
import { CallAudio, relayCallAudioUrl, type CallAudioState } from "@/lib/call-audio/call-audio";
import type { SocketLike } from "@/lib/call-audio/socket";
import { CALL_CMD_EVERY, CALL_CMD_TRIES, omit, runCmd, type Account, type RingingCall } from "@/lib/client";
import type { Placing } from "@/lib/meeting";
import { placingAfter, placingSet } from "@/lib/meeting-feed";

type View = { acc: number; accounts: Account[]; chat: { name: string; kind: string } | null; streamUp: boolean; visible: boolean };
type TestWindow = Window & {
  setView?: (v: View) => void;
  setCalls?: (c: RingingCall[]) => void;
  setCallEnds?: (e: unknown) => void;
  startSoundNow?: (acc: number) => void;
  speaker?: string;
  order?: string[];
  fetched?: { url: string; at: number }[];
  contexts?: AudioContext[];
  sockets?: { url: string; closed: boolean }[];
  selected?: number;
};
const w = window as TestWindow;
const order: string[] = (w.order = []);
const fetched: { url: string; at: number }[] = (w.fetched = []);
const contexts: AudioContext[] = (w.contexts = []);
const sockets: { url: string; closed: boolean }[] = (w.sockets = []);

// every request of the page, in order and with the page clock's time
const nativeFetch = window.fetch.bind(window);
window.fetch = async (input, init) => {
  const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
  order.push(`${init?.method ?? "GET"} ${url}`);
  fetched.push({ url, at: Date.now() });
  return nativeFetch(input, init);
};

// the relay of the account, as the link sees it: it opens at once and starts the sound
class FakeSocket implements SocketLike {
  binaryType = "blob";
  readyState = 0;
  onopen: SocketLike["onopen"] = null;
  onmessage: SocketLike["onmessage"] = null;
  onclose: SocketLike["onclose"] = null;
  onerror: SocketLike["onerror"] = null;
  private readonly entry: { url: string; closed: boolean };

  constructor(url: string) {
    this.entry = { url, closed: false };
    sockets.push(this.entry);
    queueMicrotask(() => {
      this.readyState = 1;
      this.onopen?.({});
      this.onmessage?.({ data: "AUDIO_STARTED" });
    });
  }

  send(): void {
    // nothing the test reads goes up
  }

  close() {
    this.readyState = 3;
    this.entry.closed = true;
  }
}

// the state of the sound of each call answered here, as the banner shows it
let audio: Record<number, CallAudioState> = {};
const listeners = new Set<() => void>();
const subscribe = (f: () => void) => {
  listeners.add(f);
  return () => void listeners.delete(f);
};
const setAudio = (n: number, s: CallAudioState | null) => {
  audio = s ? { ...audio, [n]: s } : omit(audio, n);
  listeners.forEach((f) => f());
};

const answered = new AnsweredCalls<CallAudio>({
  make: (n, url) =>
    new CallAudio({
      url: url ?? "",
      devices: { mic: "", speaker: w.speaker ?? "" },
      onState: (s) => setAudio(n, s),
      open: (u) => new FakeSocket(u),
      output: (ctx) => {
        contexts.push(ctx);
        return ctx.destination;
      },
    }),
  onStop: (n) => setAudio(n, null),
});
const start = answered.start.bind(answered);
answered.start = (acc, url) => {
  order.push(`answered.start ${acc}`);
  start(acc, url);
};
const stop = answered.stop.bind(answered);
answered.stop = (acc) => {
  order.push(`answered.stop ${acc}`);
  stop(acc);
};
w.startSoundNow = (n) => answered.start(n, relayCallAudioUrl(window.location, n));

function Page() {
  const [view, setView] = useState<View>({ acc: 0, accounts: [], chat: null, streamUp: true, visible: true });
  const [calls, setCalls] = useState<RingingCall[]>([]);
  const [callEnds, setCallEnds] = useState<unknown>(null);
  const [placing, setPlacing] = useState<Placing | null>(null);
  const sound = useSyncExternalStore(subscribe, () => audio, () => audio);
  const callsRef = useRef<RingingCall[]>([]);
  useEffect(() => {
    w.setView = setView;
    w.setCalls = (c) => {
      setCalls(c);
      // a join in progress: its own banner takes over, and stays gone once it is over
      setPlacing((p) => placingAfter(p, c));
    };
    w.setCallEnds = setCallEnds;
  }, []);
  useEffect(() => {
    callsRef.current = calls;
    answered.inProgress(calls.filter((c) => c.active).map((c) => c.acc));
  }, [calls]);
  useEffect(() => () => answered.stopAll(), []);

  // as the app wires the sound of a meeting joined from here (App.tsx)
  const startSound = useCallback(
    (n: number): boolean => {
      if (!view.accounts.find((a) => a.slot === n)?.callAudio) return false;
      answered.start(n, relayCallAudioUrl(window.location, n));
      return true;
    },
    [view.accounts],
  );
  const stopSound = useCallback((n: number) => {
    if (!callsRef.current.some((x) => x.acc === n && x.active)) answered.stop(n);
  }, []);
  const setJoinPlacing = useCallback((next: Placing | null, from?: Placing) => setPlacing((p) => placingSet(p, next, from)), []);

  async function hangUp(c: RingingCall): Promise<boolean> {
    const r = await runCmd("/api/call/hangup", {}, c.acc, CALL_CMD_TRIES, CALL_CMD_EVERY);
    if (r.status !== "done") return false;
    answered.stop(c.acc);
    return true;
  }

  function mute(n: number, on: boolean) {
    answered.mute(n, on);
    void runCmd("/api/call/mute", { on }, n, CALL_CMD_TRIES, CALL_CMD_EVERY);
  }

  return (
    <MeetingSurface
      acc={view.acc}
      account={view.accounts.find((a) => a.slot === view.acc)}
      chat={view.chat}
      calls={calls}
      placing={placing}
      setPlacing={setJoinPlacing}
      streamUp={view.streamUp}
      visible={view.visible}
      callEnds={callEnds}
      startSound={startSound}
      stopSound={stopSound}
    >
      {({ headerJoin, sidebarJoin }) => (
        <div className="flex h-dvh flex-col bg-background text-foreground">
          <CallBanner calls={calls} placing={placing} accounts={view.accounts} ringer={null} onSelect={(n) => (w.selected = n)} onHangUp={hangUp} audio={sound} onMute={mute} />
          <div className="flex items-center gap-2 border-b px-3 py-2">
            <span className="min-w-0 flex-1 truncate text-sm font-semibold">Accounts</span>
            {sidebarJoin}
          </div>
          <header className="flex items-center gap-2 border-b px-3 py-2">
            <h2 className="min-w-0 flex-1 truncate text-[0.9375rem] font-semibold">{view.chat?.name ?? "No chat open"}</h2>
            {headerJoin}
          </header>
          <Toaster position="top-center" />
        </div>
      )}
    </MeetingSurface>
  );
}

createRoot(document.getElementById("root")!).render(<Page />);
