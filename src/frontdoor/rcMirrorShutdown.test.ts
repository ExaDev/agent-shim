import { afterEach, describe, expect, it, vi } from "vitest";

import { stopMirrorsWithin } from "./rcMirrorShutdown";

const LONG_BUDGET_MS = 60_000;
const BUDGET_MS = 5000;

describe("stopMirrorsWithin", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("resolves once every stop has, without waiting out the budget", async () => {
    vi.useFakeTimers();
    const order: string[] = [];
    const stop = async (name: string): Promise<void> => {
      await Promise.resolve();
      order.push(name);
    };
    await stopMirrorsWithin([stop("a"), stop("b")], LONG_BUDGET_MS);
    expect(order).toEqual(["a", "b"]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("resolves when the budget passes though a stop never answers", async () => {
    vi.useFakeTimers();
    const done = stopMirrorsWithin([new Promise<void>(() => undefined)], BUDGET_MS);
    await vi.advanceTimersByTimeAsync(BUDGET_MS);
    await expect(done).resolves.toBeUndefined();
  });

  it("surfaces a stop that rejects", async () => {
    await expect(stopMirrorsWithin([Promise.reject(new Error("boom"))], BUDGET_MS)).rejects.toThrow("boom");
  });
});
