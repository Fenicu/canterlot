import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { ExecuteData, ScriptData } from '../../../../src/lib/timeline/cards/defs/script';
import { callBlock, made, resultBlock } from './helpers';
import { cardCall } from '../../../../src/lib/timeline/cards/call';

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

const LOOKUP = 'return await api("mcp__taiga__taiga_project_schema","mcp__taiga__taiga_task_list","mcp__taiga__taiga_epic_list","mcp__taiga__taiga_comment_list")';
const LOOKUP_NAMES = ['Схема проекта', 'Список задач', 'Список эпиков', 'Комментарии'];

function lookupCard(code: string, output = '[]', facts: Parameters<typeof made>[3] = {}) {
  return resolveCard(made('codemode', { code }, output, facts), NOW) as
    | (NonNullable<ReturnType<typeof resolveCard>> & { data: ScriptData })
    | null;
}

describe('pi codemode tool lookup', () => {
  it('a_pure_literal_api_lookup_is_a_compact_discovery_card', () => {
    const resolved = lookupCard(LOOKUP)!;
    expect(resolved.line).toBe('Изучила инструменты Taiga · 4');
    expect(resolved.data.calls).toBe(0);
    expect(resolved.data.lookup?.names).toEqual(LOOKUP_NAMES);
    expect(resolved.data.lookup?.provider).toBe('Taiga');
    expect(resolved.data.lookup?.code).toBe(LOOKUP);
    expect(resolved.word).toBeNull();
  });

  it('follows_the_feed_voice_and_running_and_error_states', () => {
    expect(lookupCard(LOOKUP, '[]', { root: false })!.line).toBe('Изучение инструментов Taiga · 4');
    const running = cardCall(callBlock('codemode', { code: LOOKUP }), null, { root: true, working: true });
    expect(resolveCard(running, NOW)!.line).toBe('Изучает инструменты Taiga · 4');
    const neutralRunning = cardCall(callBlock('codemode', { code: LOOKUP }), null, { root: false, working: true });
    expect(resolveCard(neutralRunning, NOW)!.line).toBe('Изучение инструментов Taiga · 4');
    const failed = cardCall(callBlock('codemode', { code: LOOKUP }), resultBlock('boom', { summary: 'error' }), { root: true });
    const resolved = resolveCard(failed, NOW)!;
    expect(resolved.line).toBe('Не изучила инструменты Taiga · 4');
    expect(resolved.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    const stopped = cardCall(callBlock('codemode', { code: LOOKUP }, { state: 'incomplete' }), null, { root: true });
    expect(resolveCard(stopped, NOW)!.line).toBe('Изучение инструментов Taiga · 4');
    expect(resolveCard(stopped, NOW)!.word).toMatchObject({ word: 'прервано' });
  });

  it('accepts_alternate_spacing_quotes_parentheses_and_terminal_newline', () => {
    const variants = [
      `return await api( 'mcp__taiga__taiga_project_schema' , 'mcp__taiga__taiga_task_list', 'mcp__taiga__taiga_epic_list', 'mcp__taiga__taiga_comment_list' );\n`,
      `  return \t await api(\n "mcp__taiga__taiga_project_schema",\n "mcp__taiga__taiga_task_list",\n "mcp__taiga__taiga_epic_list",\n "mcp__taiga__taiga_comment_list",\n)\n`,
      'return api("mcp__taiga__taiga_project_schema","mcp__taiga__taiga_task_list","mcp__taiga__taiga_epic_list","mcp__taiga__taiga_comment_list");',
      'return await api("mcp__taiga__taiga_project_schema","mcp__taiga__taiga_task_list","mcp__taiga__taiga_epic_list","mcp__taiga__taiga_comment_list")\r\n'
    ];
    for (const code of variants) {
      const resolved = lookupCard(code)!;
      expect(resolved, code).not.toBeNull();
      expect(resolved.line).toBe('Изучила инструменты Taiga · 4');
      expect(resolved.data.lookup?.names).toEqual(LOOKUP_NAMES);
    }
  });

  it('rejects_js_line_terminators_between_return_and_expression', () => {
    const name = '"mcp__taiga__taiga_task_list"';
    for (const terminator of ['\n', '\r\n', '\r', '\u2028', '\u2029']) {
      for (const gap of ['', ' ', '  \t']) {
        for (const expression of [`await api(${name})`, `api(${name})`]) {
          const code = `return${gap}${terminator}${expression}`;
          expect(lookupCard(code), JSON.stringify(code)).toBeNull();
        }
      }
      expect(lookupCard(`return${terminator}${terminator}await api(${name})`)).toBeNull();
    }
    // Перенос после await — не ASI: выражение остаётся тем же вызовом.
    expect(lookupCard(`return await\napi(${name})`)?.line).toBe('Изучила инструменты Taiga · 1');
  });

  it('bounds_the_provider_label_in_the_summary_line', () => {
    const server = 's'.repeat(120);
    const resolved = lookupCard(`return await api("mcp__${server}__probe")`)!;
    expect(resolved.data.lookup?.provider).toBe(server);
    expect(resolved.line.length).toBeLessThan(80);
    expect(resolved.line).toContain('…');
    expect(resolved.line).toContain(' · 1');
  });

  it('supports_other_namespaces_and_does_not_attribute_mixed_namespaces_to_one_provider', () => {
    const context = lookupCard('return await api("mcp__plugin_context7_context7__query-docs", "mcp__context7__resolve-library-id")')!;
    expect(context.data.lookup?.provider).toBe('Context7');
    expect(context.line).toBe('Изучила инструменты Context7 · 2');
    expect(context.data.lookup?.names).toEqual(['mcp__plugin_context7_context7__query-docs', 'mcp__context7__resolve-library-id']);

    const canterlot = lookupCard('return await api("mcp__canterlot__memory_search")')!;
    expect(canterlot.data.lookup?.provider).toBe('Canterlot');
    expect(canterlot.line).toBe('Изучила инструменты Canterlot · 1');

    const mixed = lookupCard('return await api("mcp__taiga__taiga_task_list", "mcp__context7__query-docs")')!;
    expect(mixed.data.lookup?.provider).toBe('');
    expect(mixed.line).toBe('Изучила инструменты · 2');
    expect(mixed.data.lookup?.names).toEqual(['Список задач', 'mcp__context7__query-docs']);
  });

  it('generalizes_known_taiga_lists_and_keeps_unknown_operations_literal', () => {
    const known = lookupCard('return await api("mcp__taiga__taiga_userstory_list", "mcp__taiga__taiga_sprint_list")')!;
    expect(known.data.lookup?.names).toEqual(['Список историй', 'Список спринтов']);
    const unknown = lookupCard('return await api("mcp__taiga__taiga_frobnicate")')!;
    expect(unknown.data.lookup?.names).toEqual(['mcp__taiga__taiga_frobnicate']);
    expect(unknown.line).toBe('Изучила инструменты Taiga · 1');
  });

  it('keeps_generic_rendering_for_anything_but_a_pure_bounded_literal_lookup', () => {
    const rejected = [
      '',
      'const r = await tools.mcp__canterlot__memory_update({});\ntext(r);',
      'return await api()',
      'return await api("")',
      'await api("mcp__taiga__taiga_task_list")',
      'const docs = await api("mcp__taiga__taiga_task_list");\nreturn docs;',
      'return await api("mcp__taiga__taiga_task_list");\nreturn await api("mcp__taiga__taiga_epic_list");',
      'return await api("mcp__taiga__taiga_task_list") + await api("mcp__taiga__taiga_epic_list")',
      'const name = "mcp__taiga__taiga_task_list";\nreturn await api(name);',
      'const x = "return await api(\\"mcp__taiga__taiga_task_list\\")";\nreturn x;',
      '// return await api("mcp__taiga__taiga_task_list")',
      'return await api(`mcp__taiga__${name}`)',
      'return await api("mcp__taiga__" + "taiga_task_list")',
      'return await api({ query: "task", namespace: "taiga" })',
      'return await api(["mcp__taiga__taiga_task_list"])',
      'return await api(...names)',
      'return await api("mcp__taiga__taiga_task_list", 42)',
      'console.log(1); return await api("mcp__taiga__taiga_task_list")',
      'return await api("mcp__taiga__taiga_task_list"); console.log(1)',
      'return await api("mcp__taiga__taiga_task_list") // comment',
      'return await api("scripted")',
      'return await api("mcp__taiga__taiga_task_list\\n")',
      'return await api("' + 'mcp__taiga__taiga_task_list'.repeat(40) + '")',
      `return await api(${Array.from({ length: 65 }, (_, i) => `"mcp__taiga__taiga_t${i}"`).join(', ')})`,
      `return await api(${Array.from({ length: 3 }, () => `"mcp__taiga__taiga_task_list"`).join(', ')}, ${'x'.repeat(9000)})`
    ];
    for (const code of rejected) expect(lookupCard(code), code.slice(0, 80)).toBeNull();
  });

  it('rejects_partial_and_truncated_call_text', () => {
    const partial = cardCall(callBlock('codemode', { code: LOOKUP }), null, { root: true });
    partial.partial = true;
    expect(resolveCard(partial, NOW)).toBeNull();
    const truncated = cardCall(callBlock('codemode', { code: LOOKUP }, { truncated: true }), null, { root: true });
    expect(resolveCard(truncated, NOW)).toBeNull();
  });

  it('keeps_calls_first_so_true_children_render_as_before', () => {
    const withCalls = made('codemode', { code: LOOKUP }, '[]', { nested: 2 });
    const resolved = resolveCard(withCalls, NOW) as (NonNullable<ReturnType<typeof resolveCard>> & { data: ScriptData }) | null;
    expect(resolved!.line).toBe('Скрипт: 2 вызова');
    expect(resolved!.data.lookup).toBeNull();
    expect(resolveCard(made('execute', { code: LOOKUP }, '[]'), NOW)!.line).toBe('Скрипт');
  });
});
