import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { WikiData } from '../../../../src/lib/timeline/cards/defs/wiki';
import { made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: WikiData }) | null;
}

describe('wiki mcp family', () => {
  it('is_a_family_in_every_harness', () => {
    expect(toolId('mcp__wiki__search_pages')).toBe('wiki.search_pages');
    expect(toolId('wiki_search_pages')).toBe('wiki.search_pages');
    expect(toolId('wiki.search_pages')).toBe('wiki.search_pages');
  });

  it('search_names_the_query_and_the_hits', () => {
    const answer = JSON.stringify([
      { path: 'deploy/runbook', title: 'Выпуск', url: 'https://wiki.example/deploy/runbook' },
      { path: 'deploy/rollback', title: 'Откат' }
    ]);
    const resolved = card(made('mcp__wiki__search_pages', { query: 'деплой' }, answer))!;
    expect(resolved.line).toBe('Вики · поиск «деплой»: 2 · Выпуск');
    expect(resolved.link).toEqual({ text: 'Выпуск', href: 'https://wiki.example/deploy/runbook', external: true });
    expect(resolved.data.rows.map((row) => row.path)).toEqual(['deploy/runbook', 'deploy/rollback']);
  });

  it('a_page_and_an_update_show_the_path_and_the_link', () => {
    const page = card(made('mcp__wiki__get_page', { path: 'deploy/runbook' }, JSON.stringify({ path: 'deploy/runbook', title: 'Выпуск', url: 'https://wiki.example/deploy/runbook' })))!;
    expect(page.line).toBe('Вики · страница deploy/runbook');
    expect(page.link?.href).toBe('https://wiki.example/deploy/runbook');
    const updated = card(made('mcp__wiki__update_page', { path: 'deploy/runbook', content: 'x' }, JSON.stringify({ path: 'deploy/runbook' })))!;
    expect(updated.line).toBe('Вики · правка deploy/runbook');
  });

  it('an_error_and_an_unreadable_answer', () => {
    const failed = made('mcp__wiki__search_pages', { query: 'x' }, 'wiki_unavailable: no connection');
    failed.state = 'error';
    expect(card(failed)!.line).toBe('Вики: no connection');
    expect(card(made('mcp__wiki__search_pages', { query: 'x' }, 'no json'))).toBeNull();
  });
});
