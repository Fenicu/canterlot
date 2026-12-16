import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:00:00Z');
let instance: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

function env(open: boolean): CardEnv {
  return {
    open,
    onToggle: () => undefined,
    icon: null,
    folds: new FeedFolds(),
    load: async () => ({ content: '', offset: 0, rev: 0, state: 'final', total_bytes: 0 }),
    now: NOW,
    working: false,
    links: { children: () => [], result: () => null, parent: () => null, background: () => null, carrier: () => null },
    background: null,
    conversationId: 'conv-details',
    requested: false
  };
}

function render(call: CardCall, open = false): HTMLElement {
  if (instance) {
    void unmount(instance);
    instance = undefined;
  }
  document.body.textContent = '';
  const resolved = resolveCard(call, NOW);
  expect(resolved, call.id).not.toBeNull();
  if (!resolved) throw new Error('card did not resolve');
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(resolved.view.render as Parameters<typeof mount>[0], {
    target,
    props: { call, data: resolved.data, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: resolved.def.quiet, env: env(open) }
  });
  flushSync();
  return target;
}

function el(root: ParentNode, selector: string): Element {
  const node = root.querySelector(selector);
  expect(node, selector).not.toBeNull();
  if (!node) throw new Error(`missing ${selector}`);
  return node;
}

function textOf(root: Element, role: string): string {
  return (el(root, `[data-role="${role}"]`).textContent ?? '').replace(/\s+/g, ' ').trim();
}

function failed(tool: string, input: unknown, output: string): CardCall {
  return cardCall(callBlock(tool, input), resultBlock(output, { summary: 'error' }), { root: true });
}

const RESOLVE_OUTPUT = [
  'Available Libraries:',
  '',
  '- Title: Svelte',
  '- Context7-compatible library ID: /sveltejs/svelte',
  '- Description: Cybernetically enhanced web apps',
  '- Code Snippets: 2972',
  '- Source Reputation: High',
  '- Benchmark Score: 78.4',
  '',
  '- Title: SvelteKit',
  '- Context7-compatible library ID: /sveltejs/kit',
  '- Description: Web development kit',
  '- Source Reputation: Medium',
  '- Relevance: 7.5',
  '- Rank: 2'
].join('\n');

const DOCS_OUTPUT = [
  'Library: /acme/widget',
  'Version: 15.2.0',
  'Source Reputation: High',
  'Benchmark Score: 84.5',
  'Code Snippets: 1234',
  '',
  '## Routing basics',
  'Source: https://docs.example/guide/routing?token=SYNTHSECRET#intro',
  'Routes select the handler for a path.',
  '',
  '```ts',
  "import { route } from 'widget';",
  "const handler = route('/home');",
  '```',
  '',
  '## Error handling',
  '```bash',
  'widget build',
  '```',
  'Source: https://user:pass@docs.example/cli',
  '',
  '![img](https://evil.example/pixel.png)',
  '[click](javascript:alert(1))',
  'Tail marker: UNIQUE_FULL_RESPONSE_MARKER'
].join('\n');

describe('context7 enriched resolve candidates', () => {
  it('shows_candidates_with_identifier_reputation_benchmark_and_only_explicit_relevance', () => {
    const call = made('mcp__context7__resolve-library-id', { libraryName: 'svelte' }, RESOLVE_OUTPUT);
    expect(resolveCard(call, NOW)!.line).toBe('Документация: поиск библиотеки svelte');
    const target = render(call);

    const candidates = target.querySelectorAll('[data-role="context7-candidate"]');
    expect(candidates).toHaveLength(2);

    const first = candidates[0]!.textContent ?? '';
    expect(first).toContain('Svelte');
    expect(first).toContain('/sveltejs/svelte');
    expect(first).toContain('сниппетов: 2972');
    expect(first).toContain('репутация: высокая');
    expect(first).toContain('бенчмарк: 78.4');
    expect(first).not.toContain('релевантность');
    expect(first).not.toContain('место:');

    const second = candidates[1]!.textContent ?? '';
    expect(second).toContain('/sveltejs/kit');
    expect(second).toContain('репутация: средняя');
    expect(second).toContain('релевантность: 7.5');
    expect(second).toContain('место: 2');
    expect(second).not.toContain('сниппетов');
    expect(second).not.toContain('бенчмарк');
  });

  it('keeps_plain_resolve_text_and_unstructured_docs_compact', () => {
    const call = made('mcp__context7__resolve-library-id', { libraryName: 'svelte' }, 'Documentation…');
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Документация: поиск библиотеки svelte');
    const target = render(call, true);
    expect(target.querySelector('[data-role="context7-candidates"]')).toBeNull();
    expect(el(target, '[data-role="card-raw"]').textContent ?? '').toContain('Documentation…');
  });
});

