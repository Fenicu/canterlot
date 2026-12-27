import { describe, expect, it, vi } from "vitest";
import { ListStore } from "#lib/stores/list.svelte.js";
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY } from "#lib/limits/api.js";
import { buildOverview, limitsSheet } from "#lib/limits/subscriptions.js";
import { limitStrip } from "#lib/screens/sessions/limitsText.js";
import { currentBlocks } from "#lib/screens/limits/model.js";
import { DEFAULT_LIMIT_THRESHOLDS, limitKey, type GoSubscriptionReading, type ProviderLimits } from "#lib/stores/limits.js";
import type { HubEvent } from "#lib/sync/wire.js";
import type { ConnectionManager } from "#lib/sync/connection.js";

const AT = "2026-11-20T10:00:00.000Z";
const NOW_AT = "2026-11-20T10:01:00.000Z";

function ev(kind: string, payload: unknown, seq: string): HubEvent {
  return {
    v: 1,
    id: "00000000-0000-4000-8000-0000000000ee",
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: "conversations",
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: AT,
    committed_at_from: AT,
    conversation_id: null,
    execution_id: null,
    kind,
    payload,
  } as HubEvent;
}

function invalidated(provider: string, account: string, seq: string) {
  return { event: ev("limits_pair_invalidated", { provider, account }, seq), overlap: false };
}

function legacyWeekly(provider: string, account: string, used: number, observedAt: string, seq: string) {
  return {
    event: ev(
      "limits_changed",
      {
        provider,
        account,
        window: "weekly",
        used_permille: used,
        resets_at: "2026-11-25T10:00:00.000Z",
        observed_at: observedAt,
        weekly_reserve_active: false,
        weekly_reserve_resets_at: null,
      },
      seq,
    ),
    overlap: false,
  };
}

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 8; index += 1) await Promise.resolve();
}

function providerStatus(level: "ok" | "degraded") {
  return {
    level,
    description: "",
    components: [],
    incidents: [],
    url: "https://status.example",
    fetched_at: AT,
    changed_at: AT,
    stale: false,
  };
}

function windowView(used: number, status: "ok" | "rate_limited" = "ok") {
  return { used_permille: used, resets_at: "2026-11-25T10:00:00.000Z", observed_at: AT, status };
}

function direct(failure: "rate_limited" | null = null, retry = 600) {
  return {
    poller_machine_id: "machine-a-id",
    poller_machine_name: "machine-a",
    consumers: [{ machine_id: "machine-a-id", machine_name: "machine-a", harness: "opencode" }],
    started_at: AT,
    fetched_at: NOW_AT,
    received_at: "2026-11-20T10:00:10.000Z",
    last_failure_at: failure ? "2026-11-20T10:00:20.000Z" : null,
    last_failure: failure,
    retry_after_seconds: failure ? retry : null,
    in_flight: false,
  };
}

function row(account: string, extra: Partial<ProviderLimits> = {}): ProviderLimits {
  return {
    provider: "opencode",
    account,
    weekly_reserve_active: false,
    five_hour: windowView(100),
    weekly: windowView(200),
    monthly: windowView(300),
    direct: direct(),
    ...extra,
  };
}

function store(
  initial: ProviderLimits[],
  reloadLimits?: (provider: string, account: string) => Promise<ProviderLimits[]>,
): ListStore {
  const list = new ListStore({
    connection: {} as ConnectionManager,
    api: {
      snapshot: async () => ({ cursor: "0", data: {} as never }),
      events: async () => ({ events: [], head: "0" }),
    },
    reloadLimits,
  });
  list.applier.applySnapshot(
    { items: [], groups: [], counts: {}, limits: initial, presets: [], truncated: false },
    "1",
  );
  return list;
}

