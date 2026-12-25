// The banner of a meeting call: the card of a call in progress that has a meeting, its People list, and the banner of a
// join or a call on its way. Rendered on the server, as calls-list.test.ts renders the Calls list.
import { createElement, type ComponentProps } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { CallBanner, MeetingPeople } from "@/components/CallAlert";
import type { Account, RingingCall } from "@/lib/client";
import type { MeetingView } from "@/shared/slot-db/state";

const account: Account = {
  slot: 2,
  name: "Test User",
  email: "test.user@contoso.example",
  tenant: "Contoso Srl",
  av: "",
  presence: "",
  teams: "ok",
  overall: "green",
  stopped: false,
  unread: 0,
  unreadActivity: [],
  missedCalls: [],
  activityIds: [],
  added: 1790000000,
  desktop: "",
  checkEvery: 0,
  checked: 0,
  checkResult: "",
  nextCheck: 0,
  checking: false,
  relay: false,
  host: "",
  relaySeen: 0,
  callAudio: true,
  light: true,
  refreshing: false,
  callJoin: true,
};

const render = (calls: RingingCall[], extra: Partial<ComponentProps<typeof CallBanner>> = {}) =>
  renderToStaticMarkup(
    createElement(CallBanner, { calls, accounts: [account], ringer: null, onSelect: () => undefined, onHangUp: () => undefined, ...extra }),
  );

const anna = { name: "Anna Example", muted: false, lobby: false };
const bob = { name: "Bob Example", muted: true, lobby: false };
const carla = { name: "Carla Example", muted: false, lobby: true };
const meeting = (phase: MeetingView["phase"], count = 0, waiting = 0, people: MeetingView["people"] = []): MeetingView => ({ phase, count, waiting, people });
const inMeeting = (m: MeetingView): RingingCall => ({ acc: 2, caller: "Weekly sync", since: 1790000000000, active: true, meeting: m });

describe("the banner of a meeting", () => {
  it("shows the lobby card with its title and line, and Leave in place of Hang up", () => {
    const html = render([inMeeting(meeting("lobby"))]);
    expect(html).toContain("Waiting in the lobby of Weekly sync");
    expect(html).toContain("Waiting to be let in");
    expect(html).toContain("Leave");
    expect(html).not.toContain("Hang up");
    expect(html).not.toContain("In call with");
    // nobody to list yet
    expect(html).not.toContain(">People<");
    // a meeting the stream sends without its people still gives the card
    const bare = render([inMeeting({ phase: "lobby", count: 0, waiting: 0 } as MeetingView)]);
    expect(bare).toContain("Waiting in the lobby of Weekly sync");
    expect(bare).not.toContain(">People<");
  });

  it("shows the joining card and the count of people with the ones waiting", () => {
    const joining = render([inMeeting(meeting("joining"))]);
    expect(joining).toContain("Joining Weekly sync");
    expect(joining).toContain("Joining the meeting");
    const live = render([inMeeting(meeting("in", 5, 2, [anna, bob]))]);
    expect(live).toContain("In meeting Weekly sync");
    expect(live).toContain("5 people, 2 waiting");
    expect(live).toContain(">People<");
    expect(render([inMeeting(meeting("in", 1))])).toContain("1 person");
  });

  it("lists the people with a mark on the muted ones and the ones waiting apart", () => {
    const html = renderToStaticMarkup(createElement(MeetingPeople, { people: [anna, bob, carla] }));
    const item = (name: string) => html.split("<li").find((li) => li.includes(name)) ?? "";
    expect(item("Anna Example")).not.toContain("Muted");
    expect(item("Bob Example")).toContain("Muted");
    const waiting = html.indexOf("Waiting to be let in");
    expect(waiting).toBeGreaterThan(-1);
    expect(html.indexOf("Anna Example")).toBeLessThan(waiting);
    expect(html.indexOf("Bob Example")).toBeLessThan(waiting);
    expect(html.indexOf("Carla Example")).toBeGreaterThan(waiting);
    expect(renderToStaticMarkup(createElement(MeetingPeople, { people: [anna, bob] }))).not.toContain("Waiting to be let in");
  });

  it("leaves the card of an ordinary call as it was", () => {
    const html = render([{ acc: 2, caller: "Anna Rossi", since: 1790000000000, active: true }]);
    expect(html).toContain("In call with Anna Rossi");
    expect(html).toContain("Hang up");
    expect(html).not.toContain("Leave");
    expect(html).not.toContain("People");
  });

  it("says Joining on the banner of a join on its way and Calling on that of a call", () => {
    expect(render([], { placing: { acc: 2, name: "Weekly sync", join: true } })).toContain("Joining Weekly sync");
    const call = render([], { placing: { acc: 2, name: "Anna Rossi" } });
    expect(call).toContain("Calling Anna Rossi");
    expect(call).not.toContain("Joining");
  });
});
