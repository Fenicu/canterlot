import { describe, expect, it } from "vitest";
import type { components } from "#lib/api/generated/openapi.js";
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY } from "#lib/limits/api.js";
import { buildOverview, cardWindows, limitsSheet } from "#lib/limits/subscriptions.js";
import { criticalLimit } from "#lib/screens/chat/criticalLimit.js";
import { currentBlocks } from "#lib/screens/limits/model.js";
import { limitStrip } from "#lib/screens/sessions/limitsText.js";
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from "#lib/stores/limits.js";

type Reading = components["schemas"]["GoSubscriptionReading"];

const AT = "2026-11-20T10:00:00Z";
const RESET = "2026-11-20T10:20:00Z";
const NOW = Date.parse("2026-11-20T10:01:00Z");
const cfg = DEFAULT_LIMIT_THRESHOLDS;
const remaining = (remaining_percent: number, patch: Partial<NonNullable<Reading["weekly"]>> = {}) => ({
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
    five_hour: remaining(62), weekly: remaining(43, { status: "rate_limited" }), monthly: remaining(18),
    last_failure: null, last_failure_at: null, last_good_retained: false, ...patch,
  },
});

describe("named Go limits", () => {
  it("uses each public subscription label and separates all three window readings", () => {
    const shared = named("shared");
    const pi = named("pi-only", { harnesses: ["pi"], five_hour: null, weekly: remaining(7), monthly: null });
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
      weekly: remaining(43, { historical: true }),
      monthly: remaining(18, { resets_at: "2026-12-01T10:20:00Z" }),
    });
    const readings = (now: number) => currentBlocks([item], now, cfg)[0]!.windows;
    expect(readings(NOW).map((reading) => reading.stale), "subscription historical window").toEqual([false, true, false]);
    expect(readings(Date.parse(RESET)).map((reading) => reading.stale)).toEqual([true, true, false]);
    expect(readings(Date.parse(AT) + (cfg.stale_after_secs + 1) * 1000).every((reading) => reading.stale)).toBe(true);
    expect(readings(Date.parse(RESET))[0]).toMatchObject({ fill: 62, resetAt: Date.parse(RESET) });
  });

  it("keeps unavailable and retained-failure readings distinct from missing readings in both views", () => {
    const shared = named("shared", {
      source_available: false, last_failure: "invalid_response", last_failure_at: RESET, last_good_retained: true,
    });
    const pi = named("pi-only", {
      harnesses: ["pi"], observed_at: null, age_seconds: null, five_hour: null, weekly: null, monthly: null,
    });
    const view = buildOverview({
      registry: BUILTIN_SUBSCRIPTIONS, limits: [shared, pi], billing: null, thresholds: cfg, display: DEFAULT_DISPLAY, now: NOW,
    });
    expect(view.main.map((pair) => pair.name)).toEqual(["Go · pi-only", "Go · shared"]);
    const [piPair, sharedPair] = view.main;
    expect(piPair!.subscription).toMatchObject({ harnesses: ["Pi"], source: "Источник доступен", failure: "", observed: "", retained: false });
    expect(cardWindows(piPair!).map((reading) => [reading.id, reading.state])).toEqual([
      ["five_hour", "unknown"], ["weekly", "unknown"], ["monthly", "unknown"],
    ]);
    const details = sharedPair!.subscription!;
    expect(details).toMatchObject({ harnesses: ["OpenCode", "Pi"], source: "Источник недоступен", retained: true });
    expect(details.observed).toBeTruthy();
    expect(details.failure).toContain("некорректный ответ");
    expect(currentBlocks([shared], NOW, cfg)[0]!.subscription).toEqual(details);
    expect(cardWindows(sharedPair!).map((reading) => reading.meter.text)).toEqual(["62%", "43%", "18%"]);
  });

  it("uses only a forecast that matches the current same-pair reading", () => {
    const item = named("shared");
    const weekly = { used_permille: 570, observed_at: AT, resets_at: RESET,
      forecast: { rate_permille_per_hour: 10, before_reset: false },
    };
    const displayed = (data: ProviderLimits, now = NOW) =>
      currentBlocks([data], now, cfg)[0]!.windows.find((reading) => reading.key === "week")!.forecast;
    expect(displayed({ ...item, weekly })).toMatchObject({ before: false });
    expect(displayed({ ...item, weekly: { ...weekly, observed_at: "2026-11-20T09:59:55Z" } })).toBeNull();
    expect(displayed({ ...item, weekly }, Date.parse(RESET))).toBeNull();
    expect(displayed({ ...item, weekly, pairReload: "failed" })).toBeNull();
  });

  it("leaves named quotas out of a chat notice scoped only to its provider", () => {
    const item = named("pi-only", { weekly: remaining(1), five_hour: null, monthly: null });
    const alerts = [
      { ...item, weekly: { used_permille: 990, observed_at: AT, resets_at: RESET } },
      row("owner"),
    ];
    expect(criticalLimit(alerts, "opencode", NOW, cfg)).toBeNull();
  });

  it("preserves the compatibility display when subscription is omitted", () => {
    const [block] = currentBlocks([row("owner")], NOW, cfg);
    expect(block!.label).toBe("OpenCode");
    expect(block!.windows.map((reading) => reading.value)).toEqual(["осталось 80%"]);
  });
});

