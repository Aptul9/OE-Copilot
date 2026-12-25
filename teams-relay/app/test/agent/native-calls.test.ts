import { EventEmitter } from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it, vi, afterEach } from 'vitest';
import { tempDir } from '../helpers';
const spawn = vi.hoisted(() => vi.fn());
vi.mock('node:child_process', () => ({ fork: spawn }));
import { NativeCalls, workerLine } from '@/agent/light/native-calls';
import type { Light } from '@/agent/light/context';
import { inSlot } from '@/agent/slot-scope';
import { STATE } from '@/shared/slot-db/state';
afterEach(() => { vi.unstubAllGlobals(); vi.restoreAllMocks(); });
describe('native calling parent', () => {
 it('starts isolated child, advertises readiness, records state and correlates commands', async () => {
  const dir=tempDir(), state=new Map<string,string>();
  const child=Object.assign(new EventEmitter(),{connected:true,send:vi.fn(),kill:vi.fn(),disconnect:vi.fn()});
  spawn.mockReturnValue(child);
  vi.stubGlobal('fetch',vi.fn(async()=>Response.json({tokens:{skypeToken:'test'},regionGtms:{}})));
  const notifier={call:vi.fn(async()=>1)};
  const store={setState:(k:string,v:string)=>state.set(k,v),addCall:vi.fn()};
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),slot:7,callingHost:'/opt/calling-host.mjs',callingBundles:'/opt/calling',callingLibrary:'/opt',callAudioUrl:'wss://relay.example/api/call/audio/socket?a=7',env:{ACCOUNT:'7',DOMAIN:'relay.example'}},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access'},list:{members:new Map([['thread',['8:orgid:peer']]]),names:new Map([['thread','Peer']])},store,notifier} as unknown as Light;
  const calls=new NativeCalls(l);await calls.start();
  expect(spawn.mock.calls[0][0]).toBe('/opt/calling-host.mjs');
  expect(spawn.mock.calls[0][1]).toEqual(['--mode=serve']);
  expect(spawn.mock.calls[0][2].env).toMatchObject({ HOST_BUNDLES: '/opt/calling', WRTC_DIR: '/opt', CALL_AUDIO_URL: 'wss://relay.example/api/call/audio/socket?a=7', CALLING_OID: 'owned' });
  child.emit('message',{stage:'worker-ready'});expect(state.get(STATE.callAudio)).toBe('1');
  child.emit('message',{call:{caller:'8:orgid:peer',since:123,seen:124,ringing:true,active:false}});
  expect(JSON.parse(state.get(STATE.call)! ).caller).toBe('Peer');expect(notifier.call).toHaveBeenCalledWith('Peer','ringing',123);
  const result=calls.command('answer',{since:123});const sent=child.send.mock.calls[0][0];
  child.emit('message',{command:sent.id,ok:true});expect(await result).toBe(true);
  child.emit('message',{call:{caller:'8:orgid:peer',since:123,seen:130,ringing:false,active:false,ended:true,answered:true}});
  expect(store.addCall).toHaveBeenCalledTimes(1);
  const token=fs.readFileSync(path.join(dir,'calling-audio-token'),'utf8');expect(token).toHaveLength(64);
  calls.stop();child.emit('exit',0);expect(state.get(STATE.callAudio)).toBe('0');
 });
 it('keeps the slot of the light host in what a message from the child logs', async () => {
  const dir=tempDir();
  const child=Object.assign(new EventEmitter(),{connected:true,send:vi.fn(),kill:vi.fn(),disconnect:vi.fn()});
  spawn.mockReturnValue(child);
  vi.stubGlobal('fetch',vi.fn(async()=>Response.json({tokens:{skypeToken:'test'},regionGtms:{}})));
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),slot:6,callingHost:'/opt/calling-host.mjs',callingBundles:'/opt/calling',callingLibrary:'/opt',callAudioUrl:'',env:{}},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access'},list:{members:new Map(),names:new Map()},store:{setState:vi.fn()},notifier:{}} as unknown as Light;
  const calls=new NativeCalls(l);
  await inSlot(6,()=>calls.start());
  const err=vi.spyOn(console,'error').mockImplementation(()=>undefined);
  child.emit('message',{error:'worker said no'});
  expect(err).toHaveBeenCalledWith('[6] calling: worker said no');
  calls.stop();
 });
 it('says why it ends the worker on a failed token refresh, and that a worker it did not stop went away', async () => {
  const dir=tempDir();
  const child=Object.assign(new EventEmitter(),{connected:true,send:vi.fn(),kill:vi.fn(),disconnect:vi.fn()});
  spawn.mockReturnValue(child);
  let authz=0;
  vi.stubGlobal('fetch',vi.fn(async()=> ++authz===1 ? Response.json({tokens:{skypeToken:'test'},regionGtms:{}}) : new Response('no',{status:403})));
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),slot:3,callingHost:'/opt/calling-host.mjs',callingBundles:'/opt/calling',callingLibrary:'/opt',callAudioUrl:'',env:{}},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access',renewAll:vi.fn()},list:{members:new Map(),names:new Map()},store:{setState:vi.fn()},notifier:{}} as unknown as Light;
  const calls=new NativeCalls(l);
  await inSlot(3,()=>calls.start());
  const err=vi.spyOn(console,'error').mockImplementation(()=>undefined);
  child.emit('message',{refreshToken:true});
  await vi.waitFor(()=>expect(child.disconnect).toHaveBeenCalled());
  expect(err).toHaveBeenCalledWith('[3] calling: token refresh failed: calling token refused 403, worker ended');
  child.emit('exit',null,'SIGTERM');
  expect(err).toHaveBeenCalledWith('[3] calling: worker exited (signal SIGTERM), starting again in 10 s');
  calls.stop();
 });
 it('says nothing when the worker recycles itself (exit 0), and says why it ends a worker that does not answer a command', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  const dir=tempDir();
  const child=Object.assign(new EventEmitter(),{connected:true,send:vi.fn(),kill:vi.fn(),disconnect:vi.fn()});
  spawn.mockReturnValue(child);
  vi.stubGlobal('fetch',vi.fn(async()=>Response.json({tokens:{skypeToken:'test'},regionGtms:{}})));
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),slot:2,callingHost:'/opt/calling-host.mjs',callingBundles:'/opt/calling',callingLibrary:'/opt',callAudioUrl:'',env:{}},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access'},list:{members:new Map(),names:new Map()},store:{setState:vi.fn()},notifier:{}} as unknown as Light;
  const calls=new NativeCalls(l);
  await inSlot(2,()=>calls.start());
  const err=vi.spyOn(console,'error').mockImplementation(()=>undefined);
  // fake timers do not carry the slot scope: the line is checked without its [2]
  const answered=calls.command('answer',{since:1});
  vi.advanceTimersByTime(30000);
  expect(await answered).toBe(false);
  expect(child.disconnect).toHaveBeenCalled();
  expect(err).toHaveBeenCalledWith('calling: worker did not answer answer in 30 s, worker ended');
  err.mockClear();
  child.emit('exit',0,null);
  expect(err).not.toHaveBeenCalled();
  calls.stop();
  vi.useRealTimers();
 });
 it('starts no worker when it was stopped while it cleaned up the registration of the last one', async () => {
  const dir=tempDir();
  fs.writeFileSync(path.join(dir,'owned-registration.json'),JSON.stringify({endpoint:'0f8fad5b-d9cb-469f-a165-70867728950e',registrar:'https://teams.microsoft.com/registrar/prod/v2/registrations'}));
  spawn.mockClear();
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),slot:5,callingHost:'/opt/calling-host.mjs',callingBundles:'/opt/calling',callingLibrary:'/opt',callAudioUrl:'',env:{}},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access'},list:{members:new Map(),names:new Map()},store:{setState:vi.fn()},notifier:{}} as unknown as Light;
  const calls=new NativeCalls(l);
  vi.stubGlobal('fetch',vi.fn(async(url:string)=>{ if(String(url).includes('/registrar/')){ calls.stop(); return new Response(null,{status:204}); } return Response.json({tokens:{skypeToken:'test'},regionGtms:{}}); }));
  await calls.start();
  expect(spawn).not.toHaveBeenCalled();
 });

 // a relay: its program, its token on the server, the link of the meetings
 function relay() {
  const dir=tempDir(), state=new Map<string,string>();
  const child=Object.assign(new EventEmitter(),{connected:true,pid:1,send:vi.fn(),kill:vi.fn(),disconnect:vi.fn()});
  spawn.mockReset().mockReturnValue(child);
  vi.stubGlobal('fetch',vi.fn(async()=>Response.json({tokens:{skypeToken:'test'},regionGtms:{}})));
  const store={setState:vi.fn((k:string,v:string)=>void state.set(k,v)),addCall:vi.fn()};
  const notifier={call:vi.fn(async()=>1)};
  const env={ACCOUNT:'1',DB_PATH:path.join(dir,'relay.db'),CALL_AUDIO_TOKEN:'token-of-the-relay',HTTPS_PROXY:'http://proxy.example:3128',ALERT_SIGN_IN:'x'};
  const l={config:{lightTokenFile:path.join(dir,'light-token.json'),callingHost:'/relay/scripts/calling-live-host.mjs',callingBundles:'/relay/calling',callingLibrary:'/relay',callAudioUrl:'wss://relay.example/api/call/audio/socket',env},me:{oid:'owned',name:'Owner'},token:{accessToken:async()=> 'access'},list:{members:new Map([['thread',['8:orgid:peer']]]),names:new Map([['thread','Peer']])},store,notifier,signedOut:false,meetingLink:async()=>null} as unknown as Light;
  const row=(k:string)=>JSON.parse(state.get(k)??'null') as Record<string,unknown>|null;
  return {dir,state,child,store,notifier,l,row,calls:new NativeCalls(l)};
 }
 it('gives the worker of a relay what it needs and none of its secrets; the token of the sound in a file', async () => {
  const {dir,calls}=relay();
  await calls.start();
  const [command,args,options]=spawn.mock.calls[0] as [string,string[],{env:Record<string,string>}];
  expect([command,args]).toEqual(['/relay/scripts/calling-live-host.mjs',['--mode=serve']]);
  const token=path.join(dir,'calling-audio-token');
  expect(options.env).toEqual({HTTPS_PROXY:'http://proxy.example:3128',HOST_STATE:dir,HOST_BUNDLES:'/relay/calling',WRTC_DIR:'/relay',CALL_AUDIO_INTERNAL:'1',CALLING_OID:'owned',CALLING_NAME:'Owner',CALL_AUDIO_TOKEN_FILE:token,CALL_AUDIO_URL:'wss://relay.example/api/call/audio/socket'});
  expect(fs.readFileSync(token,'utf8')).toBe('token-of-the-relay');
  calls.stop();
 });
 it('says that meetings can be joined only while a worker that joins them is there and the account is signed in', async () => {
  const {state,child,l,calls,store}=relay();
  await calls.start();
  expect(state.get(STATE.callJoin)).toBe('0');
  child.emit('message',{stage:'worker-ready'});
  expect([state.get(STATE.callAudio),state.get(STATE.callJoin)]).toEqual(['1','0']);
  child.emit('message',{stage:'worker-ready',caps:['join']});
  expect(state.get(STATE.callJoin)).toBe('1');
  l.signedOut=true;calls.refreshJoin();
  expect(state.get(STATE.callJoin)).toBe('0');
  l.signedOut=false;calls.refreshJoin();
  expect(state.get(STATE.callJoin)).toBe('1');
  child.emit('exit',null,'SIGKILL');
  expect([state.get(STATE.callAudio),state.get(STATE.callJoin)]).toEqual(['0','0']);
  // an account of the server, whose light host answers for it
  const other=relay();
  delete other.l.meetingLink;
  await other.calls.start();
  other.child.emit('message',{stage:'worker-ready',caps:['join']});
  expect([other.state.get(STATE.callAudio),other.state.get(STATE.callJoin)]).toEqual(['1','0']);
  calls.stop();other.calls.stop();
  // the database may be closed by the time the worker is over
  const written=store.setState.mock.calls.length;
  child.emit('exit',0,null);child.emit('message',{call:{caller:'x',since:9,ringing:true}});
  expect(store.setState.mock.calls.length).toBe(written);
 });
 it('keeps the name of a meeting and writes how it ended, once', async () => {
  const {child,row,store,notifier,calls}=relay();
  await calls.start();
  const call={caller:'Weekly sync',since:1000,ringing:false,active:true,ended:false,answered:false,muted:true,meeting:{phase:'in',count:1,waiting:0,people:[{name:'Anna Rossi',muted:false,lobby:false}]}};
  child.emit('message',{call:{...call,seen:1500}});
  expect(row(STATE.inCall)).toEqual({...call,seen:1500});
  expect(row(STATE.meetingEnd)).toBeNull();
  const ended={...call,active:false,ended:true,answered:true,meeting:{phase:'ended',end:'removed',count:0,waiting:0,people:[]}};
  child.emit('message',{call:{...ended,seen:2000}});
  child.emit('message',{call:{...ended,seen:2500}});
  expect(row(STATE.meetingEnd)).toEqual({since:1000,caller:'Weekly sync',end:'removed',seen:expect.any(Number)});
  expect(store.setState.mock.calls.filter(([k])=>k===STATE.meetingEnd)).toHaveLength(1);
  expect(store.addCall).toHaveBeenCalledTimes(1);
  expect(notifier.call).not.toHaveBeenCalled();
  calls.stop();
 });
 it.each([['a crash',(c:EventEmitter)=>void c.emit('exit',null,'SIGSEGV')],['a stop',null]] as const)('ends the call in progress with the worker: %s', async (_,crash) => {
  vi.spyOn(console,'error').mockImplementation(()=>undefined);
  const {child,row,notifier,calls}=relay();
  await calls.start();
  child.emit('message',{call:{caller:'Teams meeting',since:1000,seen:1500,ringing:false,active:true,ended:false,answered:true,muted:false,meeting:{phase:'in',count:3,waiting:0,people:[]}}});
  if (crash) crash(child); else calls.stop();
  expect(row(STATE.inCall)).toMatchObject({caller:'Teams meeting',since:1000,active:false,ended:true,meeting:{phase:'ended',end:'error'}});
  expect(row(STATE.meetingEnd)).toMatchObject({since:1000,end:'error'});
  // what the worker still reports while it leaves is not the state any more
  child.emit('message',{call:{caller:'Teams meeting',since:1000,seen:1600,active:true}});
  expect(row(STATE.inCall)).toMatchObject({active:false});
  calls.stop();
  // a call that rang: the devices stop ringing
  const other=relay();
  await other.calls.start();
  other.child.emit('message',{call:{caller:'8:orgid:peer',since:5,seen:6,ringing:true,active:false}});
  if (crash) crash(other.child); else other.calls.stop();
  expect(other.notifier.call.mock.calls).toEqual([['Peer','ringing',5],['Peer','ended',5,0,false]]);
  expect(other.row(STATE.call)).toMatchObject({ringing:false});
  other.calls.stop();
  expect(notifier.call).not.toHaveBeenCalled();
 });
 it('starts again after a longer wait each time the worker does not last, and after a start that failed', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  const said=vi.spyOn(console,'error').mockImplementation(()=>undefined);
  const {child,calls}=relay();
  await calls.start();
  for (const s of [10,20,40,60,60]) {
   spawn.mockClear();
   child.emit('exit',1,null);
   expect(said).toHaveBeenLastCalledWith(`calling: worker exited (code 1), starting again in ${s} s`);
   await vi.advanceTimersByTimeAsync(s*1000-1);
   expect(spawn).not.toHaveBeenCalled();
   vi.mocked(fetch).mockResolvedValueOnce(Response.json({tokens:{skypeToken:'test'},regionGtms:{}}));
   await vi.advanceTimersByTimeAsync(2);
   await vi.waitFor(()=>expect(spawn).toHaveBeenCalledTimes(1));
  }
  // it ended by itself with nothing wrong: from the first wait again, and a failure to start is told once
  child.emit('exit',0,null);
  said.mockClear();spawn.mockClear();
  vi.mocked(fetch).mockResolvedValue(new Response('no',{status:403}));
  await vi.advanceTimersByTimeAsync(200_000);
  expect(said.mock.calls).toEqual([['calling: not started, tried again: calling discovery 403']]);
  expect(spawn).not.toHaveBeenCalled();
  calls.stop();
  vi.useRealTimers();
 });
 it('closes the channel of a worker that has to end, and kills one still there after 25 s', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  const {child,calls}=relay();
  await calls.start();
  calls.stop();calls.stop();
  expect(child.disconnect).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(24_999);
  expect(child.kill).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(child.kill.mock.calls).toEqual([['SIGKILL']]);
  child.emit('exit',null,'SIGKILL');
  await calls.gone;
  const polite=relay();
  await polite.calls.start();polite.calls.stop();polite.child.emit('exit',0,null);
  await vi.advanceTimersByTimeAsync(30_000);
  expect(polite.child.kill).not.toHaveBeenCalled();
  vi.useRealTimers();
 });
 it.each([
  ['media Connected, pair 192.0.2.7:5004, rtp sent 5','media Connected, pair <ip>:5004, rtp sent 5'],
  ['join failed for https://teams.microsoft.com/meet/123456789012?p=abc123 now','join failed for <url> now'],
  ['peer 8:orgid:00000000-0000-4000-8000-000000000001 gone\n    at main (/x.mjs:1)','peer 8:orgid:<id> gone'],
  ['thread 19:meeting_ZmljdGl0aW91cw@thread.v2','thread <address>'],
  ['candidate 2001:db8:0:0:0:0:0:1 lost','candidate <ip> lost'],
  ['outgoing call did not start','outgoing call did not start'],
 ])('logs a line of the worker without persons, meetings and addresses: %s', (line,shown)=>expect(workerLine(line)).toBe(shown));
 it('tells why the worker refused, and nothing when it is not there', async () => {
  const {child,calls}=relay();
  expect(await calls.ask('join',{})).toBe('');
  await calls.start();
  const asked=calls.ask('join',{via:'link'});
  child.emit('message',{command:1,ok:false,error:'call already active'});
  expect(await asked).toBe('call already active');
  const lost=calls.ask('hangup',{});
  child.emit('exit',null,'SIGKILL');
  expect(await lost).toBe('');
  calls.stop();
 });
});
