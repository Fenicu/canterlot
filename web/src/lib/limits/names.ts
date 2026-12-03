import { accountRank, type ProviderLimits } from '#lib/stores/limits.js';
import type { LimitDisplay, Subscription } from './registry.js';

/** Предел названия подписки у хаба. */
export const NAME_MAX_CHARS = 40;

type Named = Pick<Subscription, 'id' | 'label'>;

/** Название без участия владельца: тариф из строки лимитов, иначе название из реестра. */
export function detectedName(subscription: Named, plan?: string | null): string {
  return plan || subscription.label;
}

/** Как подписка называется владельцу: своё название, иначе тариф, иначе реестр. */
export function displayName(subscription: Named, names: LimitDisplay['names'] | undefined, plan?: string | null): string {
  return names?.[subscription.id]?.trim() || detectedName(subscription, plan);
}

/** Тариф подписки там, где учётные записи не различаются: берётся у первой по порядку, то есть у `owner`. */
export function subscriptionPlan(rows: ProviderLimits[], id: string): string | null {
  const [first] = rows.filter((row) => row.provider === id).toSorted((a, b) => accountRank(a).localeCompare(accountRank(b)));
  return first?.plan ?? null;
}
