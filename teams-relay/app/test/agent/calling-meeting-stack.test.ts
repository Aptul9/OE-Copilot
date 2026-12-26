// The meetings of the calling worker as it is: the real process with the calling stack of Teams web, on fake Teams
// services (fake-teams.ts). CALLING_FILES: the folder scripts/fetch-calling.mjs filled; without it nothing here runs,
// and the files are never part of the repository.
import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { tempDir } from "../helpers";
import { APP_TONE, CODE, FakeTeams, FAR_TONE, member, named, NEXT_TONE, ORGANIZER, ORGANIZER_NAME, OWN, PASSCODE, TENANT, THREAD, TOKEN, until, waiting, Worker } from "./fake-teams";
import { sections } from "./teams-sdp";

const BUNDLES = process.env.CALLING_FILES ?? "";
const there = ["cmd-trouter.js", "calling-pluginless.js"].every((f) => BUNDLES && fs.existsSync(path.join(BUNDLES, f)));
const IDS = { via: "chat", expect: THREAD, name: "Weekly sync", target: { thread: THREAD, tenant: TENANT, organizer: ORGANIZER } };
const LINK = { via: "link", target: { code: CODE, passcode: PASSCODE } };
const pause = (ms: number) => new Promise((r) => setTimeout(r, ms));

