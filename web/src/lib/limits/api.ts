import { ApiError, http } from '#lib/api/http.js';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, type LimitDisplay, type Subscription } from './registry.js';

export { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, type LimitDisplay, type LimitViewKind, type Subscription, type WindowId } from './registry.js';

/** Хаб старше приложения отвечает 404: берётся запасное значение. */
async function orFallback<T>(request: () => Promise<T>, fallback: T): Promise<T> {
  try {
    return await request();
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return fallback;
    throw error;
  }
}

export function fetchSubscriptions(): Promise<Subscription[]> {
  return orFallback(
    async () => (await http<{ subscriptions: Subscription[] }>('GET', '/api/v1/subscriptions')).data.subscriptions,
    BUILTIN_SUBSCRIPTIONS
  );
}

export function fetchLimitDisplay(): Promise<LimitDisplay> {
  return orFallback(async () => (await http<LimitDisplay>('GET', '/api/v1/limit-display')).data, DEFAULT_DISPLAY);
}

export async function putLimitDisplay(display: LimitDisplay, key: string): Promise<LimitDisplay> {
  // `names` уходит всегда: на правило хаба «без поля сохранить прежние» приложение не полагается.
  const body: LimitDisplay = { ...display, names: display.names ?? {} };
  return (await http<LimitDisplay>('PUT', '/api/v1/limit-display', body, { idempotencyKey: key })).data;
}
