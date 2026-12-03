import type { LimitDisplay, Subscription } from './api.js';

/** Подписки в порядке владельца; не названные в настройке идут следом в порядке реестра. */
export function orderedSubscriptions(registry: Subscription[], display: Pick<LimitDisplay, 'order'>): Subscription[] {
  const rank = (id: string) => {
    const index = display.order.indexOf(id);
    return index < 0 ? display.order.length : index;
  };
  return registry.toSorted((a, b) => rank(a.id) - rank(b.id));
}

/** Переставить подписку на `offset` мест; за край списка не уходит. */
export function moveSubscription(registry: Subscription[], display: LimitDisplay, id: string, offset: number): LimitDisplay {
  const order = orderedSubscriptions(registry, display).map((item) => item.id);
  const from = order.indexOf(id);
  const to = Math.min(order.length - 1, Math.max(0, from + offset));
  if (from < 0 || from === to) return { ...display, order };
  order.splice(to, 0, ...order.splice(from, 1));
  return { ...display, order };
}

export function setHidden(display: LimitDisplay, id: string, hidden: boolean): LimitDisplay {
  const rest = display.hidden.filter((item) => item !== id);
  return { ...display, hidden: hidden ? [...rest, id] : rest };
}

/** Своё название подписки; пустое поле убирает ключ — так хаб возвращает тариф или название из реестра. */
export function setName(display: LimitDisplay, id: string, text: string): LimitDisplay {
  const names = { ...display.names };
  const name = text.trim();
  if (name) names[id] = name;
  else delete names[id];
  return { ...display, names };
}
