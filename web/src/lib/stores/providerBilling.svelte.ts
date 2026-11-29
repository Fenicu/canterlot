import { getProviderBilling } from "#lib/api/client.js";
import type { ProviderBillingView } from "#lib/screens/settings/providerBilling.js";

/** Дни до оплаты хаб считает на момент ответа: раз в час вид берётся заново. */
const FRESH_MS = 60 * 60 * 1000;

/**
 * Дни оплаты подписок, общие для полосы лимитов и настроек: сохранение в настройках
 * сразу меняет строки в уже смонтированной полосе.
 */
export const providerBilling = $state<{ view: ProviderBillingView | null; at: number }>({ view: null, at: 0 });

let inflight: Promise<void> | null = null;

export function setProviderBilling(view: ProviderBillingView, now: number = Date.now()): void {
  providerBilling.view = view;
  providerBilling.at = now;
}

/** Без связи остаётся прежний вид: строка об оплате не критична. */
export function refreshProviderBilling(now: number = Date.now(), force = false): Promise<void> {
  if (!force && providerBilling.view && now - providerBilling.at < FRESH_MS) return Promise.resolve();
  inflight ??= getProviderBilling()
    .then((response) => setProviderBilling(response.data, now))
    .catch(() => undefined)
    .finally(() => { inflight = null; });
  return inflight;
}