describe("limits pair invalidation refreshes authoritative read", () => {
  it("replaces the whole pair, including status and direct failure, not individual windows", async () => {
    const reload = vi.fn(async () => [
      row("go-primary", {
        weekly: windowView(990, "rate_limited"),
        direct: direct("rate_limited"),
      }),
    ]);
    const list = store([row("go-primary")], reload);
    list.applier.applyEvents([invalidated("opencode", "go-primary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    expect(reload).toHaveBeenCalledWith("opencode", "go-primary");
    const updated = list.limits.find((item) => limitKey(item.provider, item.account) === "opencode@go-primary")!;
    expect(list.limits).toHaveLength(1);
    expect(updated.weekly).toMatchObject({ used_permille: 990, status: "rate_limited" });
    expect(updated.direct).toMatchObject({ last_failure: "rate_limited", retry_after_seconds: 600 });
    expect(list.unknownKinds).toBe(0);
  });

  it("coalesces a burst and applies failure then recovery in order", async () => {
    let releaseFirst!: (rows: ProviderLimits[]) => void;
    const first = new Promise<ProviderLimits[]>((resolve) => { releaseFirst = resolve; });
    const failureRow = row("go-primary", {
      weekly: windowView(200, "ok"),
      direct: direct("rate_limited"),
    });
    const recoveryRow = row("go-primary", {
      weekly: windowView(990, "ok"),
      direct: direct(null),
    });
    const reload = vi.fn()
      .mockReturnValueOnce(first)
      .mockResolvedValueOnce([recoveryRow]);
    const list = store([row("go-primary")], reload);
    list.applier.applyEvents([
      invalidated("opencode", "go-primary", "2"),
      invalidated("opencode", "go-primary", "3"),
    ]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    releaseFirst([failureRow]);
    await vi.waitFor(() => expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited"));
    expect(list.limits[0]!.weekly).toMatchObject({ used_permille: 200, status: "ok" });
    list.applier.applyEvents([invalidated("opencode", "go-primary", "4")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(list.limits[0]!.direct?.last_failure).toBeNull());
    expect(list.limits[0]!.weekly).toMatchObject({ used_permille: 990, status: "ok" });
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it("shows a no-success failure for a pair without touching its empty windows", async () => {
    const empty = row("go-secondary", {
      five_hour: null,
      weekly: null,
      monthly: null,
      direct: direct(null),
    });
    const failed = row("go-secondary", {
      five_hour: null,
      weekly: null,
      monthly: null,
      direct: direct("rate_limited"),
    });
    const reload = vi.fn(async () => [failed]);
    const list = store([empty], reload);
    list.applier.applyEvents([invalidated("opencode", "go-secondary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited"));
    expect(list.limits[0]!.weekly).toBeNull();
    expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited");
  });

  it("rejects an older in-flight pair read after a newer snapshot without requeueing", async () => {
    let releaseOld!: (rows: ProviderLimits[]) => void;
    const oldRead = new Promise<ProviderLimits[]>((resolve) => { releaseOld = resolve; });
    const stale = row("go-primary", { weekly: windowView(400, "ok"), direct: direct(null) });
    const snapshotRow = row("go-primary", { weekly: windowView(700, "rate_limited"), direct: direct("rate_limited") });
    const reload = vi.fn().mockReturnValueOnce(oldRead);
    const list = store([row("go-primary")], reload);
    list.applier.applyEvents([invalidated("opencode", "go-primary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    list.applier.applySnapshot(
      { items: [], groups: [], counts: {}, limits: [snapshotRow], presets: [], truncated: false },
      "5",
    );
    releaseOld([stale]);
    await flushMicrotasks();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(list.limits).toHaveLength(1);
    expect(list.limits[0]!.weekly).toMatchObject({ used_permille: 700, status: "rate_limited" });
    expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited");
  });

  it("keeps legacy limits_changed working without the new event or reload dependency", () => {
    const list = store([row("go-primary", { direct: undefined })]);
    list.applier.applyEvents([
      {
        event: ev(
          "limits_changed",
          {
            provider: "opencode",
            account: "go-primary",
            window: "weekly",
            used_permille: 650,
            resets_at: "2026-11-25T10:00:00.000Z",
            observed_at: "2026-11-20T10:05:00.000Z",
            weekly_reserve_active: false,
            weekly_reserve_resets_at: null,
          },
          "2",
        ),
        overlap: false,
      },
    ]);
    expect(list.limits[0]!.weekly?.used_permille).toBe(650);
    expect(list.limits[0]!.direct).toBeUndefined();
    expect(list.unknownKinds).toBe(0);
  });

  it("ignores numeric limits_changed on a known direct row and keeps status through deferred failed/invalidation recovery", async () => {
    let rejectRead!: (error: Error) => void;
    const oldRead = new Promise<ProviderLimits[]>((_resolve, reject) => { rejectRead = reject; });
    const initial = row("go-primary", {
      weekly: windowView(990, "rate_limited"),
      direct: direct("rate_limited"),
    });
    const recovered = row("go-primary", {
      weekly: windowView(990, "ok"),
      direct: direct(null),
    });
    const reload = vi.fn()
      .mockReturnValueOnce(oldRead)
      .mockResolvedValueOnce([recovered]);
    const list = store([initial], reload);
    list.applier.applyEvents([legacyWeekly("opencode", "go-primary", 990, NOW_AT, "2")]);
    expect(list.limits[0]!.weekly).toMatchObject({ status: "rate_limited", observed_at: AT });
    expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited");
    list.applier.applyEvents([invalidated("opencode", "go-primary", "3")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    expect(list.limits[0]!.weekly?.status).toBe("rate_limited");
    rejectRead(new Error("offline"));
    await flushMicrotasks();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(list.limits[0]!.weekly).toMatchObject({ status: "rate_limited", observed_at: AT });
    expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited");
    list.applier.applyEvents([invalidated("opencode", "go-primary", "4")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(list.limits[0]!.weekly?.status).toBe("ok"));
    expect(list.limits[0]!.direct?.last_failure).toBeNull();
  });

  it("rejects an in-flight pair read after limits_providers_changed removed the pair", async () => {
    let releaseRead!: (rows: ProviderLimits[]) => void;
    const pending = new Promise<ProviderLimits[]>((resolve) => { releaseRead = resolve; });
    const reload = vi.fn().mockReturnValueOnce(pending);
    const list = store([row("go-primary")], reload);
    list.applier.applyEvents([invalidated("opencode", "go-primary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    list.applier.applyEvents([
      { event: ev("limits_providers_changed", { providers: [], accounts: [] }, "3"), overlap: false },
    ]);
    expect(list.limits).toEqual([]);
    releaseRead([row("go-primary")]);
    await flushMicrotasks();
    expect(list.limits).toEqual([]);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("rejects an older in-flight read when a newer same-pair invalidation arrives", async () => {
    let releaseOld!: (rows: ProviderLimits[]) => void;
    let releaseNew!: (rows: ProviderLimits[]) => void;
    const oldRead = new Promise<ProviderLimits[]>((resolve) => { releaseOld = resolve; });
    const newRead = new Promise<ProviderLimits[]>((resolve) => { releaseNew = resolve; });
    const stale = row("go-primary", { weekly: windowView(400, "ok"), direct: direct(null) });
    const latest = row("go-primary", { weekly: windowView(900, "rate_limited"), direct: direct("rate_limited") });
    const reload = vi.fn().mockReturnValueOnce(oldRead).mockReturnValueOnce(newRead);
    const list = store([row("go-primary", { weekly: windowView(200, "ok"), direct: direct(null) })], reload);
    list.applier.applyEvents([invalidated("opencode", "go-primary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    list.applier.applyEvents([invalidated("opencode", "go-primary", "3")]);
    releaseOld([stale]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(2));
    expect(list.limits[0]!.weekly).toMatchObject({ used_permille: 200, status: "ok" });
    releaseNew([latest]);
    await vi.waitFor(() => expect(list.limits[0]!.weekly?.used_permille).toBe(900));
    expect(list.limits[0]!.weekly?.status).toBe("rate_limited");
  });

  it("only accepts the exact requested pair and never lets a mismatch feed provider status", async () => {
    const oldStatus = providerStatus("ok");
    const mismatchStatus = providerStatus("degraded");
    const initial = row("go-primary", {
      weekly: windowView(990, "rate_limited"),
      status: oldStatus,
      direct: direct("rate_limited"),
    });
    const wrong = row("go-secondary", {
      weekly: windowView(100, "ok"),
      status: mismatchStatus,
      direct: direct(null),
    });
    const reload = vi.fn().mockResolvedValue([wrong]);
    const list = store([initial], reload);
    list.applier.applyEvents([invalidated("opencode", "go-primary", "2")]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    await flushMicrotasks();
    expect(list.limits).toHaveLength(1);
    expect(list.limits[0]!.account).toBe("go-primary");
    expect(list.limits[0]!.weekly).toMatchObject({ used_permille: 990, status: "rate_limited" });
    expect(list.limits[0]!.status).toEqual(oldStatus);
    expect(list.providerStatus.opencode).toEqual(oldStatus);
  });

  it("reloads a re-offered named pair into a full row including status on the open page", async () => {
    const full = row("go-primary", {
      weekly: windowView(990, "rate_limited"),
      direct: direct("rate_limited"),
      status: providerStatus("ok"),
    });
    const reload = vi.fn().mockResolvedValue([full]);
    const list = store([row("go-primary", { weekly: windowView(400, "ok") })], reload);
    list.applier.applyEvents([
      { event: ev("limits_providers_changed", { providers: [], accounts: [] }, "2"), overlap: false },
    ]);
    expect(list.limits).toEqual([]);
    list.applier.applyEvents([
      {
        event: ev("limits_providers_changed", {
          providers: ["opencode"],
          accounts: [{ provider: "opencode", account: "go-primary" }],
        }, "3"),
        overlap: false,
      },
      legacyWeekly("opencode", "go-primary", 990, NOW_AT, "4"),
    ]);
    await vi.waitFor(() => expect(reload).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(list.limits).toHaveLength(1));
    expect(list.limits[0]!.account).toBe("go-primary");
    expect(list.limits[0]!.weekly?.status).toBe("rate_limited");
    expect(list.limits[0]!.direct?.last_failure).toBe("rate_limited");
  });

});

describe("subscription invalidation", () => {
  function named(account: string, remaining_percent: number): ProviderLimits {
    const subscription: GoSubscriptionReading = {
      account, observed_at: AT, age_seconds: 60, source_available: true, harnesses: ["pi"],
      five_hour: null, monthly: null, weekly: { remaining_percent, status: "ok",
        resets_at: "2026-11-25T10:00:00.000Z", historical: false },
      last_failure: null, last_failure_at: null, last_good_retained: false,
    };
    const limits = row(account, { direct: undefined });
    return { ...limits, subscription };
  }

  it("prefers named readings over same-pair legacy rows on snapshot and refresh, keeping owner separate", async () => {
    const reload = vi.fn().mockResolvedValue([row("secondary"), named("secondary", 45)]);
    const list = store([row("main"), named("main", 80), named("secondary", 61), row("secondary"), row("owner")], reload);
    const readings = () => list.limits.map(item => [item.account, item.subscription?.weekly?.remaining_percent]);
    expect(readings()).toEqual([["main", 80], ["secondary", 61], ["owner", undefined]]);
    list.applier.applyEvents([invalidated("opencode", "secondary", "2")]);
    await flushMicrotasks();
    expect(readings()).toEqual([["main", 80], ["secondary", 45], ["owner", undefined]]);
  });

  it("ignores numeric events for a subscription without a direct compatibility view", () => {
    const list = store([named("go-pi", 80), row("owner", { direct: undefined })]);
    list.applier.applyEvents([
      legacyWeekly("opencode", "go-pi", 990, NOW_AT, "2"),
      legacyWeekly("opencode", "owner", 650, NOW_AT, "3"),
    ]);
    expect(list.limits[0]!.weekly?.used_permille, "named compatibility window was changed").toBe(200);
    expect(list.limits[1]!.weekly?.used_permille).toBe(650);
  });

  it("suspends only the invalidated subscription through failure and recovers from its exact reply", async () => {
    let rejectRead!: (error: Error) => void;
    const pending = new Promise<ProviderLimits[]>((_resolve, reject) => { rejectRead = reject; });
    const reload = vi.fn().mockReturnValueOnce(pending)
      .mockResolvedValueOnce([named("go-other", 10)])
      .mockResolvedValueOnce([named("go-pi", 45)]);
    const list = store([named("go-pi", 80), named("go-other", 61)], reload);
    const weekly = (account: string) => currentBlocks(list.limits, Date.parse(NOW_AT), DEFAULT_LIMIT_THRESHOLDS)
      .find((block) => block.account === account)?.windows.find((reading) => reading.key === "week")?.value;

    list.applier.applyEvents([invalidated("opencode", "go-pi", "2")]);
    expect(weekly("go-pi"), "unconfirmed subscription window").toBe("нет данных");
    expect(weekly("go-other")).toBe("осталось 61%");
    expect(list.limits[0]!.pairReload).toBe("pending");
    await flushMicrotasks();
    rejectRead(new Error("offline"));
    await flushMicrotasks();
    expect(list.limits[0]!.pairReload).toBe("failed");
    expect(weekly("go-pi")).toBe("нет данных");
    list.applier.applyEvents([invalidated("opencode", "go-pi", "3")]);
    await flushMicrotasks();
    expect(weekly("go-pi")).toBe("нет данных");
    expect(weekly("go-other")).toBe("осталось 61%");
    list.applier.applyEvents([invalidated("opencode", "go-pi", "4")]);
    await flushMicrotasks();
    expect(weekly("go-pi")).toBe("осталось 45%");
    expect(list.limits[0]!.pairReload).toBeUndefined();
  });

  it("discards queued and in-flight reads from before a subscription snapshot", async () => {
    let release!: (rows: ProviderLimits[]) => void;
    const pending = new Promise<ProviderLimits[]>((resolve) => { release = resolve; });
    const reload = vi.fn().mockReturnValueOnce(pending);
    const list = store([named("go-pi", 80)], reload);
    list.applier.applyEvents([invalidated("opencode", "go-pi", "2")]);
    await flushMicrotasks();
    list.applier.applyEvents([invalidated("opencode", "go-pi", "3")]);
    list.applier.applySnapshot({
      items: [], groups: [], counts: {}, limits: [named("go-pi", 25)], presets: [], truncated: false,
    }, "4");
    release([named("go-pi", 90)]);
    await flushMicrotasks();
    expect(reload).toHaveBeenCalledTimes(1);
    expect(list.limits[0]!.subscription?.weekly?.remaining_percent).toBe(25);
    expect(list.limits[0]!.pairReload).toBeUndefined();
  });

  it("does not revive a removed subscription before a new authoritative read", async () => {
    const reload = vi.fn().mockResolvedValue([named("go-pi", 35)]);
    const list = store([named("go-pi", 80)], reload);
    list.applier.applyEvents([
      invalidated("opencode", "go-pi", "2"),
      { event: ev("limits_providers_changed", { providers: [], accounts: [] }, "3"), overlap: false },
      legacyWeekly("opencode", "go-pi", 100, NOW_AT, "4"),
    ]);
    await flushMicrotasks();
    expect(reload).not.toHaveBeenCalled();
    expect(list.limits).toEqual([]);
    list.applier.applyEvents([{
      event: ev("limits_providers_changed", {
        providers: ["opencode"], accounts: [{ provider: "opencode", account: "go-pi" }],
      }, "5"),
      overlap: false,
    }]);
    await flushMicrotasks();
    expect(list.limits[0]!.subscription?.weekly?.remaining_percent).toBe(35);
  });
  it("quarantines the exact legacy label during conversion even when the pair read fails", async () => {
    const same = "go-shared";
    let reject!: (error: Error) => void;
    const pending = new Promise<ProviderLimits[]>((_resolve, fail) => { reject = fail; });
    const converted = named(same, 45);
    converted.subscription!.weekly!.status = "rate_limited";
    const reload = vi.fn().mockReturnValueOnce(pending).mockResolvedValueOnce([converted]);
    const list = store([row(same, { direct: undefined }), named("go-other", 61)], reload);
    const now = Date.parse(NOW_AT);
    const before = currentBlocks(list.limits, now, DEFAULT_LIMIT_THRESHOLDS).find((block) => block.account === same)!;
    expect(before.windows.find((reading) => reading.key === "week")?.value).toBe("осталось 80%");

    list.applier.applyEvents([
      legacyWeekly("opencode", same, 300, NOW_AT, "2"),
      invalidated("opencode", same, "3"),
      legacyWeekly("opencode", same, 990, NOW_AT, "4"),
    ]);
    const visible = () => limitStrip(list.limits, now, DEFAULT_LIMIT_THRESHOLDS).rows.find((item) => item.account === same)!;
    expect(visible().week.known, "unverified legacy value during conversion").toBe(false);
    expect(visible().label).toBe("OpenCode · go-shared");
    expect(visible().subscription).toBeNull();
    await flushMicrotasks();
    reject(new Error("offline"));
    await flushMicrotasks();
    list.applier.applyEvents([legacyWeekly("opencode", same, 800, NOW_AT, "5")]);
    expect(visible().week.known).toBe(false);
    expect(visible().poll).toBeNull();
    const overview = buildOverview({
      registry: BUILTIN_SUBSCRIPTIONS, limits: list.limits, billing: null, thresholds: DEFAULT_LIMIT_THRESHOLDS, display: DEFAULT_DISPLAY, now,
    });
    const [opening] = limitsSheet(overview, "opencode@go-shared").pairs;
    expect(opening?.windows.every((window) => window.state === "unknown")).toBe(true);
    expect(overview.main.find((pair) => pair.account === "go-other")?.tight?.meter.text).toBe("61%");

    list.applier.applyEvents([invalidated("opencode", same, "6")]);
    await flushMicrotasks();
    expect(visible().label).toBe("Go · go-shared");
    expect(visible().week).toMatchObject({ text: "45%", limited: true });
  });

  it("does not revive a removed legacy label before authoritative re-offer", async () => {
    const same = "go-shared";
    let release!: (rows: ProviderLimits[]) => void;
    const pending = new Promise<ProviderLimits[]>((resolve) => { release = resolve; });
    const reload = vi.fn().mockReturnValueOnce(pending).mockResolvedValueOnce([named(same, 35)]);
    const list = store([row(same, { direct: undefined })], reload);
    list.applier.applyEvents([invalidated("opencode", same, "2")]);
    await flushMicrotasks();
    list.applier.applyEvents([
      { event: ev("limits_providers_changed", { providers: [], accounts: [] }, "3"), overlap: false },
      legacyWeekly("opencode", same, 100, NOW_AT, "4"),
    ]);
    expect(list.limits, "numeric revival after legacy removal").toEqual([]);
    list.applier.applyEvents([{
      event: ev("limits_providers_changed", {
        providers: ["opencode"], accounts: [{ provider: "opencode", account: same }],
      }, "5"),
      overlap: false,
    }]);
    release([row(same, { direct: undefined })]);
    await flushMicrotasks();
    expect(list.limits[0]!.subscription?.weekly?.remaining_percent).toBe(35);
  });

  it("applies an exact old-hub re-read and resumes legacy numeric events", async () => {
    const reread = row("go-legacy", { weekly: windowView(350), direct: undefined });
    const list = store([row("go-legacy", { direct: undefined })], vi.fn().mockResolvedValue([reread]));
    list.applier.applyEvents([invalidated("opencode", "go-legacy", "2")]);
    await flushMicrotasks();
    expect(list.limits[0]).toEqual(reread);
    list.applier.applyEvents([legacyWeekly("opencode", "go-legacy", 610, NOW_AT, "3")]);
    expect(list.limits[0]!.weekly?.used_permille).toBe(610);
  });

});
