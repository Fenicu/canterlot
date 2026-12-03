import type { components } from "#lib/api/generated/openapi.js";

export type ProviderBillingView = components["schemas"]["ProviderBillingView"];
export type ProviderBilling = components["schemas"]["ProviderBilling"];

/** Свёрнутая полоса лимитов показывает оплату не раньше, чем за столько дней. */
export const NEAR_PAYMENT_DAYS = 3;

const MONTHS = [
  "января", "февраля", "марта", "апреля", "мая", "июня",
  "июля", "августа", "сентября", "октября", "ноября", "декабря",
];

const DAY_ERROR = "Введите день месяца от 1 до 31";

/** Дни до оплаты считает хаб в своём поясе; здесь только слова. */
export function paymentMarker(daysLeft: number): string {
  if (daysLeft <= 0) return "оплата сегодня";
  if (daysLeft === 1) return "оплата завтра";
  return `оплата через ${daysLeft} дн.`;
}

/** «2026-12-05» → «5 декабря». Дата без пояса: её уже посчитал хаб. */
export function paymentDate(iso: string): string {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(iso);
  if (!match) return "";
  const month = MONTHS[Number(match[2]) - 1];
  return month ? `${Number(match[3])} ${month}` : "";
}

export function settingNote(p: ProviderBilling): string {
  if (p.next_payment_on == null || p.days_left == null) return "День не задан";
  const date = paymentDate(p.next_payment_on);
  if (p.days_left <= 0) return `Ближайшая оплата сегодня, ${date}`;
  if (p.days_left === 1) return `Ближайшая оплата завтра, ${date}`;
  return `Ближайшая оплата ${date}, через ${p.days_left} дн.`;
}

export type PayDayCheck = { ok: true; payDay: number | null } | { ok: false; error: string };

/** Пустое поле очищает день. */
export function checkPayDay(text: string): PayDayCheck {
  const value = text.trim();
  if (value === "") return { ok: true, payDay: null };
  if (!/^\d+$/.test(value)) return { ok: false, error: DAY_ERROR };
  const day = Number(value);
  if (day < 1 || day > 31) return { ok: false, error: DAY_ERROR };
  return { ok: true, payDay: day };
}

export interface BillingLine {
  provider: string;
  text: string;
  /** Полная дата для подсказки: в свёрнутой полосе места на неё нет. */
  title: string;
  tone: "normal" | "warning";
}

/**
 * Строки об оплате под полосой лимитов. Раскрытая полоса показывает все заданные дни,
 * свёрнутая — только близкие, чтобы на телефоне полоса не росла каждый день месяца.
 * `providers` ограничивает строки провайдерами, чьи лимиты видны в полосе; провайдер
 * без строки лимитов вовсе (Kimi, `limitsProviders` его не знает) показывается всегда —
 * иначе его оплате негде появиться.
 */
export function billingLines(
  view: ProviderBillingView | null,
  open: boolean,
  providers?: readonly string[],
  limitsProviders?: readonly string[],
): BillingLine[] {
  if (!view) return [];
  return view.providers.flatMap((p) => {
    if (p.days_left == null || p.next_payment_on == null) return [];
    if (providers && !providers.includes(p.provider) && (limitsProviders?.includes(p.provider) ?? true)) return [];
    if (!open && p.days_left > NEAR_PAYMENT_DAYS) return [];
    return [{
      provider: p.provider,
      text: `${p.label}: ${paymentMarker(p.days_left)}`,
      title: `Оплата ${p.label} ${paymentDate(p.next_payment_on)}`,
      tone: p.days_left <= 0 ? "warning" : "normal",
    }];
  });
}
