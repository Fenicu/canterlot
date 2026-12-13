import { describe, expect, it } from 'vitest';
import { cardNoise, resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import { made } from './helpers';

const NOW = Date.parse('2026-11-07T10:00:00Z');
const READ = { repo: 'demo/reader', version: 'v2.0', file_path: 'src/parser/reader.rs', offset: 343, limit: 111 };
const GREP = { repo: 'demo/reader', pattern: 'parse_header', path: 'src', glob: '*.rs', head_limit: 13 };

describe('context7 source cards', () => {
  it('read_code_names_the_file_and_start_line_without_inventing_the_end', () => {
    const resolved = resolveCard(made('mcp__context7__read_code', READ, 'fn parse_header() {}'), NOW)!;
    expect(resolved.line).toBe('Чтение: reader.rs · с 343-й строки');
    expect(resolved.line).not.toContain('111');
    expect(resolved.line).not.toContain('v2.0');
    expect(resolved.def.noise).toBe(true);
  });

  it('read_and_grep_resolve_in_every_harness_spelling', () => {
    for (const name of [
      'mcp__context7__read_code',
      'mcp__context7__read-code',
      'mcp__plugin_context7_context7__read_code',
      'context7.read_code',
      'context7.read-code',
      'context7_read_code',
      'context7_read-code'
    ]) {
      expect(toolId(name).startsWith('context7.'), name).toBe(true);
      expect(resolveCard(made(name, READ, 'code'), NOW)?.line, name).toBe('Чтение: reader.rs · с 343-й строки');
    }
    for (const name of ['mcp__context7__grep_code', 'context7.grep-code', 'context7_grep_code']) {
      const line = resolveCard(made(name, GREP, 'src/lib.rs:1:parse_header'), NOW)!.line;
      expect(line, name).toBe('Поиск кода: parse_header');
      expect(line, name).not.toContain('13');
    }
  });

  it('read_code_without_offset_just_names_the_file', () => {
    expect(
      resolveCard(made('mcp__context7__read_code', { repo: READ.repo, version: READ.version, file_path: READ.file_path }, 'code'), NOW)!.line
    ).toBe('Чтение: reader.rs');
  });

  it('glob_code_names_the_pattern_or_the_folder', () => {
    expect(
      resolveCard(made('mcp__context7__glob_code', { repo: 'demo/reader', pattern: 'src/**/*.rs', head_limit: 100 }, 'src/lib.rs'), NOW)!.line
    ).toBe('Файлы: src/**/*.rs');
    expect(resolveCard(made('context7.glob-code', { repo: 'demo/reader', path: 'src/parser' }, 'src/parser/reader.rs'), NOW)!.line).toBe(
      'Файлы: src/parser'
    );
  });

  it('find_symbol_words_definition_references_and_outline', () => {
    expect(
      resolveCard(
        made('mcp__context7__find_symbol', { repo: 'demo/reader', operation: 'definition', symbol: 'parse_header', path: 'src/parser/reader.rs' }, 'def'),
        NOW
      )!.line
    ).toBe('Определение: parse_header · reader.rs');
    expect(
      resolveCard(made('context7.find-symbol', { repo: 'demo/reader', operation: 'references', symbol: 'parse_header' }, 'refs'), NOW)!.line
    ).toBe('Ссылки: parse_header');
    expect(
      resolveCard(made('context7_find_symbol', { repo: 'demo/reader', operation: 'outline', path: 'src/parser/reader.rs' }, 'outline'), NOW)!.line
    ).toBe('Структура: reader.rs');
    // Операция необязательна и по умолчанию означает определение.
    expect(resolveCard(made('mcp__context7__find_symbol', { repo: 'demo/reader', symbol: 'parse_header' }, 'def'), NOW)!.line).toBe(
      'Определение: parse_header'
    );
  });

  it('upgrade_guide_and_docs_feedback_stay_concise_and_do_not_echo_the_comment', () => {
    expect(
      resolveCard(
        made('mcp__context7__get_upgrade_guide', { libraryId: '/vercel/next.js', fromVersion: '14.2.35', toVersion: '16' }, 'guide'),
        NOW
      )!.line
    ).toBe('Обновление: next.js · с 14.2.35 на 16');
    const feedback = resolveCard(
      made('context7.get-upgrade-guide', { library_id: '/vercel/next.js', from_version: '14' }, 'guide'),
      NOW
    );
    expect(feedback!.line).toBe('Обновление: next.js · с 14');
    const review = resolveCard(
      made(
        'mcp__context7__submit_docs_feedback',
        { libraryId: '/vercel/next.js', score: 4, comment: 'SUPERSECRET_COMMENT не для ленты' },
        'ok'
      ),
      NOW
    )!;
    expect(review.line).toBe('Отзыв о документации: next.js');
    expect(review.line).not.toContain('SUPERSECRET_COMMENT');
  });

  it('ordinary_docs_keep_their_names_in_both_spellings', () => {
    expect(resolveCard(made('mcp__plugin_context7_context7__query-docs', { libraryId: '/vercel/next.js', query: 'routing' }, 'docs'), NOW)!.line).toBe(
      'Документация: next.js — routing'
    );
    expect(resolveCard(made('mcp__context7__query_docs', { libraryId: '/vercel/next.js', query: 'routing' }, 'docs'), NOW)!.line).toBe(
      'Документация: next.js — routing'
    );
    expect(resolveCard(made('mcp__context7__resolve_library_id', { libraryName: 'svelte' }, 'ids'), NOW)!.line).toBe(
      'Документация: поиск библиотеки svelte'
    );
    expect(resolveCard(made('context7.get-library-docs', { libraryId: '/vercel/next.js', topic: 'routing' }, 'docs'), NOW)!.line).toBe(
      'Документация: next.js — routing'
    );
  });

  it('subjects_are_clipped_and_never_carry_newlines_query_strings_or_secrets', () => {
    const grep = resolveCard(
      made('mcp__context7__grep_code', { ...GREP, pattern: 'parse_header\nhttps://example.com/x?token=SUPERSECRET' }, 'hit'),
      NOW
    )!.line;
    expect(grep).toContain('parse_header');
    expect(grep).not.toContain('SUPERSECRET');
    expect(grep).not.toContain('\n');

    const read = resolveCard(made('mcp__context7__read_code', { ...READ, file_path: 'src/reader.rs?token=SUPERSECRET' }, 'code'), NOW)!.line;
    expect(read).toBe('Чтение: reader.rs · с 343-й строки');

    const docs = resolveCard(
      made('mcp__context7__query-docs', { libraryId: '/vercel/next.js', query: 'routing token=SUPERSECRET' }, 'docs'),
      NOW
    )!.line;
    expect(docs).not.toContain('SUPERSECRET');

    const long = resolveCard(made('mcp__context7__grep_code', { ...GREP, pattern: 'a'.repeat(200) }, 'hit'), NOW)!.line;
    expect(long).toContain('…');
    expect(long.length).toBeLessThan(90);
  });

  it('authorization_values_and_url_userinfo_never_reach_the_line', () => {
    const docs = resolveCard(
      made(
        'mcp__context7__query-docs',
        { libraryId: '/vercel/next.js', query: 'routing Authorization: Bearer SYNTH_ONE SYNTH_TWO' },
        'docs'
      ),
      NOW
    )!.line;
    expect(docs).toContain('routing');
    expect(docs).toContain('Authorization: …');
    expect(docs).not.toContain('SYNTH_ONE');
    expect(docs).not.toContain('SYNTH_TWO');
    expect(docs).not.toContain('Bearer');

    const grep = resolveCard(
      made('mcp__context7__grep_code', { ...GREP, pattern: 'https://alice:SYNTHPASS@example.com/docs?x=1' }, 'hit'),
      NOW
    )!.line;
    expect(grep).toContain('https://example.com/docs');
    expect(grep).not.toContain('SYNTHPASS');
    expect(grep).not.toContain('alice');
  });

  it('question_marks_of_a_search_pattern_are_not_url_queries', () => {
    expect(resolveCard(made('mcp__context7__grep_code', { ...GREP, pattern: 'colou?r=red' }, 'hit'), NOW)!.line).toBe(
      'Поиск кода: colou?r=red'
    );
    expect(resolveCard(made('mcp__context7__grep_code', { ...GREP, pattern: 'token validation' }, 'hit'), NOW)!.line).toBe(
      'Поиск кода: token validation'
    );
  });

  it('a_very_long_subject_is_clipped_without_leaking_its_tail', () => {
    const pattern = `${'a'.repeat(20_000)} token=SYNTHSECRET_TAIL`;
    const line = resolveCard(made('mcp__context7__grep_code', { ...GREP, pattern }, 'hit'), NOW)!.line;
    expect(line.startsWith('Поиск кода: aaa')).toBe(true);
    expect(line.length).toBeLessThan(90);
    expect(line).not.toContain('SYNTHSECRET_TAIL');
  });

  it('malformed_foreign_and_unknown_calls_keep_the_generic_fallback', () => {
    const cases: [string, unknown][] = [
      ['mcp__context7__read_code', { repo: 'demo/reader' }],
      ['mcp__context7__read_code', { file_path: 'src/reader.rs' }],
      ['mcp__context7__grep_code', { repo: 'demo/reader' }],
      ['mcp__context7__grep_code', { pattern: 'parse_header' }],
      ['mcp__context7__glob_code', { pattern: 'src/**/*.rs' }],
      ['mcp__context7__find_symbol', { repo: 'demo/reader', operation: 'definition' }],
      ['mcp__context7__find_symbol', { repo: 'demo/reader', operation: 'bogus', symbol: 'x' }],
      ['mcp__context7__get_upgrade_guide', { libraryId: '/vercel/next.js' }],
      ['mcp__context7__submit_docs_feedback', { libraryId: '/vercel/next.js', score: 4 }],
      ['mcp__context7__frobnicate', { libraryId: '/vercel/next.js', query: 'routing' }],
      ['mcp__context7__query-docs', {}],
      ['mcp__github__read_code', READ],
      ['mcp__evil__query-docs', { libraryId: '/vercel/next.js', query: 'routing' }]
    ];
    for (const [name, input] of cases) expect(resolveCard(made(name, input, 'out'), NOW), name).toBeNull();
  });

  it('working_and_error_states_are_the_card_words_not_a_generic_block', () => {
    const running = made('mcp__context7__read_code', READ, 'code');
    running.state = 'running';
    expect(resolveCard(running, NOW)!.word).toMatchObject({ word: 'идёт' });
    const failed = made('mcp__context7__grep_code', GREP, 'boom');
    failed.state = 'error';
    const resolved = resolveCard(failed, NOW)!;
    expect(resolved.line).toBe('Поиск кода: parse_header');
    expect(resolved.word).toMatchObject({ word: 'ошибка' });
  });

  it('media_bearing_calls_are_not_folded_as_noise', () => {
    expect(cardNoise({ kind: 'tool_call', toolName: 'mcp__context7__read_code' })).toBe(true);
    expect(cardNoise({ kind: 'tool_call', toolName: 'mcp__context7__read_code', media: [{}] })).toBe(false);
  });
});