describe("subscription strip and details scope", () => {
  function overview(items: ProviderLimits[], machineWarnings = false) {
    return buildOverview({
      registry: BUILTIN_SUBSCRIPTIONS, limits: items, billing: null, thresholds: cfg, display: DEFAULT_DISPLAY, now: NOW,
      machines: machineWarnings ? [{ id: "catalog-only", name: "unrelated-machine", warnings: ["opencode_go_missing"] }] : [],
    });
  }

  it("keeps an unrelated machine warning out of the named sheet", () => {
    const view = overview([named("pi-only", { harnesses: ["pi"], weekly: remaining(75) })], true);
    expect(limitsSheet(view, "all").warnings).toMatchObject([{ kind: "catalog" }]);
    expect(limitsSheet(view, "opencode@pi-only").warnings, "unassociated catalog warning").toEqual([]);
    const legacy = overview([row("owner")], true);
    expect(limitsSheet(legacy, "opencode").warnings).toMatchObject([{ kind: "catalog" }]);
    view.warnings.push({
      key: "exact-poll", subscription: "opencode", pairKey: "opencode@pi-only", kind: "poll",
      tone: "warning", text: "Ошибка опроса", detail: "",
    });
    expect(limitsSheet(view, "opencode@pi-only").warnings).toMatchObject([{ key: "exact-poll" }]);
  });

  it("uses the selected subscription observation for its refresh baseline and feedback", () => {
    const pi = named("pi-only", { harnesses: ["pi"], weekly: remaining(75) });
    const first = overview([pi, named("shared")]);
    const refreshedOther = overview([pi, named("shared", { observed_at: "2026-11-20T10:00:45Z" })]);
    const refreshedTarget = overview([named("pi-only", { observed_at: "2026-11-20T10:00:50Z" }), named("shared")]);
    const baseline = limitsSheet(first, "opencode@pi-only").updatedAt;
    expect(limitsSheet(refreshedOther, "opencode@pi-only").updatedAt, "feedback after unrelated update").toBe(baseline);
    expect(limitsSheet(refreshedOther, "all").updatedAt).toBeGreaterThan(baseline);
    expect(limitsSheet(refreshedTarget, "opencode@pi-only").updatedAt).toBeGreaterThan(baseline);
  });

  it.each([
    ["restricted", named("shared")],
    ["historical", named("shared", { weekly: remaining(64, { historical: true }) })],
    ["unavailable", named("shared", { source_available: false })],
    ["pending", { ...named("shared"), pairReload: "pending" as const }],
    ["failed", { ...named("shared"), pairReload: "failed" as const }],
  ])("scopes the line summary with a %s Go subscription", (_state, go) => {
    const claude = { ...row("owner"), provider: "claude" };
    const view = overview([claude, go]);
    expect(view.summary?.text ?? "", "unqualified reassurance").not.toContain("Лимиты в норме");
    expect(view.main).toHaveLength(2);
  });

  it("preserves the provider-only legacy line and its global feedback", () => {
    const view = overview([{ ...row("owner"), provider: "claude" }]);
    expect(view.summary?.text).toContain("Лимиты в норме");
    expect(limitsSheet(view, "all").updatedAt).toBe(Date.parse(AT));
  });
});