describe('context7 query docs details', () => {
  it('shows_requested_and_served_versions_sections_bounded_examples_sources_and_counts', () => {
    const call = made('mcp__context7__query-docs', { libraryId: '/acme/widget', version: '14', query: 'routing' }, DOCS_OUTPUT);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Документация: widget — routing');

    const target = render(call);
    const version = textOf(target, 'context7-version');
    expect(version).toContain('14');
    expect(version).toContain('15.2.0');

    const titles = [...target.querySelectorAll('[data-role="context7-section-title"]')].map((node) => node.textContent?.trim() ?? '');
    expect(titles).toContain('Routing basics');
    expect(titles).toContain('Error handling');

    const examples = target.querySelectorAll('[data-role="context7-example"]');
    expect(examples).toHaveLength(2);
    expect(textOf(examples[0] as Element, 'context7-example-lang')).toContain('ts');
    expect(textOf(examples[0] as Element, 'context7-example-code')).toContain("route('/home')");
    expect(textOf(examples[1] as Element, 'context7-example-lang')).toContain('bash');
    expect(textOf(examples[1] as Element, 'context7-example-code')).toContain('widget build');

    const allText = target.textContent ?? '';
    expect(allText).toContain('1234');
    expect(allText).toContain('сниппет');
    expect(allText).toContain('2');
    expect(allText).toContain('пример');
    expect(allText).not.toContain('SYNTHSECRET');
    expect(allText).not.toContain('pass@');
    expect(target.querySelector('img')).toBeNull();
    expect(target.querySelector('script')).toBeNull();
    expect(target.querySelector('a[href^="javascript"]')).toBeNull();

    const safeLinks = [...target.querySelectorAll('a')];
    expect(safeLinks.length).toBeGreaterThan(0);
    for (const link of safeLinks) {
      expect(link.getAttribute('href')).toMatch(/^https:\/\/docs\.example\//);
      expect(link.getAttribute('rel')).toContain('noopener');
    }

    const opened = render(call, true);
    expect(el(opened, '[data-role="card-raw"]').textContent ?? '').toContain('UNIQUE_FULL_RESPONSE_MARKER');
  });

  it('does_not_guess_versions_from_the_library_id_or_render_untrusted_markup', () => {
    const output = [
      'Library: /acme/widget/v9.9.9',
      '',
      '## Hello <img src="x">',
      'Source: javascript:alert(1)',
      '',
      '```ts',
      'const safe = "<script>alert(1)</script>";',
      '```'
    ].join('\n');
    const call = made('mcp__context7__query-docs', { libraryId: '/acme/widget', query: 'routing' }, output);
    const target = render(call);

    expect(target.querySelector('[data-role="context7-version"]')).toBeNull();
    expect(target.textContent ?? '').not.toContain('отдана');
    expect(target.textContent ?? '').not.toContain('серверная версия');
    expect(textOf(el(target, '[data-role="context7-example"]'), 'context7-example-code')).toContain('const safe');
    expect(target.querySelector('img')).toBeNull();
    expect(target.querySelector('script')).toBeNull();
    expect(target.querySelector('a[href^="javascript"]')).toBeNull();
    expect(target.querySelector('[data-role="context7-example-source"] a')).toBeNull();
  });

  it('bounds_many_sections_and_examples_and_keeps_the_full_response_reachable', () => {
    const blocks = Array.from({ length: 8 }, (_, block) => {
      const code = Array.from({ length: 30 }, (_, line) => `const line_${block}_${line} = ${line};`);
      code.push(`TAIL_PREVIEW_MARKER_${block}`);
      return `## Section ${block + 1}\n\`\`\`ts\n${code.join('\n')}\n\`\`\``;
    });
    const sections = Array.from({ length: 20 }, (_, index) => `## Heading ${index + 1}`);
    const output = [...blocks, ...sections].join('\n');
    const call = made('mcp__context7__query-docs', { libraryId: '/acme/widget', query: 'large' }, output);
    const target = render(call);

    expect(target.querySelectorAll('[data-role="context7-example"]')).toHaveLength(4);
    const titles = target.querySelectorAll('[data-role="context7-section-title"]');
    expect(titles.length).toBeGreaterThan(0);
    expect(titles.length).toBeLessThanOrEqual(12);
    for (const example of target.querySelectorAll('[data-role="context7-example-code"]')) {
      expect((example.textContent ?? '').length).toBeLessThan(1500);
    }
    expect(target.textContent).not.toContain('TAIL_PREVIEW_MARKER_0');

    const opened = render(call, true);
    const buttons = [...opened.querySelectorAll('button')].map((button) => button.textContent ?? '');
    expect(buttons.some((text) => text.includes('Показать полностью'))).toBe(true);
  });

  it('shows_an_error_message_and_keeps_empty_docs_without_fake_counts', () => {
    const errorCall = failed('mcp__context7__query-docs', { libraryId: '/acme/widget', query: 'routing' }, 'upstream_error: documentation unavailable');
    const failedCard = resolveCard(errorCall, NOW)!;
    expect(failedCard.line).toBe('Документация: widget — routing');
    expect(failedCard.word).toMatchObject({ word: 'ошибка' });
    const errorTarget = render(errorCall);
    expect(textOf(errorTarget, 'context7-error')).toContain('documentation unavailable');
    expect(errorTarget.querySelector('[data-role="context7-example"]')).toBeNull();

    const empty = made('mcp__context7__query-docs', { libraryId: '/acme/widget', query: 'routing' }, '');
    expect(resolveCard(empty, NOW)!.line).toBe('Документация: widget — routing');
    const emptyTarget = render(empty);
    expect(emptyTarget.querySelector('[data-role="context7-error"]')).toBeNull();
    expect(emptyTarget.querySelector('[data-role="context7-examples"]')).toBeNull();
    expect(emptyTarget.textContent).not.toContain('сниппетов');
  });
});

describe('context7 additional code navigation operations', () => {
  it('reads_callers_callees_trace_search_impact_map_and_diff_in_both_spellings', () => {
    const cases: [string, Record<string, string>, string][] = [
      ['find_callers', { repo: 'demo/reader', symbol: 'parse_header' }, 'Вызовы: parse_header'],
      ['find_callees', { repo: 'demo/reader', symbol: 'parse_header' }, 'Вызываемые: parse_header'],
      ['trace_call_path', { repo: 'demo/reader', from_symbol: 'parse_header', to_symbol: 'read_line' }, 'Путь вызова: parse_header → read_line'],
      ['search_code', { repo: 'demo/reader', query: 'parse_header' }, 'Поиск кода: parse_header'],
      ['analyze_impact', { repo: 'demo/reader', symbol: 'parse_header' }, 'Влияние: parse_header'],
      ['get_repo_map', { repo: 'demo/reader' }, 'Карта репозитория: demo/reader'],
      ['diff_code', { repo: 'demo/reader', from: 'v1.0.0', to: 'v2.0.0' }, 'Разница кода: v1.0.0 → v2.0.0']
    ];
    for (const [op, input, expected] of cases) {
      for (const name of [`mcp__context7__${op}`, `context7.${op.replace(/_/g, '-')}`, `context7_${op}`, `context7.${op}`]) {
        const resolved = resolveCard(made(name, input, 'ok'), NOW);
        expect(resolved, name).not.toBeNull();
        expect(resolved!.line, name).toBe(expected);
      }
    }
    const secret = resolveCard(
      made('mcp__context7__analyze_impact', { repo: 'demo/reader', symbol: 'parse_header token=SYNTHSECRET' }, 'ok'),
      NOW
    )!;
    expect(secret.line).toContain('token: …');
    expect(secret.line).not.toContain('SYNTHSECRET');

    expect(resolveCard(made('mcp__context7__find_callers', { repo: 'demo/reader' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('mcp__context7__trace_call_path', { repo: 'demo/reader', from_symbol: 'parse_header' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('mcp__context7__diff_code', { from: 'a', to: 'b' }, 'ok'), NOW)).toBeNull();
  });
});
