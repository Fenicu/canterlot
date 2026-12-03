/** Подписка из реестра хаба: подписи, знак и окна. Компоненты имён провайдеров не знают. */
export interface Subscription {
  id: string;
  label: string;
  short_label: string;
  vendor: string;
  windows: WindowId[];
  billing: boolean;
}

export type WindowId = 'five_hour' | 'weekly' | 'weekly_fable' | 'monthly';

/** Копия реестра для хаба без `/api/v1/subscriptions`. */
export const BUILTIN_SUBSCRIPTIONS: Subscription[] = [
  { id: 'claude', label: 'Claude Max', short_label: 'Claude', vendor: 'anthropic', windows: ['five_hour', 'weekly', 'weekly_fable'], billing: true },
  { id: 'codex', label: 'ChatGPT', short_label: 'Codex', vendor: 'openai', windows: ['five_hour', 'weekly'], billing: true },
  { id: 'opencode', label: 'OpenCode Go', short_label: 'OpenCode', vendor: 'opencode', windows: ['five_hour', 'weekly', 'monthly'], billing: true },
  { id: 'kimi', label: 'Kimi', short_label: 'Kimi', vendor: 'kimi', windows: ['five_hour', 'monthly'], billing: true }
];

export type LimitViewKind = 'icons' | 'line' | 'cards' | 'hidden';

export interface LimitDisplay {
  view: LimitViewKind;
  order: string[];
  hidden: string[];
  notes: {
    payment: { enabled: boolean; days: number };
    login: { enabled: boolean; days: number };
    credits: { enabled: boolean };
  };
}

export const DEFAULT_DISPLAY: LimitDisplay = {
  view: 'icons',
  order: ['claude', 'codex', 'opencode', 'kimi'],
  hidden: [],
  notes: { payment: { enabled: true, days: 3 }, login: { enabled: true, days: 7 }, credits: { enabled: false } }
};

let current = BUILTIN_SUBSCRIPTIONS;

export function setRegistry(next: Subscription[]): void {
  current = next;
}

/** Короткое имя подписки по реестру; `undefined` — такой подписки нет. */
export function subscriptionName(id: string): string | undefined {
  return current.find((item) => item.id === id)?.short_label;
}
