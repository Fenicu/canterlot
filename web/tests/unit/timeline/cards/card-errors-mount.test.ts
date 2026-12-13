import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { callBlock, resultBlock } from './helpers';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';

const NOW = Date.parse('2026-11-07T10:05:00Z');

const env: CardEnv = {
  open: false,
  onToggle: () => {},
  icon: null,
  folds: new FeedFolds(),
  load: async () => {
    throw new Error('unused');
  },
  now: NOW,
  working: false,
  links: null as unknown as CardEnv['links'],
  background: null,
  conversationId: '01a1b3b9-0000-7000-8000-00000000aa01',
  requested: false
} as CardEnv;

let instance: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

/** Монтирует карточку, которую выбрал реестр: ошибка разбора видна, а не спрятана за boundary. */
function render(call: CardCall): string {
  const resolved = resolveCard(call, NOW);
  if (!resolved) return '';
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(resolved.view.render as Parameters<typeof mount>[0], {
    target,
    props: { call, data: resolved.data, line: resolved.line, link: resolved.link, word: resolved.word, quiet: resolved.def.quiet, grows: false, env }
  });
  flushSync();
  return (target.textContent ?? '').replace(/\s+/g, ' ').trim();
}

const failed = (tool: string, input: unknown, output: string) => cardCall(callBlock(tool, input), resultBlock(output, { summary: 'error' }), { root: true });

describe('error cards mount as their own kind', () => {
  it('alarm_list_shows_the_hub_error_instead_of_an_empty_list', () => {
    const text = render(failed('mcp__canterlot__alarm_list', {}, 'internal: alarms are unavailable'));
    expect(text).toContain('Будильники не прочитаны: alarms are unavailable');
    expect(text).toContain('ошибка');
    expect(text).not.toContain('ни одного');
  });

  it('limits_shows_the_hub_error_instead_of_no_data', () => {
    const text = render(failed('mcp__canterlot__canterlot_limits', {}, 'provider_error: the provider is down'));
    expect(text).toContain('Лимиты не прочитаны: the provider is down');
    expect(text).toContain('ошибка');
    expect(text).not.toContain('данных пока нет');
  });
});
