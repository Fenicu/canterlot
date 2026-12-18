import { describe, expect, it } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY } from "#lib/limits/api.js";
import { buildOverview } from "#lib/limits/subscriptions.js";
import { currentBlocks } from "#lib/screens/limits/model.js";
import { limitStrip } from "#lib/screens/sessions/limitsText.js";
import CurrentLimits from "#lib/screens/limits/CurrentLimits.svelte";
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from "#lib/stores/limits.js";
import type { ProviderBillingView } from "#lib/screens/settings/providerBilling.js";

const NOW = Date.parse("2026-12-03T10:00:00Z");
const HOUR = 3_600_000;
const iso = (offset: number) => new Date(NOW + offset).toISOString();
const observed = iso(-2 * 60_000);

type Direct = NonNullable<ProviderLimits["direct"]>;

function win(used: number, extra: Record<string, unknown> = {}) {
  return {
    used_permille: used,
    resets_at: iso(4 * HOUR),
    observed_at: observed,
    ...extra,
  };
}

function direct(extra: Partial<Direct> = {}): Direct {
  return {
    poller_machine_id: "machine-a-id",
    poller_machine_name: "machine-a",
    consumers: [
      { machine_id: "machine-a-id", machine_name: "machine-a", harness: "opencode" },
      { machine_id: "machine-a-id", machine_name: "machine-a", harness: "pi" },
    ],
    started_at: iso(-3 * 60_000),
    fetched_at: iso(-2 * 60_000),
    received_at: iso(-60_000),
    last_failure_at: null,
    last_failure: null,
    retry_after_seconds: null,
    in_flight: false,
    ...extra,
  };
}

function row(extra: Partial<ProviderLimits> = {}): ProviderLimits {
  return {
    provider: "opencode",
    account: "go-primary",
    weekly_reserve_active: false,
    five_hour: win(200),
    weekly: win(400),
    monthly: win(100),
    direct: direct(),
    ...extra,
  };
}

function build(limits: ProviderLimits[], billing: ProviderBillingView | null = null) {
  return buildOverview({
    registry: BUILTIN_SUBSCRIPTIONS,
    limits,
    billing,
    thresholds: DEFAULT_LIMIT_THRESHOLDS,
    display: DEFAULT_DISPLAY,
    now: NOW,
  });
}