describe.skipIf(!there)("a meeting on the calling stack", { timeout: 60_000 }, () => {
  let teams: FakeTeams;
  let worker: Worker;
  let state: string;
  const start = async (env?: Record<string, string>) => {
    teams = await FakeTeams.start();
    state = tempDir();
    worker = await Worker.start(teams, state, BUNDLES, undefined, env);
  };
  const asked = async (args: object) => {
    expect(await worker.command("join", args)).toBeNull();
    await until("the join is posted", () => teams.join);
  };
  const inside = async (args: object = IDS) => {
    await asked(args);
    const far = await teams.accept(false);
    await worker.phase("in");
    return far;
  };
  // nothing of the sound of the app for a second
  const quiet = async (far: { heard: { clear(): void; peak(): number } }) => {
    await pause(300);
    far.heard.clear();
    await pause(1000);
    expect(far.heard.peak()).toBeLessThan(300);
  };

  afterEach(async () => {
    if (worker && !worker.exit) await worker.stop();
    teams?.close();
    expect(teams?.errors ?? []).toEqual([]);
    expect(worker?.exit).toBe("0");
  });

  it("is let in from the lobby by messages that come zipped", async () => {
    await start();
    teams.zipped = true;
    await asked(IDS);
    await teams.accept(true);
    await worker.phase("lobby");
    expect(await worker.command("mute", { on: false })).toBeNull();
    const mixer = await teams.admit();
    expect(await worker.phase("in")).toMatchObject({ answered: true });
    await until("the mixer hears the app", () => mixer.heard.plays(APP_TONE));
    expect(await worker.command("hangup")).toBeNull();
    await worker.phase("ended");
  });

  it("joins by ids, waits in the lobby, is let in on another peer, sounds both ways and leaves", async () => {
    await start();
    await asked(IDS);
    expect(worker.said.find((m) => m.stage === "worker-ready")).toEqual({ stage: "worker-ready", caps: ["join"] });

    const [subscribe, join] = [teams.posts("epconv")[0].body!, teams.join!];
    expect(subscribe).toMatchObject({ groupChat: { threadId: THREAD, messageId: "0" }, meetingInfo: { organizerId: ORGANIZER, tenantId: TENANT } });
    expect(subscribe.callInvitation).toBeUndefined();
    // join_body of webapp-rs/src/calling/signaling.rs
    expect(join).toMatchObject({
      conversationRequest: { conversationType: null, suppressDialout: true, roster: { type: "Delta" }, properties: { allowConversationWithoutHost: true, enableGroupCallEventMessages: true, enableGroupCallUpgradeMessage: false, enableGroupCallMeetupGeneration: false } },
      participants: { from: { id: OWN, displayName: "Sam Self", languageId: "en-US" } }, capabilities: null, endpointCapabilities: 1255, endpointMetadata: {}, groupContext: null,
      groupChat: { threadId: THREAD, messageId: "0" }, meetingInfo: { organizerId: ORGANIZER, tenantId: TENANT },
      endpointState: { state: { isMuted: true } },
      callInvitation: { callModalities: ["Audio"], replaces: null, transferor: null, mediaContent: { contentType: "application/sdp-ngc-1.0" } },
    });
    expect(Object.keys(join.callInvitation.links).sort()).toEqual(["acceptance", "end", "mediaAnswer", "progress", "redirection"]);
    expect(join.participants.from.participantId).toBe(subscribe.participants.from.participantId);
    // a sound and no picture, neither sent nor received
    const streams = sections(join.callInvitation.mediaContent.blob).slice(1).map((m) => m[0].split(" ").slice(0, 2).join(" "));
    expect(streams.filter((m) => m.startsWith("m=audio") && m !== "m=audio 0")).toHaveLength(1);
    expect(streams.filter((m) => m.startsWith("m=video") && m !== "m=video 0")).toEqual([]);

    const lobby = await teams.accept(true);
    await worker.phase("lobby");
    await teams.roster({ [`8:orgid:${ORGANIZER}`]: member(ORGANIZER_NAME, 5), [OWN]: waiting("Sam Self", 5) }, 1);
    await until("the organizer shows", () => worker.call.meeting!.count === 1);
    expect(worker.call).toMatchObject({ caller: "Weekly sync", ringing: false, active: true, ended: false, answered: false, muted: true, meeting: { phase: "lobby", waiting: 1, people: [{ name: ORGANIZER_NAME, muted: false, lobby: false }] } });

    // the wish to speak is kept, and nothing of the microphone goes out before the admission
    expect(await worker.command("mute", { on: false })).toBeNull();
    await quiet(lobby);
    expect(worker.call.muted).toBe(false);
    expect(teams.posts("updateEndpointState")).toEqual([]);

    const mixer = await teams.admit();
    expect(await worker.phase("in")).toMatchObject({ answered: true, meeting: { count: 2, waiting: 0 } });
    await until("the mixer hears the app", () => mixer.heard.plays(APP_TONE));
    await until("the app hears the mixer", () => teams.speaker.plays(NEXT_TONE));
    expect(teams.posts("updateEndpointState").map((p) => p.body!.endpointState.state.isMuted)).toEqual([false]);

    expect(await worker.command("mute", { on: true })).toBeNull();
    await quiet(mixer);
    expect(worker.call.muted).toBe(true);

    expect(await worker.command("hangup")).toBeNull();
    expect(await worker.phase("ended")).toMatchObject({ active: false, ended: true, answered: true, meeting: { end: "left", count: 0, waiting: 0, people: [] } });
    await until("the meeting is left", () => teams.posts("leave").length);
    expect(worker.calls.filter((c) => c.ended)).toHaveLength(1);
    expect(teams.posts("leave")).toHaveLength(1);
  });

  it("joins by a code and its passcode, of a meeting that hides its thread", async () => {
    await start();
    teams.thread = null;
    await inside(LINK);
    for (const body of [teams.posts("epconv")[0].body!, teams.join!]) expect(body.meetingData).toEqual({ meetingCode: CODE, passcode: PASSCODE });
    expect(teams.join!.groupChat).toBeNull();
    expect(worker.call.caller).toBe("Teams meeting");
    await until("the app hears the meeting", () => teams.speaker.plays(FAR_TONE));
  });

  it("sends the code a chat gave with its ids, with the join only", async () => {
    await start();
    await asked({ ...IDS, target: { ...IDS.target, data: { meetingCode: CODE, passcode: PASSCODE } } });
    expect(teams.posts("epconv")[0].body!.meetingData ?? null).toBeNull();
    expect(teams.join).toMatchObject({ meetingData: { meetingCode: CODE, passcode: PASSCODE }, groupChat: { threadId: THREAD } });
  });

  it.each([["denied", true, 0, 5300], ["denied", true, 603, 0], ["removed", false, 0, 5000], ["ended", false, 0, 5030], ["ended", false, 487, 0]])("is told it is %s (in the lobby: %s, code %d %d)", async (end, lobby, code, subCode) => {
    await start();
    await asked(IDS);
    await teams.accept(lobby);
    await worker.phase(lobby ? "lobby" : "in");
    await teams.end(code, subCode);
    expect(await worker.phase("ended")).toMatchObject({ answered: !lobby, meeting: { end } });
    // over for both sides: the next join can start
    while ((await worker.command("join", IDS)) !== null) await pause(200);
  });

  it.each([
    ["not-found", LINK, "epconv", 404], ["not-found", LINK, "epconv", 400], ["refused", LINK, "epconv", 403], ["error", IDS, "epconv", 400],
    ["refused", IDS, "controller", 403], ["error", IDS, "controller", 500],
  ])("ends as %s when Teams answers %j at %s with %d", async (end, args, name, status) => {
    await start();
    teams.status[name] = status;
    expect(await worker.command("join", args)).toBeNull();
    expect(await worker.phase("ended", 20_000)).toMatchObject({ answered: false, meeting: { end } });
  });

  it("does not stay in another meeting than the one of the chat", async () => {
    await start();
    teams.thread = "19:meeting_b3RoZXI@thread.v2";
    expect(await worker.command("join", IDS)).toBeNull();
    expect((await worker.phase("ended")).meeting!.end).toBe("mismatch");
    expect(teams.posts("controller")).toEqual([]);
    await until("the subscription is left", () => teams.posts("leave").length === 1);
  });

  it.each(["enforceConsentToJoin", "enableCaptcha"])("gives no answer for its owner (%s)", async (asks) => {
    await start();
    teams.subscribed = { selfParticipant: { [asks]: true } };
    expect(await worker.command("join", IDS)).toBeNull();
    expect((await worker.phase("ended")).meeting!.end).toBe("refused");
    expect(teams.posts("controller")).toEqual([]);
  });

  it.each(["epconv", "controller"])("hangs up while Teams has not answered (%s), and leaves once it has", async (name) => {
    await start();
    const release = teams.hold(name);
    expect(await worker.command("join", IDS)).toBeNull();
    await until("the request is there", () => teams.posts(name).length);
    expect(await worker.command("hangup")).toBeNull();
    expect((await worker.phase("ended")).meeting!.end).toBe("cancelled");
    // the call is over for the app, and still being left
    expect(await worker.command("hangup")).toBe("no current call");
    expect(await worker.command("join", IDS)).toBe("call already active");
    release();
    await until("what was opened is left", () => teams.posts("leave").length === 1);
  });

  it("hangs up in the lobby as cancelled", async () => {
    await start();
    await asked(IDS);
    await teams.accept(true);
    await worker.phase("lobby");
    expect(await worker.command("hangup")).toBeNull();
    expect(await worker.phase("ended")).toMatchObject({ answered: false, meeting: { end: "cancelled" } });
    await until("the lobby is left", () => teams.posts("leave").length === 1);
  });

  it("places an ordinary call as before, and refuses another without harm to it", async () => {
    await start();
    const placed = worker.command("call", { peer: `8:orgid:${ORGANIZER}`, thread: "", name: ORGANIZER_NAME });
    // the stack gives the relays their time first, and there are none here
    await until("the call is placed", () => teams.join, 25_000);
    expect(teams.join!.conversationRequest.suppressDialout).toBe(false);
    const far = await teams.accept(false);
    expect(await placed).toBeNull();
    await until("it is answered", () => worker.call.answered);
    await until("the far end hears the app", () => far.heard.plays(APP_TONE));
    await until("the app hears the far end", () => teams.speaker.plays(FAR_TONE));
    expect(await worker.command("join", LINK)).toBe("call already active");
    expect(await worker.command("call", { peer: OWN, thread: "", name: "x" })).toBe("call already active");
    await pause(700);
    expect(worker.call).toMatchObject({ active: true, ended: false, caller: ORGANIZER_NAME });
    expect(worker.call.meeting).toBeUndefined();
    expect(await worker.command("hangup")).toBeNull();
    await until("it is over", () => worker.call.ended);
    // and a meeting after it
    teams.seen.length = 0;
    await inside();
  });

  it("answers an ordinary call as before, and joins a meeting after it", async () => {
    await start();
    const far = await teams.ring();
    const { since } = await until("it rings", () => (worker.calls.at(-1)?.ringing ? worker.call : null));
    expect(await worker.command("join", IDS)).toBe("call already active");
    const answered = worker.command("answer", { since });
    const accepted = (await until("the call is accepted", () => teams.posts("acceptance")[0], 25_000)).body!;
    await far.take(accepted.callAcceptance.mediaContent.blob);
    expect(await answered).toBeNull();
    await until("the far end hears the app", () => far.heard.plays(APP_TONE));
    await until("the app hears the far end", () => teams.speaker.plays(FAR_TONE));
    await teams.push(teams.posts("attach")[0].body!.attach.links.end, { callEnd: { code: 0, subCode: 0, phrase: "synthetic" } });
    await until("it is over", () => worker.call.ended);
    teams.seen.length = 0;
    await inside();
  });

  it("stays in a meeting that asks for consent once it is in it, and gives none", async () => {
    await start();
    await inside();
    teams.subscribed = { selfParticipant: { enforceConsentToJoin: true } };
    await teams.push(teams.join!.conversationRequest.links.conversationUpdate, teams.update());
    await pause(1200);
    expect(worker.call.meeting!.phase).toBe("in");
    expect(JSON.stringify(teams.seen.slice(-3))).not.toMatch(/consent/i);
  });

  it("does not ring in a meeting", async () => {
    await start();
    await inside();
    await teams.ring();
    await pause(700);
    expect(worker.calls.every((c) => !c.ringing)).toBe(true);
    expect(teams.posts("attach")).toEqual([]);
    expect(worker.call.meeting!.phase).toBe("in");
  });

  it("holds one call, and refuses what does not fit it", async () => {
    await start();
    expect(await worker.command("join", { via: "link", target: { code: "12" } })).toBe("bad target");
    expect(await worker.command("hangup")).toBe("no current call");
    expect(teams.posts("epconv")).toEqual([]);
    await inside();
    expect(await worker.command("join", LINK)).toBe("call already active");
    expect(await worker.command("call", { peer: OWN, thread: "", name: "x" })).toBe("call already active");
    expect(await worker.command("answer", { since: 1 })).toBe("not an incoming call");
    expect(await worker.command("mute", {})).toBe("mute: on");
    expect(await worker.command("dance")).toBe("unknown command");
    await pause(700);
    expect(worker.call.meeting!.phase).toBe("in");
  });

  it("shows a mute by the organizer, stays silent, and speaks again when the user asks", async () => {
    await start();
    const far = await inside();
    await worker.command("mute", { on: false });
    await until("the meeting hears the app", () => far.heard.plays(APP_TONE));
    await teams.roster(teams.own(false, true));
    await until("the mute shows", () => worker.call.muted);
    await quiet(far);
    expect(await worker.command("mute", { on: false })).toBeNull();
    // Teams shows it once it took it
    await until("Teams is asked", () => teams.posts("unmute").length === 1);
    await teams.roster(teams.own(false, false));
    await until("the meeting hears the app again", () => far.heard.plays(APP_TONE));
    expect(worker.call.muted).toBe(false);
  });

  it("opens the microphone only once Teams has taken the unmute", async () => {
    await start();
    const far = await inside();
    const release = teams.hold("updateEndpointState");
    expect(await worker.command("mute", { on: false })).toBeNull();
    await until("Teams is asked", () => teams.posts("updateEndpointState").length);
    await quiet(far);
    release();
    await until("the meeting hears the app", () => far.heard.plays(APP_TONE));
  });

  it("stays muted when Teams refuses the unmute", async () => {
    await start();
    const far = await inside();
    teams.status.updateEndpointState = 403;
    expect(await worker.command("mute", { on: false })).toBeNull();
    await until("the wish shows", () => !worker.call.muted);
    await quiet(far);
    await until("it is muted again", () => worker.call.muted, 20_000);
    await quiet(far);
    expect(worker.call.meeting!.phase).toBe("in");
  });

  it("goes through a hold of the meeting", async () => {
    await start();
    const far = await inside();
    await worker.command("mute", { on: false });
    await until("the meeting hears the app", () => far.heard.plays(APP_TONE));
    expect(await teams.reoffer(far, "inactive")).toMatch(/a=inactive/);
    await pause(700);
    await teams.reoffer(far, "sendrecv");
    far.heard.clear();
    teams.speaker.clear();
    await until("the meeting hears the app again", () => far.heard.plays(APP_TONE));
    await until("the app hears the meeting again", () => teams.speaker.plays(FAR_TONE));
    expect(worker.call.meeting!.phase).toBe("in");
  });

  it("moves its links to a new address of Trouter, and the meeting goes on", async () => {
    await start();
    const far = await inside();
    await worker.command("mute", { on: false });
    await until("the meeting hears the app", () => far.heard.plays(APP_TONE));
    teams.drop();
    const moved = (await until("the links are given again", () => teams.posts("notificationLinks").find((p) => JSON.stringify(p.body).includes("/conn2/")), 20_000)).body!;
    await until("the call leg has the new address", () => teams.posts("callLeg").some((p) => JSON.stringify(p.body).includes("/conn2/")));
    await teams.roster({ [`8:orgid:${ORGANIZER}`]: member(ORGANIZER_NAME, 300) }, 0, moved.roster.rosterUpdate);
    await until("a person shows through the new address", () => worker.call.meeting!.people.some((p) => p.name === ORGANIZER_NAME));
    far.heard.clear();
    await until("the meeting still hears the app", () => far.heard.plays(APP_TONE));
    await teams.push(moved.links.conversationEnd, { conversationEnd: { reason: "synthetic" }, callEnd: { code: 0, subCode: 5000 } });
    expect((await worker.phase("ended")).meeting!.end).toBe("removed");
  });

  it("joins without the sound of the app, and sends nothing", async () => {
    await start();
    teams.hub = false;
    const far = await inside();
    await worker.command("mute", { on: false });
    await quiet(far);
    expect(worker.stderr).toContain("calling: audio hub unavailable");
  });

  it("leaves the meeting and its registration when it is stopped", async () => {
    await start();
    await inside();
    await worker.stop();
    expect(teams.posts("leave")).toHaveLength(1);
    expect(teams.seen.filter((s) => s.method === "DELETE" && s.path.includes("/registrations/"))).toHaveLength(1);
    expect(fs.existsSync(path.join(state, "owned-registration.json"))).toBe(false);
  });

  it.each(["0", "1"])("writes no link, code, passcode, name or token, in a file or a line of the log (CALLING_STACK_LOG=%s)", async (logged) => {
    await start({ CALLING_STACK_LOG: logged });
    await asked({ ...IDS, name: "Quarterly numbers", target: { ...IDS.target, data: { meetingCode: CODE, passcode: PASSCODE } } });
    await teams.accept(true);
    await worker.phase("lobby");
    await teams.roster({ [`8:orgid:${ORGANIZER}`]: member(ORGANIZER_NAME, 5), [OWN]: waiting("Sam Self", 5) }, 1);
    await teams.admit();
    await worker.phase("in");
    await worker.command("hangup");
    await worker.phase("ended");
    await worker.stop();
    const own = ["discovery.json", "calling-audio-token"];
    const written = fs.readdirSync(state, { recursive: true, withFileTypes: true }).filter((f) => f.isFile() && !own.includes(f.name));
    expect(written.map((f) => f.name)).toEqual(expect.arrayContaining(["host-stack.log", "host-receipt.json"]));
    // a test of the worker can ask for what the stack says
    expect(fs.statSync(path.join(state, "host-stack.log")).size > 0).toBe(logged === "1");
    const texts = [["stderr", worker.stderr], ...written.map((f) => [f.name, fs.readFileSync(path.join(f.parentPath, f.name), "utf8")])];
    for (const [name, text] of texts) {
      for (const secret of [CODE, PASSCODE, THREAD, THREAD.slice(3, 25), TENANT, ORGANIZER, ORGANIZER_NAME, "Quarterly", TOKEN, "hub-token"]) expect(text.includes(secret), `${secret} in ${name}`).toBe(false);
    }
    expect(worker.stderr.trim().split("\n")).toEqual(["joining", "lobby", "in", "left"].map((w) => `calling: meeting ${w}`));
  });
});

