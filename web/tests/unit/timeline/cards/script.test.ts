import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { ExecuteData } from '../../../../src/lib/timeline/cards/defs/script';
import { made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: ExecuteData }) | null;
}

describe('opencode execute', () => {
  it('is_a_script_card_in_every_spelling', () => {
    expect(toolId('execute')).toBe('script.code');
    expect(toolId('Execute')).toBe('script.code');
    // Pi Code Mode остаётся своей карточкой.
    expect(toolId('codemode')).toBe('script.run');
  });

  it('shows_a_script_line_and_keeps_the_code_for_the_fold', () => {
    const code = 'const docs = await tools.context7["query-docs"]({ library: "svelte" });\nreturn docs;';
    const resolved = card(made('execute', { code }, null))!;
    expect(resolved.line).toBe('Скрипт');
    expect(resolved.data.code).toBe(code);
    expect(resolved.def.noise).toBe(true);
  });

  it('counts_the_calls_the_script_made', () => {
    const code = 'await tools.context7["query-docs"]({ library: "svelte" });';
    const one = card(made('execute', { code }, null, { nested: 1 }))!;
    const two = card(made('execute', { code }, null, { nested: 2 }))!;
    const five = card(made('execute', { code }, null, { nested: 5 }))!;
    expect(one.line).toBe('Скрипт: 1 вызов');
    expect(two.line).toBe('Скрипт: 2 вызова');
    expect(five.line).toBe('Скрипт: 5 вызовов');
    expect(two.data.code).toBe(code);
  });

  it('an_error_keeps_the_script_and_falls_back_when_there_is_no_code', () => {
    const failed = made('execute', { code: 'throw new Error("boom")' }, 'error: boom');
    failed.state = 'error';
    expect(card(failed)!.line).toBe('Скрипт');
    expect(card(failed)!.word).toMatchObject({ word: 'ошибка' });
    expect(card(made('execute', { nothing: true }, 'ok'))).toBeNull();
  });
});
