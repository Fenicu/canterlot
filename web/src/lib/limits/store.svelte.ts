import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, fetchLimitDisplay, fetchSubscriptions, type LimitDisplay, type Subscription } from './api.js';
import { setRegistry } from './registry.js';

/** Реестр подписок и настройка показа, общие для главного экрана и настроек. */
export const limitDisplay = $state<{ registry: Subscription[]; display: LimitDisplay; loaded: boolean }>({
  registry: BUILTIN_SUBSCRIPTIONS,
  display: DEFAULT_DISPLAY,
  loaded: false
});

/** Растёт на каждом сохранении: ответ запроса, начатого раньше, настройку не откатывает. */
let revision = 0;

export function setDisplay(next: LimitDisplay): void {
  revision += 1;
  limitDisplay.display = next;
}

/**
 * Без связи остаётся прежнее значение; `loaded` ставится в любом случае, чтобы лимиты не пропали с главного.
 * `false` — хаб не ответил.
 */
export async function loadLimitDisplay(): Promise<boolean> {
  const started = revision;
  const [registry, display] = await Promise.allSettled([fetchSubscriptions(), fetchLimitDisplay()]);
  if (registry.status === 'fulfilled') {
    setRegistry(registry.value);
    limitDisplay.registry = registry.value;
  }
  if (display.status === 'fulfilled' && started === revision) limitDisplay.display = display.value;
  limitDisplay.loaded = true;
  return registry.status === 'fulfilled' && display.status === 'fulfilled';
}
