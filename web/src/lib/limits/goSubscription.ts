import { fmt } from '#lib/format/ru.js';
import type { MeterView, ProviderLimits } from '#lib/stores/limits.js';
import { pollFailureText } from './direct.js';

/** Последний подтверждённый замер одной именованной подписки. */
export function goSubscription(row: ProviderLimits, now: number) {
  const reading = row.subscription;
  if (!reading) return null;
  const stamp = (value: string | null) => {
    const at = Date.parse(value ?? '');
    return Number.isFinite(at) ? fmt.stamp(at, now) : '';
  };
  const failureAt = Date.parse(reading.last_failure_at ?? '');
  const failedAt = Number.isFinite(failureAt) ? fmt.stamp(failureAt, now) : '';
  const failure = reading.last_failure ? pollFailureText(reading.last_failure) : '';
  return {
    label: `Go · ${reading.account}`,
    harnesses: row.pairReload ? [] : reading.harnesses.map(harness => harness === 'pi' ? 'Pi' : 'OpenCode'),
    observed: row.pairReload ? '' : stamp(reading.observed_at),
    unavailable: !row.pairReload && !reading.source_available,
    failureAt: !row.pairReload && failure && failedAt ? failureAt : 0,
    source: row.pairReload ? '' : reading.source_available ? 'Источник доступен' : 'Источник недоступен',
    failure: row.pairReload === 'failed' ? 'Ошибка обновления'
      : !row.pairReload && failure ? `Ошибка обновления · ${failure}${failedAt ? ` · ${failedAt}` : ''}` : '',
    pending: row.pairReload === 'pending',
    retained: !row.pairReload && reading.last_good_retained,
  };
}

export function pendingPairText(row: ProviderLimits): string {
  if (row.subscription) return '';
  if (row.pairReload === 'pending') return 'Обновляем показания…';
  return row.pairReload === 'failed' ? 'Ошибка обновления' : '';
}

export type GoSubscriptionView = NonNullable<ReturnType<typeof goSubscription>>;

/** Даже до срока сброса сохранённый после ошибки остаток относится к прошлому замеру. */
export function goRemaining(meter: MeterView, details: GoSubscriptionView): string {
  if (!meter.known) return meter.text;
  const previous = meter.stale || details.retained || details.unavailable;
  return `${previous ? 'было' : 'осталось'} ${meter.text}`;
}
