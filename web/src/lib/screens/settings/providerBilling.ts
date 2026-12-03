import type { components } from "#lib/api/generated/openapi.js";

export type ProviderBillingView = components["schemas"]["ProviderBillingView"];
export type ProviderBilling = components["schemas"]["ProviderBilling"];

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
