// A command of a call (answer, hang-up, mute) followed closely: the agent runs it within a look of its call watch and
// Teams shows it within a second, so the app reads its outcome every CALL_CMD_EVERY ms, for about ten seconds, and the
// other commands as before.
import { afterEach, describe, expect, it, vi } from "vitest";
import { CALL_CMD_EVERY, CALL_CMD_TRIES, CALL_START_TRIES, followCmd, reasonText, runCmd } from "@/lib/client";
import { CALL_REASONS } from "@/shared/slot-db/commands";

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

// the agent: pending for the first `pending` reads, then done
function agent(pending: number) {
  let reads = 0;
  const fetch = vi.fn(async () => new Response(JSON.stringify({ status: reads++ < pending ? "pending" : "done", result: null }), { status: 200 }));
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

describe("following a command", () => {
  it("reads the outcome of a command of a call every 150 ms, for about ten seconds", async () => {
    vi.useFakeTimers();
    expect(CALL_CMD_EVERY).toBe(150);
    expect(CALL_CMD_EVERY * CALL_CMD_TRIES).toBeGreaterThanOrEqual(10_000);
    const fetch = agent(2);
    const outcome = followCmd(7, 2, CALL_CMD_TRIES, CALL_CMD_EVERY);
    await vi.advanceTimersByTimeAsync(CALL_CMD_EVERY);
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch).toHaveBeenCalledWith("/api/cmd/7?a=2", expect.anything());
    await vi.advanceTimersByTimeAsync(2 * CALL_CMD_EVERY);
    await expect(outcome).resolves.toEqual({ status: "done", result: null });
    expect(fetch).toHaveBeenCalledTimes(3);
  });

  it("reads the other commands every 700 ms as before", async () => {
    vi.useFakeTimers();
    const fetch = agent(0);
    const outcome = followCmd(8, 2);
    await vi.advanceTimersByTimeAsync(699);
    expect(fetch).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    await expect(outcome).resolves.toMatchObject({ status: "done" });
  });

  // the agent refuses a call asked 25 s ago or more: the app waits longer, so it never says a call failed that starts
  it("follows a call placed from the app for longer than the agent may still place it", () => {
    expect(CALL_START_TRIES * CALL_CMD_EVERY).toBeGreaterThanOrEqual(45_000);
  });

  it("says why a call was not placed, and a reason of its own for a call that got no answer", () => {
    const texts = CALL_REASONS.map((reason) => reasonText({ reason }));
    expect(new Set(texts).size).toBe(CALL_REASONS.length);
    expect(reasonText({ reason: "not-one" })).toBe("Only a 1:1 chat can be called.");
    expect(reasonText({ reason: "busy" })).toBe("A call rings or is on in this account.");
    for (const none of [null, {}, { reason: "other" }, "busy"]) expect(reasonText(none)).toBe("Teams did not get to it in time.");
  });

  it("tells the progress of a command each time it moves, and follows it past its tries while it does", async () => {
    vi.useFakeTimers();
    let reads = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify(reads < 6 ? { status: "running", result: null, progress: 20 * Math.floor(reads++ / 2) } : { status: "done", result: { f: "a.pdf" } }), { status: 200 })),
    );
    const told: number[] = [];
    const outcome = followCmd(9, 2, 3, CALL_CMD_EVERY, (percent) => told.push(percent));
    await vi.advanceTimersByTimeAsync(7 * CALL_CMD_EVERY);
    await expect(outcome).resolves.toEqual({ status: "done", result: { f: "a.pdf" } });
    expect(told).toEqual([0, 20, 40]);
  });

  it("takes a hundredth for a sign of life, and tells whole percentages", async () => {
    vi.useFakeTimers();
    let reads = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify(reads < 6 ? { status: "pending", result: null, progress: 41.98 + Math.floor(reads++ / 2) / 100 } : { status: "done", result: null }), { status: 200 })),
    );
    const told: number[] = [];
    const outcome = followCmd(9, 2, 3, CALL_CMD_EVERY, (percent) => told.push(percent));
    await vi.advanceTimersByTimeAsync(7 * CALL_CMD_EVERY);
    await expect(outcome).resolves.toMatchObject({ status: "done" });
    expect(told).toEqual([41, 41, 42]);
  });

  it("keeps the sentence of a command the server refuses, not that of a server that failed", async () => {
    for (const [status, detail] of [
      [409, "A shared account cannot download files."],
      [500, undefined],
    ] as const) {
      vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({ detail: "A shared account cannot download files." }), { status })));
      await expect(runCmd("/api/download", {}, 2)).resolves.toEqual({ status: "failed", result: null, detail });
    }
  });

  it("gives up as failed after its tries", async () => {
    vi.useFakeTimers();
    agent(Infinity);
    const outcome = followCmd(9, 2, 3, CALL_CMD_EVERY);
    await vi.advanceTimersByTimeAsync(3 * CALL_CMD_EVERY);
    await expect(outcome).resolves.toEqual({ status: "failed", result: null });
  });
});
