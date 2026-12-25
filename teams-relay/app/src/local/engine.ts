import { spawn } from "node:child_process";
import path from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as wait } from "node:timers/promises";
import { NETWORK } from "@/agent/light/native-calls";
import { errorText, log } from "@/agent/log";
import type { Notify } from "@/agent/push/notifier";
import { CALL_AUDIO_PATH, PushBody } from "@/shared/relay-sync";
import type { Config } from "./config";

// The Rust engine in place of the browser agent (RELAY_ENGINE=rust): teamsrelay-light --host (webapp-rs, src/agent/
// host.rs) on the same relay.db, one slot, its messages as JSON lines on its stdin and stdout; every other line it
// writes is a log line. It reads Teams, runs the commands of relay.db and starts the worker of the calls itself; the
// sign-in (sign-in.ts) and the notifications are the relay's. It ends when its stdin closes, so with this process too.

const SLOT = 1;
// as the processes of the supervisor (host.rs, TIMING): the wait doubles with every short run
const MIN_DELAY_MS = 1_000;
const MAX_DELAY_MS = 60_000;
const STABLE_MS = 300_000;
// under the 10 s a stop of the relay has (stop.ts)
const STOP_MS = 8_000;

type EngineOptions = {
  command: string;
  args?: string[];
  // the environment of the process, and of its slot
  env: Record<string, string | undefined>;
  slot: Record<string, string>;
  notifier: Notify;
  minDelayMs?: number;
};

// Names of people and texts of messages stay out of the log
export function shownLine(line: string): string {
  const text = line.replace(/^\[\d+\] /, "");
  const told = /^(NEWMSG|MENTION):/.exec(text);
  return told ? told[0] : text.replace(/ (?:chat|arg|by|caller|preview|email|name)=(?:"(?:[^"\\]|\\.)*"|\S+)/g, "");
}

export class Engine {
  // runs that ended soon after they started, one after the other; why the last one ended
  failures = 0;
  problem = "";
  private startedAt = 0;

  constructor(private readonly o: EngineOptions) {}

  // It keeps ending: three short runs, and not up for half a minute since
  get down(): boolean {
    return this.failures >= 3 && !(this.startedAt && Date.now() - this.startedAt > 30_000);
  }

  // Until `signal` aborts
  async run(signal: AbortSignal) {
    while (!signal.aborted) {
      const at = Date.now();
      this.startedAt = at;
      this.problem = await this.once(signal);
      this.startedAt = 0;
      if (signal.aborted) return;
      this.failures = Date.now() - at >= STABLE_MS ? 1 : this.failures + 1;
      const delay = Math.min(MAX_DELAY_MS, (this.o.minDelayMs ?? MIN_DELAY_MS) * 2 ** (this.failures - 1));
      log.warn("engine", `ended (${this.problem}), starting again in ${delay / 1000} s`);
      await wait(delay, undefined, { signal }).catch(() => undefined);
    }
  }

  // One run of the process: why it ended
  private once(signal: AbortSignal): Promise<string> {
    return new Promise((resolve) => {
      const child = spawn(this.o.command, this.o.args ?? ["--host"], {
        env: this.o.env as NodeJS.ProcessEnv,
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      });
      let force: NodeJS.Timeout | undefined;
      const stop = () => {
        child.stdin.end();
        force = setTimeout(() => child.kill("SIGKILL"), STOP_MS);
      };
      const ended = (why: string) => {
        clearTimeout(force);
        signal.removeEventListener("abort", stop);
        resolve(why);
      };
      child.once("error", (e) => ended(errorText(e)));
      child.once("close", (code, by) => ended(by ? `signal ${by}` : `code ${code}`));
      // it ended before it read everything: its exit says why
      child.stdin.on("error", () => undefined);
      createInterface({ input: child.stdout }).on("line", (l) => this.line(l));
      createInterface({ input: child.stderr }).on("line", (l) => console.error(shownLine(l)));
      child.stdin.write(`${JSON.stringify({ op: "start", slot: SLOT, env: this.o.slot })}\n`);
      if (signal.aborted) stop();
      else signal.addEventListener("abort", stop, { once: true });
    });
  }

  private line(line: string) {
    let m = null as { event?: unknown; push?: unknown } | null;
    if (line.startsWith("{")) {
      try {
        m = JSON.parse(line) as typeof m;
      } catch {
        // a log line after all
      }
    }
    if (!m) return console.log(shownLine(line));
    if (m.event === "push") void this.push(m.push).catch((e: unknown) => log.warn("push", errorText(e)));
  }

  private async push(raw: unknown) {
    const { notifier } = this.o;
    const b = PushBody.parse(raw);
    switch (b.op) {
      case "message":
        return notifier.message(b.title, b.body, b.chat);
      case "alert":
        return notifier.alert(b.title, b.body, b.urgency);
      case "notice":
        return notifier.notice(b.title, b.body, b.urgency);
      case "call":
        return notifier.call(b.caller, b.state, b.since, b.seconds);
      case "missedCall":
        return notifier.missedCall(b.caller, b.time);
    }
  }
}

// The slot of the engine, on the files of the relay. Its calls only with a server joined, where their sound goes: with
// the token of the relay, which opens the sound of its own account there and of no other (webapp-rs, routes/calls.rs).
// The network settings of the relay are for the worker of the calls too: it gets the environment of the slot only.
export function engineSlot(config: Config, env: Record<string, string | undefined> = {}): Record<string, string> {
  const { server, engine, calling } = config;
  return {
    ACCOUNT: String(SLOT),
    LOCAL_RELAY: "1",
    DB_PATH: config.dbPath,
    // the devices and the settings of a server: none here, the engine goes without
    APP_DB: path.join(config.stateDir, "app.db"),
    LIGHT_POLL: String(engine.pollSeconds),
    ALERT_SIGN_IN: config.alerts.signIn,
    TZ: Intl.DateTimeFormat().resolvedOptions().timeZone,
    ...Object.fromEntries(NETWORK.flatMap((k) => (env[k] ? [[k, env[k]]] : []))),
    ...(server &&
      engine.calls && {
        NATIVE_CALLS: "1",
        ...(calling ? { CALLING_HOST: calling.script, HOST_BUNDLES: calling.bundles, WRTC_DIR: calling.library } : { CALLING_HOST: engine.callingBin }),
        CALL_AUDIO_URL: server.url.replace(/^http/, "ws") + CALL_AUDIO_PATH,
        CALL_AUDIO_TOKEN: server.token,
      }),
  };
}

// The environment of the process: the one of the relay (a proxy, the system folders) without its tokens, and the channel
export function engineEnv(env: Record<string, string | undefined>): Record<string, string | undefined> {
  return { ...Object.fromEntries(Object.entries(env).filter(([k]) => !/TOKEN|SECRET|PASSWORD/i.test(k))), NODE_CHANNEL_FD: "stdio" };
}
