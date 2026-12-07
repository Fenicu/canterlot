// Подпись автоматического продолжения после временной ошибки API для шапки чата.
import { fmt } from '#lib/format/ru.js';
import type { ContinuationView } from '#lib/stores/chat.svelte.js';

export function continuationStateText(view: ContinuationView | null | undefined, now: number): string {
  if (!view) return '';
  if (view.state === 'exhausted') return 'Автопродолжение сдалось после трёх попыток';
  if (view.state !== 'pending') return '';
  const due = view.due_at ? Date.parse(view.due_at) : Number.NaN;
  if (!Number.isFinite(due)) return 'Продолжение после ошибки API ждёт';
  // Срок прошёл, а задание ещё ждёт: хаб откладывает его, пока не знает о машине.
  if (due < now - 30_000) return 'Продолжение после ошибки API ждёт машину';
  return `Продолжение после ошибки API ${fmt.whenAt(due, now)}`;
}
