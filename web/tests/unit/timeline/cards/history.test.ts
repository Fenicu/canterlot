import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { HistoryData } from '../../../../src/lib/timeline/cards/defs/history';
import { hub, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const CHILD = '01a1b3b9-0000-7000-8000-00000000cc01';

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: HistoryData }) | null;
}

const HITS = {
  text: '2 of 2 matches, newest first.',
  hits: [
    {
      session_id: CHILD,
      session_title: 'Карточки ленты',
      harness: 'claude_code',
      model: 'opus',
      archived: false,
      kind: 'answer',
      origin_kind: null,
      block_id: 'block-1',
      input_id: null,
      seq: '12',
      created_at: '2026-11-06T09:00:00Z',
      snippet: 'Сделала **карточки** для GitLab'
    },
    {
      session_id: 'other',
      session_title: 'Сборка',
      harness: 'codex',
      model: 'gpt-6.1-sol',
      archived: true,
      kind: 'message',
      origin_kind: 'message',
      block_id: null,
      input_id: 'input-2',
      seq: '3',
      created_at: '2026-11-05T08:00:00Z',
      snippet: 'Проверить карточки'
    }
  ],
  next_cursor: null,
  total: 2,
  total_capped: false
};

describe('history_search', () => {
  it('resolves_in_both_spellings', () => {
    expect(toolId('mcp__canterlot__history_search')).toBe('canterlot.history_search');
    expect(toolId('canterlot_history_search')).toBe('canterlot.history_search');
  });

  it('names_the_query_and_counts_the_hits', () => {
    const resolved = card(made('mcp__canterlot__history_search', { query: 'карточки' }, hub(HITS), { root: true }))!;
    expect(resolved.line).toBe('Искала в истории: «карточки»');
    expect(resolved.word).toEqual({ word: '2 находки', tone: 'muted' });
    expect(resolved.data.hits.map((hit) => [hit.sessionId, hit.title, hit.archived])).toEqual([
      [CHILD, 'Карточки ленты', false],
      ['other', 'Сборка', true]
    ]);
    expect(resolved.data.hits[0]!.createdAt).toBe(Date.parse('2026-11-06T09:00:00Z'));
  });

  it('an_empty_search_says_nothing_was_found', () => {
    const empty = card(made('canterlot_history_search', { query: 'ничего' }, hub({ hits: [], total: 0, total_capped: false }), { root: false }))!;
    expect(empty.line).toBe('Поиск в истории: «ничего»');
    expect(empty.word).toEqual({ word: 'ничего', tone: 'muted' });
  });

  it('finds_the_typed_answer_after_hit_lines_with_braces', () => {
    // Так печатает воркер: подсказка с совпадениями, пустая строка и компактный JSON ответа.
    const text = [
      '1 of 1 matches, newest first.',
      `- 2026-11-01 · «Тема» · answer · session_id ${CHILD} · block_id block-1`,
      '  Правка {емкости} и **{символы}**',
      '',
      JSON.stringify({ hits: [HITS.hits[0]], next_cursor: null, total: 1, total_capped: false })
    ].join('\n');
    const resolved = card(made('mcp__canterlot__history_search', { query: 'емкости' }, text, { root: true }))!;
    expect(resolved.line).toBe('Искала в истории: «емкости»');
    expect(resolved.word).toEqual({ word: '1 находка', tone: 'muted' });
    expect(resolved.data.hits.map((hit) => [hit.sessionId, hit.title])).toEqual([[CHILD, 'Карточки ленты']]);
  });

  it('takes_the_last_typed_answer_instead_of_json_quoted_in_a_snippet', () => {
    const text = [
      `- 2026-11-01 · «Тема» · answer · session_id ${CHILD} · block_id block-1`,
      '  В тексте был ответ {"hits":[],"total":0,"total_capped":false}',
      '',
      JSON.stringify({ hits: [HITS.hits[1]], next_cursor: null, total: 1, total_capped: false })
    ].join('\n');
    const resolved = card(made('mcp__canterlot__history_search', { query: 'текст' }, text))!;
    expect(resolved.data.hits.map((hit) => hit.sessionId)).toEqual(['other']);
    expect(resolved.word).toEqual({ word: '1 находка', tone: 'muted' });
  });

  it('an_error_and_an_unreadable_answer', () => {
    const failed = made('mcp__canterlot__history_search', { query: 'x' }, 'invalid_arguments: bad query');
    failed.state = 'error';
    expect(card(failed)!.line).toBe('Поиск по истории не удался');
    expect(card(failed)!.data.error).toBe('bad query');
    expect(card(made('mcp__canterlot__history_search', { query: 'x' }, 'no json here'))).toBeNull();
  });
});