describe("direct Go poll read model", () => {
  it("keeps a known rate_limited window explicit and not healthy even below 100%", () => {
    const rate_limited = {
      ...row(),
      weekly: win(990, { status: "rate_limited" }),
    };
    const strip = limitStrip([rate_limited], NOW, DEFAULT_LIMIT_THRESHOLDS);
    expect(strip.rows[0]!.week.tone).toBe("danger");
    expect(strip.rows[0]!.week.limited).toBe(true);
    const blocks = currentBlocks([rate_limited], NOW, DEFAULT_LIMIT_THRESHOLDS);
    expect(blocks[0]!.windows.find((item) => item.key === "week")).toMatchObject({
      limited: true,
      tone: "danger",
    });
  });

  it("attaches pair-scoped poll and window warnings and shows poller versus consumers", () => {
    const view = build([
      row({
        account: "go-primary",
        weekly: win(990, { status: "rate_limited" }),
        direct: direct({
          last_failure: "rate_limited",
          last_failure_at: iso(-60_000),
          retry_after_seconds: 600,
        }),
      }),
      row({
        account: "go-secondary",
        five_hour: null,
        weekly: null,
        monthly: null,
        direct: direct({
          poller_machine_id: "machine-b-id",
          poller_machine_name: "machine-b",
          consumers: [{ machine_id: "machine-b-id", machine_name: "machine-b", harness: "pi" }],
          started_at: null,
          fetched_at: null,
          received_at: null,
        }),
      }),
    ]);
    const a = view.pairs.find((pair) => pair.account === "go-primary")!;
    const b = view.pairs.find((pair) => pair.account === "go-secondary")!;
    expect(a.poll).toMatchObject({
      poller: "machine-a",
      failure: "слишком частые опросы (429)",
    });
    expect(a.poll?.consumers.map((item) => item.label)).toEqual([
      "machine-a · OpenCode",
      "machine-a · Pi",
    ]);
    expect(a.tone).not.toBe("normal");
    expect(b.poll?.poller).toBe("machine-b");
    expect(b.poll?.consumers.map((item) => item.label)).toEqual(["machine-b · Pi"]);
    const pollWarning = view.warnings.find((warning) => warning.kind === "poll");
    expect(pollWarning).toMatchObject({
      pairKey: "opencode@go-primary",
      subscription: "opencode",
      tone: "warning",
    });
    expect(pollWarning?.text).toContain("слишком частые опросы (429)");
    expect(pollWarning?.text).not.toContain("квота");
    expect(pollWarning?.detail).toContain("повтор не раньше 10:09");
    expect(pollWarning?.detail).not.toContain("600 с");
    const windowWarning = view.warnings.find((warning) => warning.kind === "window");
    expect(windowWarning).toMatchObject({ pairKey: "opencode@go-primary", tone: "danger" });
    expect(view.warnings.filter((warning) => warning.pairKey === "opencode@go-secondary")).toEqual([]);
  });

  it("shows polling age, failure and rate limit in the current limits card", () => {
    const blocks = currentBlocks(
      [
        row({
          weekly: win(990, { status: "rate_limited" }),
          direct: direct({
            last_failure: "rate_limited",
            last_failure_at: iso(-60_000),
            retry_after_seconds: 600,
          }),
        }),
      ],
      NOW,
      DEFAULT_LIMIT_THRESHOLDS,
    );
    expect(blocks[0]!.poll).toMatchObject({
      poller: "machine-a",
      failure: "слишком частые опросы (429)",
    });
    expect(blocks[0]!.poll?.lastSuccess).toBe("09:57");
    expect(blocks[0]!.poll?.started).toBe("09:57");
    expect(blocks[0]!.poll?.fetched).toBe("09:58");
    expect(blocks[0]!.poll?.received).toBe("09:59");
    expect(blocks[0]!.poll?.retryText).toBe("повтор не раньше 10:09");
    const mounted = mount(CurrentLimits, { target: document.body, props: { blocks } });
    try {
      flushSync();
      const text = document.body.textContent ?? "";
      expect(text).toContain("machine-a");
      expect(text).toContain("слишком частые опросы (429)");
      expect(text).toContain("Запрос начат: 09:57");
      expect(text).toContain("Ответ воркера: 09:58");
      expect(text).toContain("Получен хабом: 09:59");
      expect(text).toContain("неделя · ограничено");
      expect(text).not.toContain("неделя· ограничено");
      expect(document.querySelector('[data-window-status="rate_limited"]')).not.toBeNull();
      expect(document.querySelector('[data-poll]')).not.toBeNull();
    } finally {
      unmount(mounted);
      document.body.textContent = "";
    }
  });


  it("does not keep a stale 429 retry delay and separates polling from quota blocking", () => {
    const oldFailure = row({
      direct: direct({
        last_failure: "rate_limited",
        last_failure_at: iso(-20 * 60_000),
        retry_after_seconds: 600,
      }),
    });
    const view = build([oldFailure]);
    const pair = view.pairs[0]!;
    expect(pair.poll?.retryText).toBe("");
    expect(pair.poll?.failure).toBe("слишком частые опросы (429)");
    expect(view.warnings.map((warning) => warning.kind)).toEqual(["poll"]);
    expect(view.warnings[0]?.tone).toBe("warning");
    expect(view.warnings[0]?.detail).not.toContain("повтор");
    const blocks = currentBlocks([oldFailure], NOW, DEFAULT_LIMIT_THRESHOLDS);
    expect(blocks[0]!.windows.every((item) => !item.limited)).toBe(true);
    expect(blocks[0]!.tone).toBe("warning");
    expect(blocks[0]!.markers).toContain("ошибка опроса");
  });

  it("identifies a solo named account and keeps one payment note without an extra owner", () => {
    const billing: ProviderBillingView = {
      timezone: "UTC",
      today: "2026-12-03",
      providers: [{ provider: "opencode", label: "OpenCode Go", pay_day: 5, next_payment_on: "2026-12-05", days_left: 2 }],
    };
    const view = build([row({ account: "go-primary" })], billing);
    expect(view.pairs).toHaveLength(1);
    expect(view.pairs[0]).toMatchObject({ key: "opencode@go-primary", account: "go-primary", name: "OpenCode Go · go-primary" });
    expect(view.pairs.some((pair) => pair.account === "owner")).toBe(false);
    expect(view.pairs.flatMap((pair) => pair.notes).filter((note) => note.kind === "payment")).toHaveLength(1);
    expect(view.pairs[0]!.notes.filter((note) => note.kind === "payment")).toHaveLength(1);
    const blocks = currentBlocks([row({ account: "go-primary" })], NOW, DEFAULT_LIMIT_THRESHOLDS);
    expect(blocks.map((block) => block.label)).toEqual(["OpenCode · go-primary"]);
  });

  it("legacy rows without direct evidence stay without poll block or warnings", () => {
    const legacy: ProviderLimits = {
      provider: "opencode",
      account: "owner",
      weekly_reserve_active: false,
      five_hour: win(120),
      weekly: win(340),
      monthly: win(560),
    };
    const view = build([legacy]);
    expect(view.pairs[0]!.poll).toBeNull();
    expect(view.warnings).toEqual([]);
    const blocks = currentBlocks([legacy], NOW, DEFAULT_LIMIT_THRESHOLDS);
    expect(blocks[0]!.poll).toBeNull();
    expect(blocks[0]!.windows.every((item) => !item.limited)).toBe(true);
  });
});
