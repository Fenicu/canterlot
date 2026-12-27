import type { GoSubscriptionReading, ProviderLimits } from '../../src/lib/stores/limits';

export const GO_NOW = Date.parse('2026-11-15T12:00:00Z');

export function goLimits(
  account: string,
  harness: GoSubscriptionReading['harnesses'][number],
  patch: Partial<GoSubscriptionReading> = {}
): ProviderLimits {
  const stamp = (minutes: number) => new Date(GO_NOW + minutes * 60_000).toISOString();
  const window = (remaining_percent: number, minutes: number) => ({
    remaining_percent, resets_at: stamp(minutes), status: 'ok' as const, historical: false
  });
  return {
    provider: 'opencode', account, weekly_reserve_active: false,
    subscription: {
      account, harnesses: [harness], source_available: true, observed_at: stamp(-1), age_seconds: 60,
      five_hour: window(87, 130), weekly: window(53, 3600), monthly: window(31, 22080),
      last_failure: null, last_failure_at: null, last_good_retained: false, ...patch
    }
  };
}

export function retainedPi() {
  const old = (remaining_percent: number, resets_at: string) => ({
    remaining_percent, resets_at, status: 'ok' as const, historical: true
  });
  return goLimits('secondary', 'pi', {
    observed_at: '2026-11-15T10:20:00Z', age_seconds: 6000,
    last_good_retained: true, last_failure: 'invalid_response', last_failure_at: '2026-11-15T11:58:00Z',
    five_hour: old(64, '2026-11-15T11:45:00Z'), weekly: old(42, '2026-11-19T10:00:00Z'),
    monthly: old(16, '2026-12-03T10:00:00Z')
  });
}
