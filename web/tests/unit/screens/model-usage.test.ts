import { describe, expect, it } from "vitest";
import {
  buildUsageView,
  compactTokens,
  exactTokens,
  parseCount,
  periodRange,
  type ModelUsageReport,
  type ModelUsageRow,
} from "#lib/screens/model-usage/model.js";

const ROW_A: ModelUsageRow = {
  model: "claude/claude-opus-4-5",
  input_tokens: "250",
  output_tokens: "20",
  cache_read_tokens: "40",
  cache_write_tokens: "10",
};
const ROW_B: ModelUsageRow = {
  model: "codex/gpt-5.5",
  input_tokens: "75",
  output_tokens: "100",
  cache_read_tokens: "0",
  cache_write_tokens: "0",
};
const REPORT: ModelUsageReport = { models: [ROW_A, ROW_B], has_undated_usage: false };

describe("screens/model-usage countable strings", () => {
  it("parse_count_accepts_only_canonical_decimal_digits", () => {
    expect(parseCount("0")).toBe(0n);
    expect(parseCount("9007199254740993")).toBe(9007199254740993n);
    for (const bad of ["", "-1", "1.5", "1e9", " 12", "12 ", "+12", "٠١٢"]) {
      expect(() => parseCount(bad)).toThrow();
    }
  });

  it("exact_tokens_groups_bigints_without_precision_loss", () => {
    expect(exactTokens(0n)).toBe("0");
    expect(exactTokens(375n)).toBe("375");
    expect(exactTokens(1234567n)).toBe("1 234 567");
    expect(exactTokens(9007199254740993n)).toBe("9 007 199 254 740 993");
  });

  it("compact_tokens_keeps_exact_below_a_million_and_scales_above", () => {
    expect(compactTokens(999999n)).toBe("999 999");
    expect(compactTokens(1000000n)).toBe("1 млн");
    expect(compactTokens(1234567n)).toBe("1,23 млн");
    expect(compactTokens(516700000n)).toBe("516,7 млн");
    expect(compactTokens(1320000000n)).toBe("1,32 млрд");
    expect(compactTokens(999950000n)).toBe("1 млрд");
  });
});

describe("screens/model-usage period ranges", () => {
  // Локальный полдень 2 марта: неделя уходит в февраль, границы — местные полуночи.
  const NOW = new Date(2026, 2, 2, 12, 30).getTime();

  it("all_time_has_no_range", () => {
    expect(periodRange("all", NOW)).toBeUndefined();
  });

  it("today_is_from_local_midnight_to_next_local_midnight", () => {
    expect(periodRange("today", NOW)).toEqual({
      from: new Date(2026, 2, 2).toISOString(),
      to: new Date(2026, 2, 3).toISOString(),
    });
  });

  it("seven_and_thirty_days_count_calendar_days_including_today", () => {
    expect(periodRange("7d", NOW)).toEqual({
      from: new Date(2026, 1, 24).toISOString(),
      to: new Date(2026, 2, 3).toISOString(),
    });
    expect(periodRange("30d", NOW)).toEqual({
      from: new Date(2026, 1, 1).toISOString(),
      to: new Date(2026, 2, 3).toISOString(),
    });
  });
});

describe("screens/model-usage view", () => {
  it("cache_counted_into_input_once_and_never_into_output", () => {
    const withCache = buildUsageView(REPORT, { withCache: true, sort: "total" });
    expect(withCache.totals.input).toBe(375n);
    expect(withCache.totals.output).toBe(120n);
    expect(withCache.totals.total).toBe(495n);
    expect(withCache.rows.map((r) => r.model)).toEqual([ROW_A.model, ROW_B.model]);

    const withoutCache = buildUsageView(REPORT, { withCache: false, sort: "total" });
    expect(withoutCache.totals.input).toBe(325n);
    expect(withoutCache.totals.output).toBe(120n);
  });

  it("sorts_by_the_selected_measure_with_b_over_a_on_output", () => {
    expect(buildUsageView(REPORT, { withCache: true, sort: "input" }).rows.map((r) => r.model))
      .toEqual([ROW_A.model, ROW_B.model]);
    expect(buildUsageView(REPORT, { withCache: true, sort: "output" }).rows.map((r) => r.model))
      .toEqual([ROW_B.model, ROW_A.model]);
  });

  it("breaks_equal_measures_by_total_then_full_model_id", () => {
    const tied: ModelUsageReport = {
      has_undated_usage: false,
      models: [
        { model: "zeta/one", input_tokens: "100", output_tokens: "50", cache_read_tokens: "0", cache_write_tokens: "0" },
        { model: "alpha/two", input_tokens: "100", output_tokens: "50", cache_read_tokens: "0", cache_write_tokens: "0" },
      ],
    };
    expect(buildUsageView(tied, { withCache: true, sort: "total" }).rows.map((r) => r.model))
      .toEqual(["alpha/two", "zeta/one"]);
  });

  it("keeps_precision_above_number_safe_integer_and_labels_unknown_model", () => {
    const report: ModelUsageReport = {
      has_undated_usage: true,
      models: [
        { model: "", input_tokens: "9007199254740993", output_tokens: "1", cache_read_tokens: "0", cache_write_tokens: "0" },
        { model: "x/big", input_tokens: "9007199254740993", output_tokens: "2", cache_read_tokens: "1", cache_write_tokens: "2" },
      ],
    };
    const view = buildUsageView(report, { withCache: true, sort: "input" });
    expect(view.totals.input).toBe(18014398509481989n);
    const unknown = view.rows.find((r) => r.model === "");
    const big = view.rows.find((r) => r.model === "x/big");
    expect(unknown?.label).toBe("Модель не указана");
    expect(big?.exact.input).toBe("9 007 199 254 740 996");
    expect(view.hasUndated).toBe(true);
  });

  it("disambiguates_models_sharing_a_short_label_with_the_provider_prefix", () => {
    const report: ModelUsageReport = {
      has_undated_usage: false,
      models: [
        { model: "alpha/widget", input_tokens: "10", output_tokens: "5", cache_read_tokens: "0", cache_write_tokens: "0" },
        { model: "beta/widget", input_tokens: "20", output_tokens: "5", cache_read_tokens: "0", cache_write_tokens: "0" },
        { model: "gamma/other", input_tokens: "30", output_tokens: "5", cache_read_tokens: "0", cache_write_tokens: "0" },
      ],
    };
    const rows = buildUsageView(report, { withCache: true, sort: "total" }).rows;
    expect(rows.find((r) => r.model === "alpha/widget")?.providerHint).toBe("alpha");
    expect(rows.find((r) => r.model === "beta/widget")?.providerHint).toBe("beta");
    expect(rows.find((r) => r.model === "gamma/other")?.providerHint).toBe("");
  });

  it("track_share_compares_the_selected_measure_to_its_leader_only", () => {
    const view = buildUsageView(REPORT, { withCache: false, sort: "output" });
    const [leader, second] = view.rows;
    expect(leader?.share).toBe(1);
    // Выход B=100 — лидер; у A выход 20, пятая часть шкалы, вход на долю не влияет.
    expect(second?.share).toBeCloseTo(0.2);
  });
});
