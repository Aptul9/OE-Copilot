import { AsyncResource } from 'node:async_hooks';
import { fork, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { randomBytes } from 'node:crypto';
import { MEETING_END_WORDS, STATE, type MeetingEnd } from '@/shared/slot-db/state';
import type { Light } from './context';
import { SPACES } from './token';
import { errorText, log } from '../log';

// between two starts of the worker: longer after each one that did not last
const RETRY_MS = 10_000;
const RETRY_MAX_MS = 60_000;
const STABLE_MS = 300_000;
// a worker asked to end leaves its call and removes its registration first
const KILL_AFTER_MS = 25_000;

// The network settings of this process the worker needs too: Teams goes through the same proxy, with the same roots
export const NETWORK = ['HTTPS_PROXY', 'HTTP_PROXY', 'ALL_PROXY', 'NO_PROXY', 'SSL_CERT_FILE', 'NODE_EXTRA_CA_CERTS', 'NODE_USE_SYSTEM_CA', 'NODE_USE_ENV_PROXY'];

// The call of the moment as the worker reports it, twice a second; meeting: the call is a meeting
type Call = {
  caller: string;
  since: number;
  seen: number;
  ringing: boolean;
  active: boolean;
  ended?: boolean;
  answered?: boolean;
  muted?: boolean;
  meeting?: { phase: string; end?: string; count: number; waiting: number; people: unknown[] };
};
type Message = { stage?: string; caps?: string[]; refreshToken?: boolean; command?: number; ok?: boolean; error?: string; fatal?: string; failure?: string; final?: boolean; callAudio?: Record<string, number>; call?: Call };

// A line the worker wrote, without what may name a person, a meeting or a place
export function workerLine(line: string): string {
  return line
    .split('\n')[0]
    .replace(/\b(?:https?|wss?|turns?|stuns?):\S+/gi, '<url>')
    .replace(/\S+@\S+/g, '<address>')
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}\b|(?<![\w:])(?:[0-9a-f]{0,4}:){3,7}[0-9a-f]{0,4}(?![\w:])/gi, '<ip>')
    .replace(/[\w.-]{32,}/g, '<id>');
}

// Calling runs outside the light agent: a native WebRTC fault must not stop chat polling.
export class NativeCalls {
  // settled once the worker started last is over
  gone: Promise<void> = Promise.resolve();
  private child: ChildProcess | null = null;
  // the worker said it joins meetings
  private ready = false;
  // what call_join says, null before the first write
  private published: boolean | null = null;
  private stopped = false;
  private failures = 0;
  private problem = '';
  private call: Call | null = null;
  private notified = 0;
  private loggedCall = 0;
  private meetingEnded = 0;
  private sequence = 0;
  private pending = new Map<number, { resolve: (refusal: string | null) => void; timer: ReturnType<typeof setTimeout> }>();
  constructor(private l: Light) {}

