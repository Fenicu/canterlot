import type { CardCall } from './types';

/** Нативный ответ инструмента пришёл не целиком: обрыв, дыра ревизий, незавершённая остановка и т.п. */
export function resultIncomplete(call: Pick<CardCall, 'result' | 'state'>): boolean {
  if (call.state === 'interrupted') return true;
  const result = call.result;
  if (!result) return false;
  if (result.state !== 'final') return true;
  if (result.truncated || result.sawGap || result.revisionGap || result.provisional) return true;
  if (result.pending.length > 0) return true;
  if (result.incompleteReason !== null) return true;
  return false;
}
