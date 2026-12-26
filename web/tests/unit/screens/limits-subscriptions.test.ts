import { describe, expect, it } from "vitest";
import type { components } from "#lib/api/generated/openapi.js";
import { currentBlocks } from "#lib/screens/limits/model.js";
import { limitStrip } from "#lib/screens/sessions/limitsText.js";
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from "#lib/stores/limits.js";

type Reading = components["schemas"]["GoSubscriptionReading"];

const AT = "2026-11-20T10:00:00Z";
const RESET = "2026-11-20T10:20:00Z";
const NOW = Date.parse("2026-11-20T10:01:00Z");
const cfg = DEFAULT_LIMIT_THRESHOLDS;
const window = (remaining_percent: number, patch: Partial<NonNullable<Reading["weekly"]>> = {}) => ({
  remaining_percent, resets_at: RESET, historical: false, status: "ok" as const, ...patch,
});
const row = (account: string): ProviderLimits => ({
  provider: "opencode", account, weekly_reserve_active: false,
  weekly: { used_permille: 200, observed_at: AT, resets_at: RESET },
});
const named = (account: string, patch: Partial<Reading> = {}): ProviderLimits & { subscription: Reading } => ({
  ...row(account),
  subscription: {
    account, observed_at: AT, age_seconds: 60, harnesses: ["opencode", "pi"], source_available: true,
    five_hour: window(62), weekly: window(43, { status: "rate_limited" }), monthly: window(18),
    last_failure: null, last_failure_at: null, last_good_retained: false, ...patch,
  },
});

describe("named Go limits", () => {
  it("uses each public subscription label and separates all three window readings", () => {
    const shared = named("shared");
    const pi = named("pi-only", { harnesses: ["pi"], five_hour: null, weekly: window(7), monthly: null });
    const blocks = currentBlocks([shared, pi], NOW, cfg);
    expect(blocks.map((block) => block.label), "subscription labels").toEqual(["Go · pi-only", "Go · shared"]);
    expect(blocks[0]!.windows.map((reading) => reading.value)).toEqual(["нет данных", "осталось 7%", "нет данных"]);
    expect(blocks[1]!.windows.map((reading) => [reading.value, reading.limited])).toEqual([
      ["осталось 62%", false], ["осталось 43%", true], ["осталось 18%", false],
    ]);
    const strip = limitStrip([shared], NOW, cfg);
    expect(strip.rows[0]!.label).toBe("Go · shared");
    expect(strip.rows[0]!.week).toMatchObject({ text: "43%", limited: true });
    expect(strip.updatedAt).toBe(Date.parse(AT));
  });

  it("ages subscription windows at reset or staleness and respects historical flags", () => {
    const item = named("shared", {
      weekly: window(43, { historical: true }),
      monthly: window(18, { resets_at: "2026-12-01T10:20:00Z" }),
    });
    const readings = (now: number) => currentBlocks([item], now, cfg)[0]!.windows;
    expect(readings(NOW).map((reading) => reading.stale), "subscription historical window").toEqual([false, true, false]);
    expect(readings(Date.parse(RESET)).map((reading) => reading.stale)).toEqual([true, true, false]);
    expect(readings(Date.parse(AT) + (cfg.stale_after_secs + 1) * 1000).every((reading) => reading.stale)).toBe(true);
    expect(readings(Date.parse(RESET))[0]).toMatchObject({ fill: 62, resetAt: Date.parse(RESET) });
  });

  it("preserves the compatibility display when subscription is omitted", () => {
    const [block] = currentBlocks([row("owner")], NOW, cfg);
    expect(block!.label).toBe("OpenCode");
    expect(block!.windows.map((reading) => reading.value)).toEqual(["осталось 80%"]);
  });
});
