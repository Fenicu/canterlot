import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { cardDef, resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import ImageCard from '../../../../src/lib/timeline/cards/ImageCard.svelte';
import { imageErrorText, type ImageData } from '../../../../src/lib/timeline/cards/defs/image';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: ImageData }) | null;
}

describe('codex image generation', () => {
  it('is_an_image_card_in_both_spellings', () => {
    expect(toolId('image_generation')).toBe('image.generation');
    expect(toolId('imageGeneration')).toBe('image.generation');
    // Картинку держит карточка, а не обычный блок: медиа не должно спрятаться.
    expect(cardDef('image.generation')?.media).toBe(true);
  });

  it('the_first_prompt_line_is_the_summary_and_the_whole_prompt_is_kept', () => {
    const prompt = 'Кот в скафандре на фоне Земли\nмягкий свет, плёночное зерно';
    const resolved = card(made('image_generation', prompt, null))!;
    expect(resolved.line).toBe('Картинка: Кот в скафандре на фоне Земли');
    expect(resolved.data.prompt).toBe(prompt);
  });

  it('reads_the_prompt_from_the_call_summary_when_history_has_lost_the_text', () => {
    const block = callBlock('image_generation', {});
    block.text = '';
    block.summary = 'image_generation: маяк на скале';
    const resolved = resolveCard(
      {
        ...made('image_generation', {}, null),
        block,
        argument: 'маяк на скале'
      },
      NOW
    ) as (NonNullable<ReturnType<typeof resolveCard>> & { data: ImageData }) | null;
    expect(resolved!.line).toBe('Картинка: маяк на скале');
  });

  it('an_error_names_the_reason_and_an_empty_call_falls_back', () => {
    const block = callBlock('image_generation', 'маяк на скале');
    block.summary = 'маяк на скале';
    const failed = resolveCard(
      {
        ...made('image_generation', 'маяк на скале', 'Image generation limit reached'),
        block,
        argument: 'маяк на скале',
        state: 'error'
      },
      NOW
    ) as (NonNullable<ReturnType<typeof resolveCard>> & { data: ImageData }) | null;
    expect(failed!.line).toBe('Картинка: маяк на скале');
    expect(failed!.data.error).toBe('Image generation limit reached');
    expect(card(made('image_generation', {}, null))).toBeNull();
  });

  it('a_failed_result_keeps_the_full_prompt_from_the_call', () => {
    const prompt = 'Кот в скафандре на фоне Земли, мягкий свет и плёночное зерно, очень длинная подсказка про детали на фоне.';
    const call = cardCall(
      callBlock('image_generation', prompt, { summary: 'Кот в скафандре на фоне Земли…' }),
      resultBlock('Image generation limit reached', { summary: 'error' }),
      { root: true }
    );
    const resolved = resolveCard(call, NOW)!;
    expect(call.state).toBe('error');
    expect(resolved.line).toBe('Картинка: Кот в скафандре на фоне Земли, мягкий свет и плёночное зерно, очень длинная подсказка про детали на фоне.');
    expect(resolved.data).toMatchObject({ prompt, error: 'Image generation limit reached' });
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });

  it('a_failed_result_without_a_prompt_keeps_the_error_card', () => {
    const call = cardCall(
      callBlock('image_generation', ''),
      resultBlock('Image generation limit reached', { summary: 'error' }),
      { root: true }
    );
    const resolved = resolveCard(call, NOW)!;
    expect(call.state).toBe('error');
    expect(resolved.line).toBe('Картинка');
    expect(resolved.data).toMatchObject({ prompt: '', error: 'Image generation limit reached' });
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(resolveCard(cardCall(callBlock('image_generation', ''), null, { root: true }), NOW)).toBeNull();
  });

  it('an_old_done_block_is_not_reclassified_by_its_text', () => {
    const resolved = card(made('image_generation', 'Image generation limit reached', null))!;
    expect(resolved.line).toBe('Картинка: Image generation limit reached');
    expect(resolved.data.error).toBe('');
    expect(resolved.word).toBeNull();
  });
});

describe('codex image generation card mounted', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it('shows_the_prompt_the_error_and_the_error_word', () => {
    const prompt = 'Кот в скафандре на фоне Земли';
    const call = cardCall(
      callBlock('image_generation', prompt),
      resultBlock('image_generation failed: failed', { summary: 'error' }),
      { root: true }
    );
    const resolved = resolveCard(call, NOW)!;
    expect((resolved.data as ImageData).error).toBe('image_generation failed: failed');
    const env = { open: true, onToggle: () => undefined, load: async () => ({ text: '', offset: 0, total: 0 }), now: NOW, working: false, links: new Map(), background: null, conversationId: 'conv-1', folds: new FeedFolds(), icon: null, requested: false } as unknown as CardEnv;
    instance = mount(ImageCard, { target: document.body, props: { call, data: resolved.data as ImageData, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: false, env } });
    flushSync();
    expect(document.body.querySelector('[data-role="image-error"]')?.textContent).toBe('Генерация картинки не удалась');
    expect(document.body.querySelector('[data-role="image-prompt"]')?.textContent).toBe(prompt);
    expect(document.body.querySelector('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(document.body.textContent).toContain('Картинка: Кот в скафандре на фоне Земли');
  });

  it('keeps_the_typed_limit_mapping_and_unknown_diagnostics_untouched', () => {
    expect(imageErrorText('Image generation limit reached')).toBe('Лимит генерации картинок исчерпан');
    expect(imageErrorText('image_generation failed: failed')).toBe('Генерация картинки не удалась');
    expect(imageErrorText('worker exploded: code 42')).toBe('worker exploded: code 42');
  });

  it('shows_the_limit_error_in_russian_without_a_prompt', () => {
    const call = cardCall(
      callBlock('image_generation', ''),
      resultBlock('Image generation limit reached', { summary: 'error' }),
      { root: true }
    );
    const resolved = resolveCard(call, NOW)!;
    expect((resolved.data as ImageData).error).toBe('Image generation limit reached');
    const env = { open: true, onToggle: () => undefined, load: async () => ({ text: '', offset: 0, total: 0 }), now: NOW, working: false, links: new Map(), background: null, conversationId: 'conv-1', folds: new FeedFolds(), icon: null, requested: false } as unknown as CardEnv;
    instance = mount(ImageCard, { target: document.body, props: { call, data: resolved.data as ImageData, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: false, env } });
    flushSync();
    expect(document.body.querySelector('[data-role="image-error"]')?.textContent).toBe('Лимит генерации картинок исчерпан');
    expect(document.body.querySelector('[data-role="image-prompt"]')?.textContent).toBe('Подсказка не сохранилась');
    expect(document.body.querySelector('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(document.body.textContent).toContain('Картинка');
  });
});
