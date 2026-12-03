import type { components } from '#lib/api/generated/openapi.js';

/** Подписка из реестра хаба: подписи, знак и окна. Компоненты имён провайдеров не знают. */
export type Subscription = components['schemas']['Subscription'];

export type WindowId = components['schemas']['LimitWindowKind'];

export type LimitViewKind = components['schemas']['LimitDisplayMode'];

export type LimitDisplay = components['schemas']['LimitDisplay'];

/** Пределы дней пометок хаба: оплата 1–31, конец входа 1–30. */
export const NOTE_DAY_RANGE = {
  payment: { min: 1, max: 31 },
  login: { min: 1, max: 30 }
} as const;

/** Дни пометки в пределах хаба; `null` — не целое число или вне диапазона. */
export function noteDays(kind: keyof typeof NOTE_DAY_RANGE, value: number): number | null {
  const { min, max } = NOTE_DAY_RANGE[kind];
  return Number.isInteger(value) && value >= min && value <= max ? value : null;
}

/** Копия реестра для хаба без `/api/v1/subscriptions`. */
export const BUILTIN_SUBSCRIPTIONS: Subscription[] = [
  { id: 'claude', label: 'Claude Max', short_label: 'Claude', vendor: 'anthropic', windows: ['five_hour', 'weekly', 'weekly_fable'], billing: true },
  { id: 'codex', label: 'ChatGPT', short_label: 'Codex', vendor: 'openai', windows: ['five_hour', 'weekly'], billing: true },
  { id: 'opencode', label: 'OpenCode Go', short_label: 'OpenCode', vendor: 'opencode', windows: ['five_hour', 'weekly', 'monthly'], billing: true },
  { id: 'kimi', label: 'Kimi', short_label: 'Kimi', vendor: 'kimi', windows: ['five_hour', 'monthly'], billing: true }
];

/**
 * Встроенные пороги Kimi, пока сохранённая политика его не называет.
 * Повторяют `kimi_thresholds` хаба: пустая запись `"kimi": {}` снимает проверки.
 */
export const KIMI_DEFAULT_THRESHOLDS: Partial<Record<WindowId, number>> = {
  five_hour: 95,
  monthly: 95
};

export const DEFAULT_DISPLAY: LimitDisplay = {
  view: 'icons',
  order: ['claude', 'codex', 'opencode', 'kimi'],
  hidden: [],
  notes: { payment: { enabled: true, days: 3 }, login: { enabled: true, days: 7 }, credits: { enabled: false } },
  names: {}
};

let current = BUILTIN_SUBSCRIPTIONS;

export function setRegistry(next: Subscription[]): void {
  current = next;
}

/** Текущий реестр подписок: хабовый после загрузки, запасной до неё. */
export function subscriptions(): Subscription[] {
  return current;
}

/** Короткое имя подписки по реестру; `undefined` — такой подписки нет. */
export function subscriptionName(id: string): string | undefined {
  return current.find((item) => item.id === id)?.short_label;
}