// The sessions of the Rust worker through the real stack: what Teams sends in them, and what the app is then told
describe.skipIf(!there)("the sessions of roster.json on the calling stack", { timeout: 60_000 }, () => {
  /* eslint-disable @typescript-eslint/no-explicit-any */
  const file = JSON.parse(fs.readFileSync(new URL("../../webapp-rs/src/calling/meeting/roster.json", import.meta.url), "utf8"));
  const people = (list: any[]) => list.map((p) => `${p.name}|${p.muted}|${p.lobby}`).sort();

  it.each(["S1", "S2", "S3", "S4", "S5", "S6"])("%s", async (id) => {
    const steps: any[] = file.cases.find((c: any) => c.id.startsWith(`${id}-`)).steps;
    const teams = await FakeTeams.start();
    const worker = await Worker.start(teams, tempDir(), BUNDLES, file.meta.own_mri.replace("8:orgid:", ""));
    try {
      const answered = steps.find((s) => s.op.startsWith("join_post_ok"));
      if (answered.snapshot) teams.joined = { roster: { type: "Full", ...named(answered.snapshot) } };
      const release = teams.hold("controller");
      let accepted = false;
      for (const step of steps) {
        const at = `${id} step ${step.n}`;
        const { body, expect: want } = step;
        // its links are gone with the call
        const over = worker.calls.at(-1)?.ended;
        if (step.op === "command_join") {
          expect(await worker.command("join", LINK), at).toBeNull();
          await until("the join is posted", () => teams.join);
        } else if (step.op.startsWith("join_post_ok")) release();
        else if (over) continue;
        else if (step.op === "roster_update") await teams.rosterBody({ type: "Delta", ...body });
        else if (step.op === "acceptance" && !accepted) {
          accepted = true;
          await teams.accept(body.callAcceptance.controllerName === "lobby");
        } else if (step.op === "remote_end") await teams.end(body.callEnd.code, body.callEnd.subCode);
        else if (!["tick", "take_server_mute", "acceptance"].includes(step.op)) throw new Error(`${at}: ${step.op}`);
        const phase = want.session?.phase ?? want.ui?.meeting?.phase;
        if (phase) await worker.phase(phase);
        const view = { ...want.roster, ...want.ui?.meeting, ...want.session_view };
        await until(`${at}: ${JSON.stringify(view)}, it is ${JSON.stringify(worker.call?.meeting)}`, () => {
          const m = worker.call?.meeting;
          return m && ["count", "waiting", "end"].every((k) => view[k] === undefined || (m as any)[k] === view[k]) && (!view.people || people(view.people).join() === people(m.people).join());
        }, 5000);
        if (want.session?.answered !== undefined) expect(worker.call.answered, at).toBe(want.session.answered);
        if (want.session?.wanted_muted !== undefined) expect(worker.call.muted, at).toBe(want.session.wanted_muted);
      }
      // whoever is in can speak, however it was let in
      if (worker.call.meeting!.phase === "in") {
        await worker.command("mute", { on: false });
        await until("Teams takes the unmute", () => teams.posts("updateEndpointState").some((p) => p.body!.endpointState.state.isMuted === false));
        await until("the meeting hears the app", () => teams.peers[0].heard.plays(APP_TONE));
      }
    } finally {
      await worker.stop();
      teams.close();
    }
    expect([worker.exit, teams.errors]).toEqual(["0", []]);
  });
});
