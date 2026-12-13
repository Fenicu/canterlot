import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { BlockModel } from '#lib/stores/blocks.js';
import { FeedFolds } from '#lib/timeline/folds.js';
import ReasoningBlock from '#lib/timeline/ReasoningBlock.svelte';

const NOW = Date.parse('2026-12-04T07:43:00.000Z');

describe('live reasoning window', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it('renders_streamed_headings_and_bold_without_raw_markers', () => {
    const block = new BlockModel('reasoning-live', 'reasoning');
    block.text = '## План\n**Важно** решить';
    block.state = 'streaming';
    block.createdAt = NOW;
    block.startedAt = NOW;
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(ReasoningBlock, { target, props: { block, folds: new FeedFolds(), now: NOW } });
    flushSync();

    const window = target.querySelector<HTMLElement>('[data-role="reasoning-window"]')!;
    expect(window).not.toBeNull();
    expect(window.textContent).not.toContain('**');
    expect(window.textContent).not.toContain('##');
    expect(window.textContent).toContain('План');
    expect(window.querySelector('[data-heading]')?.textContent).toBe('План');
    expect(window.querySelector('.bold')?.textContent).toBe('Важно');
  });

  it('keeps_the_tail_readable_when_the_summary_ends_a_paragraph', () => {
    const block = new BlockModel('reasoning-tail', 'reasoning');
    block.text = 'Длинная мысль без переводов строк: ' + 'а'.repeat(2200) + '\n\n';
    block.state = 'streaming';
    block.createdAt = NOW;
    block.startedAt = NOW;
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(ReasoningBlock, { target, props: { block, folds: new FeedFolds(), now: NOW } });
    flushSync();

    const window = target.querySelector<HTMLElement>('[data-role="reasoning-window"]')!;
    expect(window.textContent).toContain('а');
    expect(window.querySelectorAll('.live-line')).toHaveLength(1);
  });

  it('shows_a_clean_preview_for_finished_markup', () => {
    const block = new BlockModel('reasoning-preview', 'reasoning');
    block.text = '**Проверка** и `тест`\n\n' + Array.from({ length: 50 }, (_, index) => `слово${index + 1}`).join(' ');
    block.state = 'final';
    block.createdAt = NOW;
    block.startedAt = NOW;
    block.finishedAt = NOW + 1_000;
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(ReasoningBlock, { target, props: { block, folds: new FeedFolds(), now: NOW } });
    flushSync();

    expect(target.querySelector('.reasoning')?.getAttribute('data-presentation')).toBe('collapsed');
    const preview = target.querySelector('.preview');
    expect(preview?.textContent).toBe('Проверка и тест');
    expect(preview?.textContent).not.toContain('**');
  });
});
