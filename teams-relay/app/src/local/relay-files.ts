import fs from "node:fs";
import path from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import { FileFail, type Reason } from "@/agent/files/fail";
import { guid } from "@/agent/files/graph";
import type { FileLink, RelayFiles } from "@/agent/files/relay";
import { maySend, type Who } from "@/agent/files/send";
import type { Light } from "@/agent/light/context";
import { SignedOut } from "@/agent/light/token";
import { errorText, log } from "@/agent/log";
import { parseJwtClaims } from "@/agent/teams/chatsvc";
import { FILE_UPLOAD } from "@/shared/slot-db/commands";
import type { Config } from "./config";
import { sessionControl } from "./sign-in";

// The files of an account on a relay joined to a server, with RELAY_ENGINE=node: they go with the engine's own sign-in,
// redeemed for Microsoft Graph as Teams web does when it sends a file. The server is told only whether files can go now
// (STATE.sendFiles): not behind Defender for Cloud Apps, nor before it is known that the session is not behind it, nor
// where Microsoft or the tenant refuses, and no other way is tried.

const LOOK_MS = 5_000;
// between two looks at the grant, and after a failure that says nothing of the account
const CHECK_MS = 30 * 60_000;
const RETRY_FIRST_MS = 60_000;
const RETRY_MAX_MS = 15 * 60_000;

// "1": files can go; "": nobody signed in, or not known yet who; off: RELAY_FILES=0; unsettled: no sign-in has looked yet
// whether Defender for Cloud Apps controls the session; edge: Microsoft Edge does not show it, and the owner has not looked
// (RELAY_FILES=1); else why Microsoft or the tenant refuses. The server has the sentence of each (webapp-rs,
// src/commands.rs).
export type SendFiles = "1" | "" | "off" | "unsettled" | "edge" | Reason;

// Files a relay that was killed left half way: nothing takes them up again. One somebody still holds (an antivirus on
// Windows) stays for the start after.
export function dropLeftovers(config: Pick<Config, "uploadsDir" | "filesDir">) {
  const drop = (dir: string, left: (name: string) => boolean) => {
    for (const name of fs.existsSync(dir) ? fs.readdirSync(dir) : []) {
      if (!left(name)) continue;
      try {
        fs.rmSync(path.join(dir, name), { force: true });
      } catch (e) {
        log.warn("files", `copy left behind: ${errorText(e)}`);
      }
    }
  };
  drop(config.uploadsDir, (n) => FILE_UPLOAD.test(n));
  drop(config.filesDir, (n) => n.endsWith(".part"));
}

type Options = {
  stateDir: string;
  // the owner looked at the Edge of this computer: it does not protect the session (RELAY_FILES=1)
  edgeSeen: boolean;
  link: FileLink;
  // the stop of the relay, not of one run of its engine
  signal: AbortSignal;
  say: (v: SendFiles) => void;
};

export class FilesOfRelay implements RelayFiles {
  readonly link: FileLink;
  readonly signal: AbortSignal;
  readonly held = new Set<number>();
  sending: RelayFiles["sending"] = null;
  downloading: RelayFiles["downloading"] = null;
  private light: Light | null = null;
  private said: SendFiles = "";
  private failures = 0;
  private nextAt = 0;

  constructor(private readonly o: Options) {
    this.link = o.link;
    this.signal = o.signal;
  }

  // The engine from now on: a relay:login starts another, which identifies the account anew. Until then the one before
  // answers a file on its way: its sign-in goes on without a browser.
  use(l: Light) {
    l.files = this;
    this.light = l;
    this.recheck();
  }

  private engine(): Light {
    if (!this.light) throw new SignedOut("no engine yet");
    return this.light;
  }

  token = async (scope: string) => this.engine().token.accessToken(scope);
  chats = async () => this.engine().api.chats();

  recheck() {
    this.nextAt = 0;
  }

  // The files on their way, over
  async settled() {
    await Promise.all([this.sending?.done, this.downloading]);
  }

  // Why nothing may move, whatever Microsoft says; "" when nothing is in the way
  private get barred(): "" | "mcas" | "unsettled" | "edge" {
    const control = sessionControl(this.o.stateDir);
    if (control === "hidden") return this.o.edgeSeen ? "" : "edge";
    return control === undefined ? "unsettled" : control ? "mcas" : "";
  }

  // The identity the engine read, when its token for the chat service names the same one. The tenant is the one of the
  // sign-in in use.
  private async identity(): Promise<Who | null> {
    const l = this.light;
    const oid = guid(l?.me.oid);
    const tenant = guid(l?.token.stored()?.tenantId);
    if (!l || l.signedOut || !oid || !tenant) return null;
    const auth = await l.api.auth(l.me).catch(() => null);
    if (!auth) return null;
    const c = parseJwtClaims(auth.token);
    if (guid(c.oid) !== oid || (c.tid !== undefined && guid(c.tid) !== tenant)) throw new FileFail("binding", "account");
    return { tenant, oid, auth };
  }

  async who(ms: number): Promise<Who> {
    for (const end = Date.now() + ms; ; await wait(1000, undefined, { signal: this.signal })) {
      const { barred } = this;
      if (barred) throw barred === "mcas" ? new FileFail("mcas", "session control") : new FileFail("no-light", "");
      const who = await this.identity();
      if (who) return who;
      if (Date.now() >= end) throw new FileFail("binding", "account unknown");
    }
  }

  // Until the relay stops
  async run() {
    while (!this.signal.aborted) {
      await this.look().catch((e: unknown) => {
        if (this.signal.aborted) return;
        this.nextAt = Date.now() + Math.min(RETRY_MAX_MS, RETRY_FIRST_MS * 2 ** this.failures++);
        log.warn("files", `not checked, tried again later: ${errorText(e)}`);
      });
      await wait(LOOK_MS, undefined, { signal: this.signal }).catch(() => undefined);
    }
  }

  private tell(v: SendFiles) {
    if (v !== "1") this.recheck();
    if (v === this.said) return;
    this.said = v;
    if (v === "1") log.info("files", "files can be sent");
    else log.warn("files", "files cannot be sent", { reason: v || "not signed in" });
    this.o.say(v);
  }

  private async look() {
    const { barred } = this;
    if (barred === "mcas") return this.tell(barred);
    if (!this.light?.me.oid || this.light.signedOut) return this.tell("");
    if (barred) return this.tell(barred);
    if (Date.now() < this.nextAt) return;
    const said = await this.check();
    this.failures = 0;
    this.tell(said);
    this.nextAt = Date.now() + CHECK_MS;
  }

  // Whether the grant holds for the account, or why not. A failure of the network says nothing of it, and passes.
  private async check(): Promise<"1" | Reason> {
    try {
      await maySend(this, await this.who(0));
      return "1";
    } catch (e) {
      if (e instanceof FileFail && !/account unknown|network|no answer|HTTP (429|5\d\d)/.test(e.detail)) return e.reason;
      throw e;
    }
  }
}
