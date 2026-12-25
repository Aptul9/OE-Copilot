import path from "node:path";
import { z } from "zod";
import { ConfigError, parseEnv, PushEnv, pushSettings, type PushSettings } from "@/shared/env";
import type { AgentSettings } from "./context";

// Environment of the agent of one slot, set by docker-compose.yml. Checked once at start: a wrong value stops
// the agent with the reason, instead of a failure later on the Teams page.
const Env = z.object({
  // 127.0.0.1, not localhost, in the containers: Chromium binds CDP on IPv4 only, localhost resolves to ::1 first
  CDP: z.url({ protocol: /^https?$/ }).default("http://localhost:9222"),
  ACCOUNT: z.coerce.number().int().min(1).default(1),
  DB_PATH: z.string().default("/data/1/messages.db"),
  APP_DB: z.string().default("/data/app.db"),
  ...PushEnv.shape,
  // the remote desktop of the browsers container, given by the supervisor: the port of its websocket, the desktop
  // user and session (wlrctl), the app id of this account's window. Unset: nothing watched (a slot run by hand).
  DESKTOP_PORT: z.coerce.number().int().min(1).max(65535).optional(),
  DESKTOP_UID: z.coerce.number().int().min(0).optional(),
  DESKTOP_GID: z.coerce.number().int().min(0).optional(),
  DESKTOP_APP_ID: z.string().optional(),
  XDG_RUNTIME_DIR: z.string().optional(),
  WAYLAND_DISPLAY: z.string().optional(),
  // a slot on a shared Microsoft account (src/supervisor/broker.ts): all four or none, set by the supervisor per slot
  SHARED_BROKER_URL: z.url({ protocol: /^https?$/ }).optional(),
  SHARED_BROKER_KEY: z.string().min(1).optional(),
  SHARED_BROKER_ACCOUNT: z.string().min(1).optional(),
  // chat service region of the broker account (amer, emea, apac, ...): no browser cookie to read it from
  SHARED_BROKER_REGION: z.string().regex(/^[a-z][a-z0-9]{1,15}$/).optional(),
  // seconds between two reads of the chat list of a light account (src/agent/light)
  LIGHT_POLL: z.coerce.number().int().min(15).max(3600).default(60),
  // calls answered from the app (src/agent/light/native-calls.ts): the calling worker, and the audio socket of the
  // web app it plays to, else built from the domain
  NATIVE_CALLS: z.string().optional(),
  CALLING_HOST: z.string().default("/app/calling-live-host.mjs"),
  // the two pinned files of Teams the worker runs, and the folder whose node_modules has its library: the relay of an
  // account on another computer has them in its own
  HOST_BUNDLES: z.string().default("/app/calling"),
  WRTC_DIR: z.string().default("/app"),
  CALL_AUDIO_URL: z.string().optional(),
  DOMAIN: z.string().optional(),
});

export type Config = AgentSettings & PushSettings & {
  cdp: string;
  slot: number;
  dbPath: string;
  appDb: string;
  // images and profile pictures, downloaded attachments, images the web app queued to send: next to the slot
  // database
  mediaDir: string;
  filesDir: string;
  sharedBroker?: { url: string; key: string; account: string; region: string };
  lightTokenFile: string;
  lightPoll: number;
  // the status history of the status pages, next to app.db (src/shared/status-db.ts)
  statusDb: string;
  // the environment this was read from: the calling worker starts on it (in the light host the slots share one process.env)
  env: Record<string, string>;
  nativeCalls: boolean;
  callingHost: string;
  callingBundles: string;
  callingLibrary: string;
  callAudioUrl: string;
};

export function loadConfig(env: Record<string, string | undefined> = process.env): Config {
  const e = parseEnv(Env, env);
  const broker = [e.SHARED_BROKER_URL, e.SHARED_BROKER_KEY, e.SHARED_BROKER_ACCOUNT, e.SHARED_BROKER_REGION];
  if (broker.some(Boolean) && !broker.every(Boolean)) throw new ConfigError('shared broker requires URL, key, account and region');
  const dataDir = path.dirname(e.DB_PATH);
  return {
    sharedBroker: e.SHARED_BROKER_URL ? { url: e.SHARED_BROKER_URL, key: e.SHARED_BROKER_KEY!, account: e.SHARED_BROKER_ACCOUNT!, region: e.SHARED_BROKER_REGION! } : undefined,
    cdp: e.CDP,
    slot: e.ACCOUNT,
    dbPath: e.DB_PATH,
    appDb: e.APP_DB,
    mediaDir: path.join(dataDir, "media"),
    filesDir: path.join(dataDir, "files"),
    uploadsDir: path.join(dataDir, "uploads"),
    lightTokenFile: path.join(dataDir, "light-token.json"),
    lightPoll: e.LIGHT_POLL,
    statusDb: path.join(path.dirname(e.APP_DB), "status.db"),
    env: Object.fromEntries(Object.entries(env).filter((p): p is [string, string] => p[1] !== undefined)),
    nativeCalls: e.NATIVE_CALLS === "1",
    callingHost: e.CALLING_HOST,
    callingBundles: e.HOST_BUNDLES,
    callingLibrary: e.WRTC_DIR,
    callAudioUrl: e.CALL_AUDIO_URL ?? `wss://${e.DOMAIN}/api/call/audio/socket?a=${e.ACCOUNT}`,
    ...pushSettings(e),
    desktop:
      e.DESKTOP_PORT && e.DESKTOP_UID !== undefined && e.DESKTOP_GID !== undefined && e.DESKTOP_APP_ID && e.XDG_RUNTIME_DIR && e.WAYLAND_DISPLAY
        ? { port: e.DESKTOP_PORT, uid: e.DESKTOP_UID, gid: e.DESKTOP_GID, appId: e.DESKTOP_APP_ID, session: { XDG_RUNTIME_DIR: e.XDG_RUNTIME_DIR, WAYLAND_DISPLAY: e.WAYLAND_DISPLAY } }
        : null,
    // the web app shows both
    activity: true,
    readBy: true,
    // the sound of a call goes through the remote desktop of the browsers container
    answerCalls: true,
    alerts: {
      signIn: e.SHARED_BROKER_ACCOUNT
        ? `Sign in again to ${e.SHARED_BROKER_ACCOUNT} in the Account window of the calendar, then check its Chat Teams capability`
        : "Open the remote desktop of the account and sign in again",
      browserDown: `The browser of account ${e.ACCOUNT} does not start`,
    },
  };
}
