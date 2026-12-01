import { describe, expect, it, vi } from "vitest";
import { WARM_THROTTLE_MS, createWarmTrigger } from "#lib/dictation/warm.js";

function setup(options: { available?: boolean } = {}) {
  let now = 1_000;
  let available = options.available ?? true;
  const request = vi.fn(async () => undefined);
  const warm = createWarmTrigger({
    available: () => available,
    request,
    now: () => now,
  });
  return {
    warm,
    request,
    advance(ms: number) {
      now += ms;
    },
    setAvailable(value: boolean) {
      available = value;
    },
  };
}

describe("warmDictation", () => {
  it("two calls 10 s apart send one request", () => {
    const { warm, request, advance } = setup();
    warm();
    advance(10_000);
    warm();
    expect(request).toHaveBeenCalledTimes(1);
  });

  it("a call while dictation is unavailable sends nothing", () => {
    const { warm, request, setAvailable } = setup({ available: false });
    warm();
    setAvailable(true);
    warm();
    expect(request).toHaveBeenCalledTimes(1);
  });

  it("the throttle opens again after a minute", () => {
    const { warm, request, advance } = setup();
    warm();
    advance(WARM_THROTTLE_MS);
    warm();
    expect(request).toHaveBeenCalledTimes(2);
  });

  it("a failed request does not throw", async () => {
    const request = vi.fn(async () => {
      throw new Error("offline");
    });
    const warm = createWarmTrigger({ available: () => true, request, now: () => 0 });
    expect(() => warm()).not.toThrow();
    await Promise.resolve();
  });
});
