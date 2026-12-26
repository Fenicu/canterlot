import { fmt } from '#lib/format/ru.js';
import type { ProviderLimits } from '#lib/stores/limits.js';
import { pollFailureText } from './direct.js';

/** Последний подтверждённый замер одной именованной подписки. */
export function goSubscription(row: ProviderLimits, now: number) {
  const reading = row.subscription;
  if (!reading) return null;
  const stamp = (value: string | null) => {
    const at = Date.parse(value ?? '');
    return Number.isFinite(at) ? fmt.stamp(at, now) : '';
  };
  const failedAt = stamp(reading.last_failure_at);
  const failure = reading.last_failure ? pollFailureText(reading.last_failure) : '';
  return {
    label: `Go · ${reading.account}`,
    harnesses: row.subscriptionReload ? [] : reading.harnesses.map(harness => harness === 'pi' ? 'Pi' : 'OpenCode'),
    observed: row.subscriptionReload ? '' : stamp(reading.observed_at),
    source: row.subscriptionReload ? '' : reading.source_available ? 'Источник доступен' : 'Источник недоступен',
    failure: row.subscriptionReload === 'failed' ? 'Ошибка обновления'
      : !row.subscriptionReload && failure ? `Ошибка обновления · ${failure}${failedAt ? ` · ${failedAt}` : ''}` : '',
    pending: row.subscriptionReload === 'pending',
    retained: !row.subscriptionReload && reading.last_good_retained,
  };
}

export type GoSubscriptionView = NonNullable<ReturnType<typeof goSubscription>>;
