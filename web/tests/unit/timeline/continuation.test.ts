import { describe, expect, it } from 'vitest';
import { continuationStateText } from '#lib/timeline/continuation.js';
import type { ContinuationView } from '#lib/stores/chat.svelte.js';

const NOW = new Date(2026, 11, 7, 10, 0, 0).getTime();

function view(patch: Partial<ContinuationView>): ContinuationView {
  return {
    session_id: 'c1',
    state: 'pending',
    attempts: 1,
    category: 'overloaded',
    due_at: new Date(NOW + 60_000).toISOString(),
    detail: 'scheduled',
    ...patch,
  };
}

describe('timeline/continuation', () => {
  it('a_pending_continuation_names_its_due_time', () => {
    expect(continuationStateText(view({}), NOW).replace(/\s+/g, ' ')).toBe(
      'Продолжение после ошибки API в 10:01',
    );
  });

  it('an_overdue_continuation_waits_instead_of_naming_a_past_time', () => {
    // Хаб откладывает задание, пока не знает машину: срок в прошлом — это ожидание.
    expect(
      continuationStateText(view({ due_at: new Date(NOW - 120_000).toISOString() }), NOW),
    ).toBe('Продолжение после ошибки API ждёт машину');
  });

  it('an_exhausted_series_says_the_attempts_ran_out', () => {
    expect(continuationStateText(view({ state: 'exhausted', due_at: null }), NOW)).toBe(
      'Автопродолжение сдалось после трёх попыток',
    );
  });

  it('nothing_pending_shows_nothing', () => {
    expect(continuationStateText(null, NOW)).toBe('');
    expect(continuationStateText(view({ state: 'idle' }), NOW)).toBe('');
  });
});
