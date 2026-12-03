import { describe, expect, it } from "vitest";
import {
  billingLines,
  checkPayDay,
  paymentDate,
  paymentMarker,
  settingNote,
  type ProviderBillingView,
} from "#lib/screens/settings/providerBilling.js";

function view(days: Record<string, number | null>): ProviderBillingView {
  const labels: Record<string, string> = { claude: "Claude Max", codex: "ChatGPT", opencode: "OpenCode Go", kimi: "Kimi" };
  return {
    timezone: "UTC",
    today: "2026-12-02",
    providers: Object.keys(labels).map((provider) => {
      const left = days[provider] ?? null;
      return {
        provider,
        label: labels[provider]!,
        pay_day: left === null ? null : 5,
        next_payment_on: left === null ? null : "2026-12-05",
        days_left: left,
      };
    }),
  };
}

describe("provider billing", () => {
  it("marker_says_today_tomorrow_or_days", () => {
    expect(paymentMarker(0)).toBe("оплата сегодня");
    expect(paymentMarker(1)).toBe("оплата завтра");
    expect(paymentMarker(3)).toBe("оплата через 3 дн.");
    expect(paymentMarker(30)).toBe("оплата через 30 дн.");
  });

  it("date_is_day_and_month_in_words", () => {
    expect(paymentDate("2026-12-05")).toBe("5 декабря");
    expect(paymentDate("2027-01-31")).toBe("31 января");
    expect(paymentDate("not a date")).toBe("");
  });

  it("setting_note_names_the_next_payment", () => {
    const [claude] = view({ claude: 3 }).providers;
    expect(settingNote(claude!)).toBe("Ближайшая оплата 5 декабря, через 3 дн.");
    expect(settingNote({ ...claude!, days_left: 0 })).toBe("Ближайшая оплата сегодня, 5 декабря");
    expect(settingNote({ ...claude!, days_left: 1 })).toBe("Ближайшая оплата завтра, 5 декабря");
    expect(settingNote({ ...claude!, pay_day: null, next_payment_on: null, days_left: null })).toBe("День не задан");
  });

  it("form_accepts_days_1_to_31_and_empty_to_clear", () => {
    expect(checkPayDay("5")).toEqual({ ok: true, payDay: 5 });
    expect(checkPayDay(" 31 ")).toEqual({ ok: true, payDay: 31 });
    expect(checkPayDay("1")).toEqual({ ok: true, payDay: 1 });
    expect(checkPayDay("")).toEqual({ ok: true, payDay: null });
    for (const bad of ["0", "32", "-1", "5.5", "abc"]) {
      expect(checkPayDay(bad)).toEqual({ ok: false, error: "Введите день месяца от 1 до 31" });
    }
  });

  it("strip_lines_show_near_payments_folded_and_all_when_open", () => {
    const v = view({ claude: 6, codex: 3, opencode: 0 });
    expect(billingLines(v, false)).toEqual([
      { provider: "codex", text: "ChatGPT: оплата через 3 дн.", title: "Оплата ChatGPT 5 декабря", tone: "normal" },
      { provider: "opencode", text: "OpenCode Go: оплата сегодня", title: "Оплата OpenCode Go 5 декабря", tone: "warning" },
    ]);
    expect(billingLines(v, true).map((line) => line.provider)).toEqual(["claude", "codex", "opencode"]);
    // Только провайдеры полосы: без лимитов OpenCode его оплату там не показываем.
    expect(billingLines(v, true, ["claude"]).map((line) => line.provider)).toEqual(["claude"]);
    expect(billingLines(view({}), true)).toEqual([]);
    expect(billingLines(null, true)).toEqual([]);
  });

  it("a_billing_provider_without_a_limits_row_still_shows_its_line", () => {
    // У Kimi нет строки лимитов: фильтр видимости её не прячет, действуют только правила близости.
    const v = view({ claude: 6, kimi: 3 });
    expect(billingLines(v, true, ["claude"], ["claude"]).map((line) => line.provider)).toEqual(["claude", "kimi"]);
    // Свёрнутая полоса показывает такую оплату только за NEAR_PAYMENT_DAYS и ближе.
    expect(billingLines(view({ kimi: 5 }), false, [], [])).toEqual([]);
    expect(billingLines(view({ kimi: 3 }), false, [], []).map((line) => line.text)).toEqual(["Kimi: оплата через 3 дн."]);
    // Провайдер, чья строка лимитов есть, но не видна, по-прежнему скрыт.
    expect(billingLines(view({ claude: 3, codex: 3 }), true, ["claude"], ["claude", "codex"]).map((line) => line.provider)).toEqual(["claude"]);
  });
});
