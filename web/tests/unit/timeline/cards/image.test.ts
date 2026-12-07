import { describe, expect, it } from 'vitest';
import { cardDef, resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { ImageData } from '../../../../src/lib/timeline/cards/defs/image';
import { callBlock, made } from './helpers';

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
});
