import { describe, expect, it } from "vitest";
import {
  benchmarkRefresh,
  benchmarkUpdated,
  type BenchmarkStatus,
} from "#lib/models/benchmarks.js";
import { benchmarkErrorText } from "#lib/api/errors.js";
import { ApiError } from "#lib/api/http.js";

const at = (offsetMs: number): string =>
  new Date(Date.UTC(2026, 11, 9, 12, 0, 0) + offsetMs).toISOString();
const now = Date.parse(at(0));

const status = (fields: Partial<BenchmarkStatus> = {}): BenchmarkStatus => ({
  enabled: true,
  ...fields,
});

const clock = (iso: string): string => {
  const value = new Date(iso);
  return `${String(value.getHours()).padStart(2, "0")}:${String(value.getMinutes()).padStart(2, "0")}`;
};

describe("benchmark refresh", () => {
  it("без статуса или с выключенной функцией кнопки нет", () => {
    expect(benchmarkRefresh(null, now).visible).toBe(false);
    expect(benchmarkRefresh(status({ enabled: false }), now).visible).toBe(false);
  });

  it("кнопка видна и доступна, когда запретов нет", () => {
    expect(benchmarkRefresh(status(), now)).toEqual({
      visible: true,
      disabled: false,
      reason: "",
    });
  });

  it("не чаще раза в десять минут", () => {
    const state = benchmarkRefresh(status({ last_attempt_at: at(-5 * 60_000) }), now);
    expect(state.disabled).toBe(true);
    expect(state.reason).toBe("Не чаще раза в 10 минут");
    // Через десять минут снова можно.
    expect(
      benchmarkRefresh(status({ last_attempt_at: at(-10 * 60_000) }), now).disabled,
    ).toBe(false);
  });

  it("мало квоты: кнопка недоступна и называет сброс", () => {
    const reset = at(60 * 60_000);
    const state = benchmarkRefresh(
      status({ budget: { remaining: 7, reset_at: reset } }),
      now,
    );
    expect(state.disabled).toBe(true);
    expect(state.reason).toBe(
      `Лимит запросов Artificial Analysis почти исчерпан, сброс в ${clock(reset)}`,
    );
  });

  it("обновлено: относительное время от снимка", () => {
    expect(benchmarkUpdated(status({ fetched_at: at(-5 * 60_000) }), now)).toBe(
      "обновлено 5 минут назад",
    );
    expect(benchmarkUpdated(status(), now)).toBe("");
  });

  it("тексты отказов хаба", () => {
    const tooSoon = new ApiError(
      409,
      "benchmarks_refresh_too_soon",
      "server",
      "browser",
      "after_condition",
      "c-1",
      { retry_at: at(5 * 60_000) },
    );
    expect(benchmarkErrorText(tooSoon)).toBe(
      `Не чаще раза в 10 минут, можно в ${clock(at(5 * 60_000))}`,
    );
    const low = new ApiError(
      409,
      "benchmarks_budget_low",
      "server",
      "browser",
      "after_condition",
      "c-2",
      { nearest_reset: at(60 * 60_000) },
    );
    expect(benchmarkErrorText(low)).toBe(
      `Лимит запросов Artificial Analysis почти исчерпан, сброс в ${clock(at(60 * 60_000))}`,
    );
    const disabled = new ApiError(
      409,
      "benchmarks_disabled",
      "server",
      "browser",
      "never",
      "c-3",
    );
    expect(benchmarkErrorText(disabled)).toBe("Ключ Artificial Analysis не задан");
    expect(benchmarkErrorText(new Error("x"))).toBeUndefined();
  });
});