  async start() {
    if (this.stopped || this.child) return;
    this.refreshJoin();
    const l = this.l, dir = path.dirname(l.config.lightTokenFile);
    const discovery = await this.discover(20000, 'calling discovery');
    if (this.stopped) return;
    const audioToken = path.join(dir, 'calling-audio-token');
    // the relay of an account on another computer has a token of its own on the server, good for its slot only
    fs.writeFileSync(audioToken, l.config.env.CALL_AUDIO_TOKEN || randomBytes(32).toString('hex'), { mode: 0o600 });
    // A previous native worker may have died before its terminal DELETE. Remove only its saved UUID.
    const marker = path.join(dir, 'owned-registration.json');
    if (fs.existsSync(marker)) {
      const owned = JSON.parse(fs.readFileSync(marker, 'utf8')) as { endpoint: string; registrar: string };
      if (!/^[a-f0-9-]{36}$/i.test(owned.endpoint) || !/^https:\/\/teams\.microsoft\.com\/registrar\/prod\/v2\/registrations$/i.test(owned.registrar)) throw new Error('invalid calling ownership');
      const deleted = await fetch(`${owned.registrar}/${owned.endpoint}`, { method: 'DELETE', headers: { 'X-Skypetoken': discovery.tokens.skypeToken, 'X-MS-Migration': 'True' }, redirect: 'manual', signal: AbortSignal.timeout(15000) });
      if (!deleted.ok && deleted.status !== 404) throw new Error(`calling cleanup ${deleted.status}`);
      fs.unlinkSync(marker);
    }
    // stopped during the cleanup: a worker started now would outlive its slot in the light host
    if (this.stopped) return;
    const { env: slot, callingHost, callingBundles, callingLibrary, callAudioUrl } = l.config;
    // what the worker needs, and no other setting or secret of this process; Winsock does not load without SystemRoot
    const env: Record<string, string> = {
      ...Object.fromEntries(NETWORK.flatMap((k) => (slot[k] ? [[k, slot[k]]] : []))),
      ...(process.env.SystemRoot && { SystemRoot: process.env.SystemRoot }),
      HOST_STATE: dir, HOST_BUNDLES: callingBundles, WRTC_DIR: callingLibrary, CALLING_OID: l.me.oid, CALLING_NAME: l.me.name,
      CALL_AUDIO_TOKEN_FILE: audioToken, CALL_AUDIO_URL: callAudioUrl, CALL_AUDIO_INTERNAL: '1',
    };
    const options = { env: env as NodeJS.ProcessEnv, stdio: ['ignore', 'ignore', 'pipe', 'ipc'] as ('ignore' | 'pipe' | 'ipc')[], windowsHide: true };
    const child = fork(callingHost, ['--mode=serve'], options);
    const at = Date.now();
    const gone = Promise.withResolvers<void>();
    this.child = child;
    this.gone = gone.promise;
    // bound, so the logs and the store writes of a message keep the slot of the light host
    const over = AsyncResource.bind((how: string, clean: boolean) => {
      if (this.child !== child) return;
      this.exited(how, clean, Date.now() - at);
      gone.resolve();
    });
    child.on('message', AsyncResource.bind((m: unknown) => {
      if (this.child === child) this.told(child, m as Message);
    }));
    child.once('exit', (code, signal) => over(signal ? `signal ${signal}` : `code ${code}`, !signal && code === 0));
    // it did not start; one that runs is left to its exit
    child.on('error', (e: NodeJS.ErrnoException) => {
      if (!child.pid) over(e.code ?? 'error', false);
    });
    if (child.stderr) createInterface({ input: child.stderr }).on('line', AsyncResource.bind((line: string) => log.warn('calling', workerLine(line))));
  }

  // Asks a worker to end: its channel closes, as it does when this process dies. Windows has no signal for it.
  private end(child: ChildProcess) {
    if (child.connected) child.disconnect();
    const kill = setTimeout(() => child.kill('SIGKILL'), KILL_AFTER_MS);
    kill.unref();
    child.once('exit', () => clearTimeout(kill));
  }

  // The addresses and the Skype token of the calls, left for the worker
  private async discover(timeout: number, what: string) {
    const { token, config } = this.l;
    const access = await token.accessToken(SPACES);
    const r = await fetch('https://teams.microsoft.com/api/authsvc/v1.0/authz', { method: 'POST', headers: { Authorization: `Bearer ${access}`, 'x-ms-client-type': 'web' }, signal: AbortSignal.timeout(timeout) });
    if (!r.ok) throw new Error(`${what} ${r.status}`);
    const discovery = (await r.json()) as { tokens: { skypeToken: string } };
    if (!this.stopped) fs.writeFileSync(path.join(path.dirname(config.lightTokenFile), 'discovery.json'), JSON.stringify(discovery), { mode: 0o600 });
    return discovery;
  }

  private told(child: ChildProcess, m: Message) {
    const { l } = this;
    if (m.refreshToken) {
      l.token.renewAll();
      void this.discover(15000, 'calling token refused')
        .then(() => void (child.connected && child.send({ tokenUpdated: true }, () => undefined)))
        .catch((e: unknown) => {
          log.warn('calling', `token refresh failed: ${errorText(e)}, worker ended`);
          this.end(child);
        });
    }
    if (m.stage === 'worker-ready' && !this.stopped) {
      this.ready = !!m.caps?.includes('join');
      l.store.setState(STATE.callAudio, '1');
      this.refreshJoin();
      log.info('calling', 'worker ready', { join: this.ready });
    }
    const problem = m.error || m.fatal || (!m.final && m.failure);
    if (problem) log.warn('calling', workerLine(problem));
    if (m.callAudio) log.info('calling', 'call audio', m.callAudio);
    if (typeof m.command === 'number') this.answered(m.command, m.ok ? null : (m.error ?? ''));
    if (m.call && !this.stopped) this.show(m.call);
  }

