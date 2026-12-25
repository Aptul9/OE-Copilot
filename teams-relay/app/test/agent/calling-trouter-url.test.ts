import { describe, expect, it, vi } from "vitest";
import { trouterUrlOf } from "../../scripts/calling-trouter-url.mjs";

const url = (n: number) => `https://pub-${n}.trouter.teams.microsoft.com:3443/v4/f/${n}/`;

describe("the address Teams reaches the worker at", () => {
  it("tells the listeners a new one once, and only of a connection", async () => {
    let state!: (s: number, url: string) => void;
    type Changed = ((f: () => void) => { dispose(): void }) & { off(f: () => void): void };
    const { trouterUrl: observed, getTrouterUrlAsync } = trouterUrlOf({ onStateChanged: (f: typeof state) => (state = f) }, url(1), 2);
    const trouterUrl = observed as (() => string) & { changed: Changed };
    const [heard, disposed, off] = [vi.fn(), vi.fn(), vi.fn()];
    trouterUrl.changed(heard);
    trouterUrl.changed(disposed).dispose();
    trouterUrl.changed(off);
    trouterUrl.changed.off(off);
    state(3, "");
    state(2, url(1));
    state(2, "https://elsewhere.example/v4/f/2/");
    expect(heard).not.toHaveBeenCalled();
    expect(trouterUrl()).toBe(url(1));
    state(2, url(2));
    state(2, url(2));
    expect(heard.mock.calls).toEqual([[url(2)]]);
    expect([trouterUrl(), await getTrouterUrlAsync()]).toEqual([url(2), url(2)]);
    expect([disposed.mock.calls.length, off.mock.calls.length]).toEqual([0, 0]);
  });
});
