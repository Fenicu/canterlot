/** Прогрев движка диктовки: при фокусе поля ввода и открытии чата, не чаще раза в минуту. */
import { warmDictation } from "./api.js";
import { dictationStatus } from "./status.svelte.js";

export const WARM_THROTTLE_MS = 60_000;

export interface WarmDeps {
  available(): boolean;
  request(): Promise<void>;
  now(): number;
}

/**
 * Один прогрев на минуту: клиент не заваливает хаб запросами при каждом фокусе.
 * Ошибку прогрева не показываем — состояние службы придёт по обычному статусу.
 */
export function createWarmTrigger(deps: WarmDeps): () => void {
  let sentAt: number | null = null;
  return () => {
    if (!deps.available()) return;
    const now = deps.now();
    if (sentAt !== null && now - sentAt < WARM_THROTTLE_MS) return;
    sentAt = now;
    void deps.request().catch(() => undefined);
  };
}

export const warmDictationIfAvailable = createWarmTrigger({
  available: () => dictationStatus.available,
  request: warmDictation,
  now: () => Date.now(),
});