  private show(c: Call) {
    const { l } = this;
    this.call = c;
    // a meeting is named by the worker: the chat it joined, never a person of the chat list
    const named = !c.meeting && c.caller && [...l.list.members].find(([, members]) => members.some(m => m === c.caller || m.endsWith(c.caller.replace(/^8:orgid:/, ''))));
    if (named) c.caller = l.list.names.get(named[0]) || c.caller;
    if (c.ended && c.since && this.loggedCall !== c.since) {
      this.loggedCall = c.since;
      l.store.addCall(c.caller, c.since, c.answered ? Math.max(0, Math.floor((Date.now() - c.since) / 1000)) : 0);
    }
    const end = c.meeting?.end;
    if (c.ended && c.since && this.meetingEnded !== c.since && MEETING_END_WORDS.includes(end as MeetingEnd)) {
      this.meetingEnded = c.since;
      l.store.setState(STATE.meetingEnd, JSON.stringify({ since: c.since, caller: c.caller, end, seen: Date.now() }));
    }
    l.store.setState(STATE.call, JSON.stringify(c));
    l.store.setState(STATE.inCall, JSON.stringify(c));
    if (c.ringing && this.notified !== c.since) { this.notified = c.since; void l.notifier.call(c.caller, 'ringing', c.since); }
    if (!c.ringing && this.notified === c.since) { this.notified = 0; void l.notifier.call(c.caller, 'ended', c.since, 0, c.active); }
  }

  // The worker goes: a call it did not say is over ends with it
  private over() {
    const c = this.call;
    this.call = null;
    const seen = Date.now();
    if (c && !c.ended) return this.show({ ...c, seen, ringing: false, active: false, ended: true, ...(c.meeting && { meeting: { count: 0, people: [], phase: 'ended', waiting: 0, end: 'error' } }) });
    const none = JSON.stringify({ caller: '', since: 0, seen, ringing: false, active: false });
    this.l.store.setState(STATE.call, none);
    this.l.store.setState(STATE.inCall, none);
  }

  private exited(how: string, clean: boolean, lasted: number) {
    this.child = null;
    this.ready = false;
    for (const id of [...this.pending.keys()]) this.answered(id, '');
    // stop() wrote it all, and the database may be closed
    if (this.stopped) return;
    this.failures = clean ? 0 : lasted >= STABLE_MS ? 1 : this.failures + 1;
    // clean: the worker recycled itself (idle 45 min) or ended on a stop logged where it was asked
    if (!clean) log.warn('calling', `worker exited (${how}), starting again in ${this.delay() / 1000} s`);
    this.l.store.setState(STATE.callAudio, '0');
    this.refreshJoin();
    this.over();
    this.retry();
  }

  private delay() {
    return Math.min(RETRY_MAX_MS, RETRY_MS * 2 ** Math.max(0, this.failures - 1));
  }

  schedule() {
    this.failures++;
    this.retry();
  }

  private retry() {
    if (this.stopped) return;
    setTimeout(() => {
      if (this.stopped) return;
      this.start().then(() => (this.problem = ''), (e: unknown) => {
        const text = errorText(e);
        if (text !== this.problem) log.warn('calling', `not started, tried again: ${text}`);
        this.problem = text;
        this.schedule();
      });
    }, this.delay()).unref();
  }

  // Meetings can be joined now: a worker that joins them is connected and the account signed in. A relay only (meetingLink):
  // the light host of the server answers for its accounts (webapp-rs, src/agent/calls.rs).
  get joins(): boolean {
    const { l } = this;
    return this.ready && !!this.child?.connected && !!l.meetingLink && !!l.me.oid && !l.signedOut;
  }

  refreshJoin() {
    const on = this.joins;
    if (this.published === on) return;
    this.published = on;
    this.l.store.setState(STATE.callJoin, on ? '1' : '0');
  }

  private answered(id: number, refusal: string | null) {
    const p = this.pending.get(id);
    if (!p) return;
    clearTimeout(p.timer);
    this.pending.delete(id);
    p.resolve(refusal);
  }

  // Whether the worker did it
  async command(op: string, args: Record<string, unknown>) {
    return (await this.ask(op, args)) === null;
  }

  // The same with why not: null once done, else the text of the refusal, empty when the worker gave none
  ask(op: string, args: Record<string, unknown>): Promise<string | null> {
    const child = this.child;
    if (!child?.connected) return Promise.resolve('');
    const id = ++this.sequence;
    return new Promise(resolve => {
      const timer = setTimeout(() => {
        log.warn('calling', `worker did not answer ${op} in 30 s, worker ended`);
        this.end(child);
        this.answered(id, '');
      }, 30000);
      this.pending.set(id, { resolve, timer });
      child.send({ id, op, ...args }, (e) => e && this.answered(id, ''));
    });
  }

  // The calls end: written at once, while the worker leaves the call and removes its registration (gone)
  stop() {
    if (this.stopped) return;
    this.stopped = true;
    this.ready = false;
    this.l.store.setState(STATE.callAudio, '0');
    this.refreshJoin();
    if (!this.child) return;
    this.over();
    this.end(this.child);
  }
}
