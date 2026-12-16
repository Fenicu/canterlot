import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import AnswerCard from '../../../../src/lib/timeline/AnswerCard.svelte';
import { BlockModel } from '../../../../src/lib/stores/blocks';
import { cardCall, type CallFacts } from '../../../../src/lib/timeline/cards/call';
import { parseAgentResult, type BrowserData } from '../../../../src/lib/timeline/cards/defs/browser';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { RowsCache } from '../../../../src/lib/timeline/rows';
import type { TimelineEntry } from '../../../../src/lib/stores/timeline';
import { callBlock, resultBlock } from './helpers';

const START = Date.parse('2026-11-07T10:00:00Z');
const NOW = START + 5_000;

let instances: ReturnType<typeof mount>[] = [];

afterEach(() => {
  for (const instance of instances) void unmount(instance);
  instances = [];
  document.body.textContent = '';
});

function env(open: boolean, now = NOW): CardEnv {
  return {
    open,
    onToggle: () => undefined,
    load: async () => ({ text: '', offset: 0, total: 0 }) as never,
    now,
    working: false,
    links: new Map() as never,
    background: null,
    conversationId: 'conv-1',
    folds: new FeedFolds(),
    icon: null,
    requested: false
  };
}

function browserCall(
  tool: string,
  input: unknown,
  output: string | null,
  opts: { block?: Partial<BlockModel>; result?: Partial<BlockModel>; facts?: CallFacts } = {}
): CardCall {
  const call = callBlock(tool, input, opts.block);
  const result = output === null ? null : resultBlock(output, opts.result);
  return cardCall(call, result, { root: true, ...opts.facts });
}

function render(call: CardCall, opts: { open?: boolean; now?: number } = {}) {
  const resolved = resolveCard(call, opts.now ?? NOW);
  if (!resolved) throw new Error('Expected a browser card');
  const target = document.createElement('div');
  document.body.appendChild(target);
  const instance = mount(resolved.view.render as Parameters<typeof mount>[0], {
    target,
    props: {
      call,
      data: resolved.data,
      line: resolved.line,
      link: resolved.link,
      word: resolved.word,
      grows: false,
      quiet: resolved.def.quiet,
      env: env(opts.open ?? false, opts.now ?? NOW)
    }
  });
  instances.push(instance);
  flushSync();
  return { target, resolved };
}

function domStrings(target: HTMLElement): string[] {
  const values: string[] = [target.textContent ?? ''];
  const elements: Element[] = [target, ...target.querySelectorAll('*')];
  for (const element of elements) {
    for (const attribute of element.attributes) values.push(attribute.value);
    if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement || element instanceof HTMLSelectElement) values.push(element.value);
  }
  return values;
}

/** Текст, доступные подписи и адреса без геометрии иконок и служебных атрибутов разметки. */
function textualDomStrings(target: HTMLElement): string[] {
  const textAttributes = new Set(['aria-label', 'aria-description', 'title', 'alt', 'placeholder', 'value', 'href', 'src', 'download']);
  const values: string[] = [target.textContent ?? ''];
  const elements: Element[] = [target, ...target.querySelectorAll('*')];
  for (const element of elements) {
    for (const attribute of element.attributes) {
      if (textAttributes.has(attribute.name)) values.push(attribute.value);
    }
    if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement || element instanceof HTMLSelectElement) values.push(element.value);
  }
  return values;
}

function assertNoSentinel(target: HTMLElement, sentinel: string): void {
  for (const value of domStrings(target)) expect(value).not.toContain(sentinel);
}

function assertDomNoMatch(target: HTMLElement, pattern: RegExp): void {
  for (const value of textualDomStrings(target)) expect(value).not.toMatch(pattern);
}

const CLICK_WITH_CHANGES = [
  '[demo] tab 12 "Настройки" https://example.com/settings',
  'Effects:',
  '- A dialog "Настройки уведомлений" [ref=e509] appeared.',
  '- Focus moved to dialog "Настройки уведомлений" [ref=e509].',
  'Changes since your last call:',
  '- Another Agent F call navigated tab 12 to https://other.example/account.',
  'Result:',
  'Clicked button "Настройки" [ref=e508].',
  '[since=aa11]'
].join('\n');

describe('browser action journal rows', () => {
  it('shows_click_effect_in_the_row_and_keeps_changes_from_another_call_separate', () => {
    const call = browserCall('mcp__agent-f-mini2__click', { ref: 'e508' }, CLICK_WITH_CHANGES, { facts: { root: false } });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('agent-f-mini2 · Нажатие «Настройки» → появилось окно «Настройки уведомлений»');
    expect(resolved.line).not.toContain('other.example');
    expect((resolved.data as BrowserData).changes).toEqual(['Another Agent F call navigated tab 12 to https://other.example/account.']);

    const folded = render(call, { open: false });
    expect(folded.target.textContent).toContain('Нажатие «Настройки» → появилось окно «Настройки уведомлений»');
    expect(folded.target.textContent).not.toContain('other.example');

    const opened = render(call, { open: true });
    expect(opened.target.querySelector('[data-role="browser-effects"]')?.textContent).toContain('появилось окно «Настройки уведомлений»');
    expect(opened.target.querySelector('[data-role="browser-changes"]')?.textContent).toContain('other.example');
    expect(opened.target.querySelectorAll('[data-card]')).toHaveLength(1);
  });

  it('does_not_claim_an_effect_for_an_error_or_interrupted_action', () => {
    const failedOutput = [
      '[demo] tab 12 "Настройки" https://example.com/settings',
      'Effects:',
      '- A dialog "Чужое окно" [ref=e1] appeared.',
      'Result:',
      'Error (stale_ref): element is gone.',
      '[since=x]'
    ].join('\n');
    const failed = resolveCard(browserCall('mcp__agent-f__click', { selector: '#save' }, failedOutput, { result: { summary: 'error' } }), NOW)!;
    expect(failed.line).toBe('Не нажала «#save»');
    expect(failed.line).not.toContain('→');
    expect(failed.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    const failedCard = render(browserCall('mcp__agent-f__click', { selector: '#save' }, failedOutput, { result: { summary: 'error' } }), { open: true });
    expect(failedCard.target.textContent).not.toContain('Чужое окно');
    expect(failedCard.target.querySelector('[data-role="browser-error"]')?.textContent).toContain('element is gone.');

    const interruptedCall = browserCall('mcp__agent-f__click', { selector: '#save' }, null, {
      block: { state: 'incomplete' },
      facts: { root: false }
    });
    const interrupted = resolveCard(interruptedCall, NOW)!;
    expect(interrupted.line).toBe('Нажатие «#save»');
    expect(interrupted.word).toMatchObject({ word: 'прервано', tone: 'warning' });
    expect(render(interruptedCall, { open: true }).target.querySelector('[data-role="card-state"]')?.textContent).toBe('прервано');
  });

  it('keeps_page_title_domain_and_browser_identity_in_navigation_details', () => {
    const call = browserCall('mcp__agent-f-blue7__navigate', { action: 'reload' }, CLICK_WITH_CHANGES, { facts: { root: false } });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('agent-f-blue7 · Обновление страницы · Настройки · example.com');
    const { target } = render(call, { open: true });
    expect(target.querySelector('[data-role="browser-identity"]')?.textContent).toContain('agent-f-blue7');
    expect(target.querySelector('[data-role="browser-tab"]')?.textContent).toContain('Настройки');
    expect(target.querySelector('[data-role="browser-tab"]')?.textContent).toContain('example.com');
  });

  it('strips_userinfo_query_and_hash_from_page_data_and_links_but_keeps_safe_links', () => {
    const secretUrl = 'https://owner:SENTINEL_USERINFO@example.com/report?token=SENTINEL_QUERY#SENTINEL_HASH';
    const output = [
      `[demo] tab 2 "Report" ${secretUrl}`,
      'Result:',
      'Done.',
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__open_tab', { url: secretUrl }, output);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Открыла: Report · example.com');
    expect(resolved.link).toEqual({ text: 'Report', href: 'https://example.com/report', external: true });
    expect((resolved.data as BrowserData).url).toBe('https://example.com/report');
    const { target } = render(call, { open: true });
    assertNoSentinel(target, 'SENTINEL_USERINFO');
    assertNoSentinel(target, 'SENTINEL_QUERY');
    assertNoSentinel(target, 'SENTINEL_HASH');
    const link = target.querySelector<HTMLAnchorElement>('a[href="https://example.com/report"]');
    expect(link).not.toBeNull();
    expect(link?.getAttribute('rel')).toContain('noopener');

    const consoleOutput = [
      '[demo] tab 3 "Example Console" https://example.com/console/go',
      'Result:',
      'Opened tab.',
      '[since=x]'
    ].join('\n');
    const normal = resolveCard(browserCall('mcp__agent-f__open_tab', { url: 'https://example.com/console/go' }, consoleOutput), NOW)!;
    expect(normal.line).toBe('Открыла: Example Console · example.com');
    expect(normal.link).toEqual({ text: 'Example Console', href: 'https://example.com/console/go', external: true });

    const redirected = resolveCard(browserCall('mcp__agent-f__open_tab', { url: 'https://example.com/old' }, consoleOutput), NOW)!;
    expect(redirected.line).toBe('Открыла: Example Console · example.com');
    expect(redirected.link).toEqual({ text: 'Example Console', href: 'https://example.com/console/go', external: true });
    expect((redirected.data as BrowserData).url).toBe('https://example.com/console/go');

    const unsafe = resolveCard(browserCall('mcp__agent-f__open_tab', { url: 'javascript:SENTINEL_SCHEME' }, 'Result:\nDone.\n[since=x]'), NOW)!;
    expect(unsafe.link).toBeNull();
    expect((unsafe.data as BrowserData).url).toBe('');
    assertNoSentinel(render(browserCall('mcp__agent-f__open_tab', { url: 'javascript:SENTINEL_SCHEME' }, 'Result:\nDone.\n[since=x]'), { open: true }).target, 'SENTINEL_SCHEME');
  });

  it('renders_page_content_literally_and_does_not_read_article_lines_as_envelope_events', () => {
    const article = [
      '[demo] tab 5 "Docs" https://example.com/docs?token=SENTINEL_ARTICLE#part',
      'Changes since your last call:',
      '- Another Agent F call navigated tab 5 to https://example.com/other.',
      'Result:',
      'Title: Docs',
      'Main article content:',
      '<<<page-content',
      'Effects:',
      '- A dialog "Article text" [ref=e1] appeared.',
      'Changes since your last call:',
      '- Article line that is not a change.',
      'Result:',
      'Clicked button "Not an action" [ref=e2].',
      'Error (stale_ref): article text not an error.',
      'page-content>>>',
      '[since=x]'
    ].join('\n');
    const parsed = parseAgentResult(article);
    expect(parsed.effects).toEqual([]);
    expect(parsed.changes).toEqual(['Another Agent F call navigated tab 5 to https://example.com/other.']);
    expect(parsed.result).toContain('Effects:\n- A dialog "Article text"');
    expect(parsed.result).toContain('Changes since your last call:');
    expect(parsed.result).toContain('Clicked button "Not an action"');
    expect(parsed.result).toContain('Error (stale_ref): article text not an error.');
    expect(parsed.result).not.toContain('page-content');

    const call = browserCall('mcp__agent-f__read_page', { tab: '5' }, article);
    const resolved = resolveCard(call, NOW)!;
    const data = resolved.data as BrowserData;
    expect(data.effects).toEqual([]);
    expect(data.error).toBe('');
    expect(resolved.line).toBe('Страница «Docs» · example.com');
    const { target } = render(call, { open: true });
    expect(target.querySelector('[data-role="card-state"]')?.textContent ?? '').toBe('');
    expect(target.querySelector('[data-role="browser-result"]')?.textContent).toContain('Clicked button "Not an action"');
    expect(target.querySelector('[data-role="browser-result"]')?.textContent).toContain('Error (stale_ref): article text not an error.');
    assertNoSentinel(target, 'SENTINEL_ARTICLE');
  });

  it('unwraps_truncated_json_and_keeps_unknown_text_readable', () => {
    const truncated = '{"result":"[demo] tab 5 \\"Docs\\" https://example.com/docs\\nResult:\\nClicked button \\"Save\\"';
    const parsed = parseAgentResult(truncated);
    expect(parsed.tab).toEqual({ number: '5', title: 'Docs', url: 'https://example.com/docs' });
    expect(parsed.result).toContain('Clicked button "Save"');
    expect(parsed.result).not.toContain('{"result"');
    expect(parseAgentResult('plain unrecognized text').result).toBe('plain unrecognized text');

    const partialWrapper = '{"result":"[demo] tab 5 \\"Docs\\" https://example.com/docs\\nEffects:\\n- A dialog \\"Ghost\\" [ref=e1] appeared.\\nResult:\\nClicked button \\"Save\\"';
    const partialCall = browserCall('mcp__agent-f__click', { selector: '#save' }, partialWrapper);
    const partialCard = resolveCard(partialCall, NOW)!;
    expect(partialCard.line).not.toContain('→');
    expect(partialCard.line).not.toContain('Ghost');
    const opened = render(partialCall, { open: true });
    expect(opened.target.textContent).not.toContain('Ghost');
    expect(opened.target.textContent).not.toContain('появилось окно');
  });

  it('renders_title_and_result_as_plain_text', () => {
    const output = [
      '[demo] tab 5 "<b id=injected>Docs</b>" https://example.com/docs',
      'Result:',
      '<script>window.__probe = 1</script>',
      '<img id=probe src=x>',
      '[since=x]'
    ].join('\n');
    const { target } = render(browserCall('mcp__agent-f__open_tab', { url: 'https://example.com/docs' }, output), { open: true });
    expect(target.querySelector('#injected, script, img#probe')).toBeNull();
    expect(target.textContent).toContain('<b id=injected>Docs</b>');
    expect(target.textContent).toContain('<script>window.__probe = 1</script>');
    expect(target.textContent).toContain('<img id=probe src=x>');
  });
});

describe('browser reads with compact visual summaries', () => {
  const FIND = [
    '[demo] tab 7 "Handbook" https://example.com/handbook?token=SENTINEL_FIND#part',
    'Result:',
    'Found 9 matches for "needle" (showing 6):',
    '- "needle first" [ref=e11]',
    '- "needle second"',
    '- "needle third"',
    '- "needle fourth"',
    '- "needle fifth"',
    '- "needle sixth"',
    'Showing 6 of 9 matches.',
    '[since=x]'
  ].join('\n');

  it('shows_bounded_find_matches_with_true_total_partial_evidence_and_expansion', () => {
    const call = browserCall('mcp__agent-f__find', { query: 'needle' }, FIND);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toContain('Поиск «needle»');
    expect(resolved.line).toContain('9 совпадений');
    expect(resolved.line).toContain('показано 6');

    const { target } = render(call, { open: true });
    const list = target.querySelector<HTMLElement>('[data-role="browser-find-list"]');
    expect(list).not.toBeNull();
    expect(target.querySelector('[data-role="browser-find-partial"]')?.textContent).toContain('6');
    expect(target.querySelector('[data-role="browser-find-partial"]')?.textContent).toContain('9');
    expect(list!.querySelectorAll('li')).toHaveLength(4);
    expect(list!.textContent).toContain('needle first');
    expect(list!.textContent).not.toContain('[ref=e11]');
    const more = [...target.querySelectorAll<HTMLButtonElement>('button')].find((button) => /Показать ещё/.test(button.textContent ?? ''));
    expect(more).toBeDefined();
    expect(more!.textContent).toContain('2');
    more!.click();
    flushSync();
    expect(list!.querySelectorAll('li')).toHaveLength(6);
    expect([...list!.querySelectorAll('li')].map((item) => item.textContent?.trim())).toEqual([
      'needle first',
      'needle second',
      'needle third',
      'needle fourth',
      'needle fifth',
      'needle sixth'
    ]);
  });

  it('counts_only_observed_find_matches_when_the_reply_has_no_total_and_unwraps_json', () => {
    const output = JSON.stringify({
      result: [
        '[demo] tab 8 "Search" https://example.com/search',
        'Result:',
        'Found matches for "alpha":',
        '- first alpha line',
        '- second alpha line',
        '[since=x]'
      ].join('\n')
    });
    const call = browserCall('mcp__agent-f__find_in_page', { text: 'alpha' }, output);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toContain('2 совпадения');
    const { target } = render(call, { open: true });
    expect(target.querySelector('[data-role="browser-find-list"]')?.querySelectorAll('li')).toHaveLength(2);
    expect(target.querySelector('[data-role="browser-find-partial"]')).toBeNull();
  });

  it('shows_unknown_find_text_without_inventing_a_match_count', () => {
    const call = browserCall('mcp__agent-f__find', { query: 'needle' }, 'Result:\nNo search performed.\n[since=x]');
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).not.toMatch(/\d+\s+совпад/);
    const { target } = render(call, { open: true });
    expect(target.querySelector('[data-role="browser-result"]')?.textContent).toContain('No search performed.');
    expect(target.querySelector('[data-role="browser-find-list"]')).toBeNull();
  });

  it('shows_bounded_tabs_with_titles_domains_current_mark_and_safe_urls', () => {
    const tabs = [
      '[demo] tab 7 "Handbook" https://example.com/handbook',
      'Result:',
      'Tabs:',
      '- tab 7 "Handbook" https://owner:SENTINEL_USER@example.com/handbook?token=SENTINEL_TAB#SENTINEL_HASH (current)',
      '- tab 8 "Поиск" https://docs.example.net/search?q=SENTINEL_SEARCH',
      '- tab 9 "Почта" https://mail.example.org/inbox',
      '- tab 10 "Карта" https://maps.example.org/place',
      '- tab 11 "Видео" https://video.example.org/watch',
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__list_tabs', {}, tabs);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toContain('Вкладки браузера');
    expect(resolved.line).toContain('5 вкладок');
    const { target } = render(call, { open: true });
    const list = target.querySelector<HTMLElement>('[data-role="browser-tabs"]');
    expect(list).not.toBeNull();
    expect(list!.querySelectorAll('li')).toHaveLength(4);
    expect(list!.textContent).toContain('Handbook');
    expect(list!.textContent).toContain('example.com');
    expect(list!.textContent).toContain('текущая');
    for (const sentinel of ['SENTINEL_USER', 'SENTINEL_TAB', 'SENTINEL_HASH', 'SENTINEL_SEARCH']) assertNoSentinel(target, sentinel);
    const more = [...target.querySelectorAll<HTMLButtonElement>('button')].find((button) => /Показать ещё/.test(button.textContent ?? ''));
    expect(more).toBeDefined();
    expect(more!.textContent).toContain('1');
    more!.click();
    flushSync();
    expect(list!.querySelectorAll('li')).toHaveLength(5);
    expect(list!.textContent).toContain('Видео');
    for (const anchor of list!.querySelectorAll('a[href]')) {
      expect(anchor.getAttribute('href')).not.toMatch(/token=|SENTINEL|#|owner:/);
    }
  });

  it('summarizes_recognized_console_entries_with_counts_and_tones_only', () => {
    const output = [
      '[demo] tab 7 "Handbook" https://example.com/handbook',
      'Result:',
      'Console messages:',
      '- error: Failed to load /api/profile?token=SENTINEL_CONSOLE',
      '- warning: Deprecated API called with SENTINEL_WARN',
      '- log: Ready',
      '- info: Loaded',
      '- debug: trace SENTINEL_DEBUG',
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__get_console', {}, output);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toContain('1 ошибка');
    expect(resolved.line).toContain('1 предупреждение');
    expect(resolved.line).toContain('3 сообщения');
    const { target } = render(call, { open: true });
    const summary = target.querySelector<HTMLElement>('[data-role="browser-console"]');
    expect(summary).not.toBeNull();
    expect(summary!.querySelector('[data-tone="danger"]')).not.toBeNull();
    expect(summary!.querySelector('[data-tone="warning"]')).not.toBeNull();
    expect(summary!.querySelector('[data-tone="muted"]')).not.toBeNull();
    expect(summary!.textContent).toMatch(/Ошибки\s*1/);
    expect(summary!.textContent).toMatch(/Предупреждения\s*1/);
    expect(summary!.textContent).toMatch(/Сообщения\s*3/);
    for (const sentinel of ['SENTINEL_CONSOLE', 'SENTINEL_WARN', 'SENTINEL_DEBUG']) assertNoSentinel(target, sentinel);
    expect(summary!.textContent).not.toContain('Failed to load');
  });

  it('summarizes_network_statuses_without_headers_payloads_or_url_details', () => {
    const output = [
      '[demo] tab 7 "Handbook" https://example.com/handbook',
      'Result:',
      'Network requests:',
      '- GET https://example.com/api/profile?token=SENTINEL_NET 200',
      '- GET https://example.com/old 302',
      '- GET https://example.com/missing 404',
      '- POST https://example.com/save 500',
      '- GET https://example.org/blocked blocked',
      'Cookie: session=SENTINEL_COOKIE',
      'Request body: {"token":"SENTINEL_BODY"}',
      'Response body: {"secret":"SENTINEL_PAYLOAD"}',
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__get_network', {}, output);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toContain('5 запросов');
    const { target } = render(call, { open: true });
    const summary = target.querySelector<HTMLElement>('[data-role="browser-network"]');
    expect(summary).not.toBeNull();
    for (const tone of ['success', 'blue', 'warning', 'danger', 'muted']) {
      expect(summary!.querySelector(`[data-tone="${tone}"]`), tone).not.toBeNull();
    }
    expect(summary!.textContent).toMatch(/Успешные\s*1/);
    expect(summary!.textContent).toMatch(/Перенаправления\s*1/);
    expect(summary!.textContent).toMatch(/Ошибки клиента\s*1/);
    expect(summary!.textContent).toMatch(/Ошибки сервера\s*1/);
    expect(summary!.textContent).toMatch(/Не выполнены\s*1/);
    for (const sentinel of ['SENTINEL_NET', 'SENTINEL_COOKIE', 'SENTINEL_BODY', 'SENTINEL_PAYLOAD']) assertNoSentinel(target, sentinel);
    expect(target.textContent).not.toContain('Cookie:');
    expect(target.textContent).not.toContain('Request body');
    expect(target.textContent).not.toContain('Response body');
  });

  it('falls_back_to_cleaned_unknown_text_without_inventing_network_or_console_numbers', () => {
    for (const op of ['get_console', 'get_network']) {
      const call = browserCall(`mcp__agent-f__${op}`, {}, 'Result:\nCapture is unavailable.\n[since=x]');
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line).not.toMatch(/\d+\s+(?:запрос|ошиб|сообщ|предупр)/);
      const { target } = render(call, { open: true });
      expect(target.querySelector('[data-role="browser-result"]')?.textContent).toContain('Capture is unavailable.');
      expect(target.querySelector('[data-role="browser-console"], [data-role="browser-network"]')).toBeNull();
    }
  });

  it('does_not_reveal_raw_sensitive_headers_or_payloads_in_unknown_console_or_network_fallback', () => {
    const cases = [
      {
        op: 'get_console',
        safe: 'Console capture unavailable.',
        sentinels: ['SENTINEL_CONSOLE_COOKIE', 'SENTINEL_CONSOLE_PAYLOAD'],
        output: [
          'Result:',
          'Console capture unavailable.',
          'Cookie: session=SENTINEL_CONSOLE_COOKIE',
          'Payload: SENTINEL_CONSOLE_PAYLOAD',
          '[since=x]'
        ].join('\n')
      },
      {
        op: 'get_network',
        safe: 'Network capture unavailable.',
        sentinels: ['SENTINEL_NET_COOKIE', 'SENTINEL_AUTH', 'SENTINEL_NET_BODY'],
        output: [
          'Result:',
          'Network capture unavailable.',
          'Cookie: session=SENTINEL_NET_COOKIE',
          'Authorization: Bearer SENTINEL_AUTH',
          'Request body: {"token":"SENTINEL_NET_BODY"}',
          '[since=x]'
        ].join('\n')
      }
    ];
    for (const item of cases) {
      const call = browserCall(`mcp__agent-f__${item.op}`, {}, item.output);
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line).not.toMatch(/\d+\s+(?:запрос|ошиб|сообщ|предупр)/);
      const data = resolved.data as BrowserData;
      expect(data.result).toContain(item.safe);
      for (const sentinel of item.sentinels) {
        expect(data.result).not.toContain(sentinel);
        expect(data.changes.join(' ')).not.toContain(sentinel);
      }
      const { target } = render(call, { open: true });
      expect(target.querySelector('[data-role="browser-result"]')?.textContent).toContain(item.safe);
      expect(target.querySelector('[data-role="browser-console"], [data-role="browser-network"]')).toBeNull();
      for (const sentinel of item.sentinels) assertNoSentinel(target, sentinel);
      expect(target.textContent).not.toContain('Cookie:');
      expect(target.textContent).not.toContain('Authorization:');
      expect(target.textContent).not.toContain('Request body');
      expect(target.textContent).not.toContain('Payload:');
    }
  });

  it('does_not_infer_console_or_network_summaries_from_incomplete_envelopes', () => {
    for (const op of ['get_console', 'get_network']) {
      const inner =
        op === 'get_console'
          ? 'Console messages:\\n- error: SENTINEL_PARTIAL_CONSOLE'
          : 'Network requests:\\n- GET https://example.com/x 500 SENTINEL_PARTIAL_NET';
      const partialWrapper = `{"result":"[demo] tab 1 \\"Docs\\" https://example.com/docs\\nResult:\\n${inner}`;
      const call = browserCall(`mcp__agent-f__${op}`, {}, partialWrapper);
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line).toBe('Ответ браузера оборван');
      const { target } = render(call, { open: true });
      expect(target.querySelector('[data-role="browser-console"], [data-role="browser-network"]')).toBeNull();
      expect(target.textContent).not.toContain('Ошибки');
      expect(target.textContent).not.toContain('Ошибки сервера');
    }
  });
});

describe('browser wait_for status and deterministic timestamps', () => {
  function waitCall(opts: {
    output?: string | null;
    block?: Partial<BlockModel>;
    result?: Partial<BlockModel>;
    facts?: CallFacts;
  } = {}): CardCall {
    return browserCall('mcp__agent-f__wait_for', { text: 'Готово', timeout: 10 }, opts.output ?? null, {
      block: { createdAt: START, startedAt: START, finishedAt: START, ...opts.block },
      result: { createdAt: START + 7000, finishedAt: START + 7000, ...opts.result },
      facts: opts.facts
    });
  }

  it('shows_the_condition_and_live_elapsed_from_env_now_then_freezes_on_terminal', () => {
    const running = waitCall({ block: { state: 'final', finishedAt: START }, facts: { working: true } });
    expect(resolveCard(running, START + 2000)!.line).toBe('Ждёт появления текста «Готово» · 2 с');
    expect(resolveCard(running, START + 5000)!.line).toBe('Ждёт появления текста «Готово» · 5 с');
    expect(resolveCard(running, START + 5000)!.word).toMatchObject({ word: 'идёт', tone: 'accent', live: true });

    const met = waitCall({
      output: 'Result:\nCondition met: text "Готово" is visible.\n[since=x]',
      result: { createdAt: START + 7000, finishedAt: START + 7000 }
    });
    const late = resolveCard(met, START + 60_000)!;
    expect(late.line).toBe('Условие выполнено: текст «Готово» · 7 с');
    expect(late.word).toEqual({ word: 'выполнено', tone: 'success' });
    expect(resolveCard(met, START + 120_000)!.line).toBe(late.line);
  });

  it('distinguishes_timeout_interruption_and_a_finalized_history_call', () => {
    const timeout = waitCall({
      output: 'Result:\nTimed out waiting for text "Готово" after 10.0s.\n[since=x]',
      result: { createdAt: START + 6000, finishedAt: START + 6000 }
    });
    const timed = resolveCard(timeout, START + 60_000)!;
    expect(timed.line).toContain('Таймаут');
    expect(timed.line).toContain('«Готово»');
    expect(timed.line).toContain('6 с');
    expect(timed.line).not.toContain('10 с');
    expect(timed.word).toEqual({ word: 'таймаут', tone: 'warning' });

    const interrupted = waitCall({
      block: { state: 'incomplete', finishedAt: START + 2000 },
      facts: { root: false }
    });
    const cut = resolveCard(interrupted, START + 60_000)!;
    expect(cut.line).toBe('Ожидание прервано: текст «Готово»');
    expect(cut.word).toEqual({ word: 'прервано', tone: 'warning' });

    const finalized = waitCall({
      block: { state: 'final', finishedAt: START + 3000 },
      facts: { working: true }
    });
    const history = resolveCard(finalized, START + 60_000)!;
    expect(history.line).toBe('Ожидание завершено: текст «Готово» · 3 с');
    expect(history.line).not.toContain('Ждёт');
    expect(history.word).toBeNull();

    const withheld = waitCall({
      output: 'Result:\nCondition met: text "Готово" is visible.\n[since=x]',
      block: { approvedBy: 'cli_policy', state: 'final', finishedAt: START + 5000 },
      result: { createdAt: START + 5000, finishedAt: START + 5000 }
    });
    const withheldLine = resolveCard(withheld, START + 60_000)!.line;
    expect(withheldLine).toContain('Условие выполнено');
    expect(withheldLine).toContain('«Готово»');
    expect(withheldLine).not.toMatch(/\d+\s*с\b/);
  });

  it('requires_anchored_wait_evidence_and_ignores_quoted_page_words_and_generic_ok', () => {
    const at = { createdAt: START + 4000, finishedAt: START + 4000 };
    const quotedTimeout = resolveCard(
      waitCall({ output: 'Result:\nCondition met: text "timeout" is visible.\n[since=x]', result: at }),
      START + 60_000
    )!;
    expect(quotedTimeout.line).toContain('Условие выполнено');
    expect(quotedTimeout.line).not.toContain('Таймаут');
    expect(quotedTimeout.word).toEqual({ word: 'выполнено', tone: 'success' });

    const genericOk = resolveCard(waitCall({ output: 'Result:\nOK\n[since=x]', result: at }), START + 60_000)!;
    expect(genericOk.line).not.toContain('Условие выполнено');
    expect(genericOk.word?.word).not.toBe('выполнено');

    const quotedMet = resolveCard(
      waitCall({ output: 'Result:\nText "condition met" appeared on page.\n[since=x]', result: at }),
      START + 60_000
    )!;
    expect(quotedMet.line).not.toContain('Условие выполнено');
    expect(quotedMet.word?.word).not.toBe('выполнено');

    const unrelatedTimeout = resolveCard(
      waitCall({ output: 'Result:\nCould not save: timeout parameter rejected.\n[since=x]', result: at }),
      START + 60_000
    )!;
    expect(unrelatedTimeout.line).not.toContain('Таймаут');
    expect(unrelatedTimeout.word?.word).not.toBe('таймаут');
  });

  it('keeps_explicit_timeout_code_and_genuine_timeout_response_distinct_from_malformed_wrappers', () => {
    const at = { createdAt: START + 4000, finishedAt: START + 4000 };
    const codeTimeout = resolveCard(
      waitCall({ output: 'Result:\nError (timeout): condition was not met.\n[since=x]', result: { ...at, summary: 'error' } }),
      START + 60_000
    )!;
    expect(codeTimeout.word?.word).toBe('таймаут');

    const truncated = '{"result":"[demo] tab 2 \\"Docs\\" https://example.com/docs\\nResult:\\nCondition met: text \\"Готово\\" is visible.';
    const partial = resolveCard(waitCall({ output: truncated, result: at }), START + 60_000)!;
    expect(partial.line).not.toContain('Условие выполнено');
    expect(partial.line).not.toContain('Таймаут');
    expect(partial.word?.word).not.toBe('выполнено');

    const malformedWrappedOk = resolveCard(
      waitCall({ output: '{"result":"Result:\\nOK\\n[since=x]"}', result: at }),
      START + 60_000
    )!;
    expect(malformedWrappedOk.line).not.toContain('Условие выполнено');
    expect(malformedWrappedOk.word?.word).not.toBe('выполнено');
  });
});

describe('browser input privacy and visual list rendering', () => {
  it('masks_password_typing_and_echoes_in_open_closed_details_effects_and_accessibility', () => {
    const password = 'S3ntinel-Pass-948271';
    const output = [
      `[demo] tab 12 "Settings ${password}" https://example.com/settings?secret=${password}`,
      'Effects:',
      `- Field "Пароль" got value "${password}".`,
      'Changes since your last call:',
      `- Another Agent F call typed ${password} into Search.`,
      'Result:',
      `Typed into textbox "Пароль" [ref=e483]. Its value is now "${password}".`,
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__type', { selector: 'input#pass', text: password }, output);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Ввела в «Пароль»');
    expect(resolved.line).not.toContain(password);
    expect(resolved.line).not.toContain('23');
    expect(resolved.line).not.toContain('символ');
    const data = resolved.data as BrowserData;
    expect(data.typed).toBe('');
    expect(data.result).not.toContain(password);
    expect(data.error).not.toContain(password);
    expect(data.effects.join(' ')).not.toContain(password);
    expect(data.changes.join(' ')).not.toContain(password);
    expect(data.title).not.toContain(password);
    expect(data.url).not.toContain(password);

    for (const open of [false, true]) {
      const { target } = render(call, { open });
      assertNoSentinel(target, password);
    }
    expect(call.block.text).toContain(password);
    expect(call.result?.text).toContain(password);

    const selectorSecret = 'SENTINEL_SELECTOR_VALUE';
    const selectorCall = browserCall(
      'mcp__agent-f__type',
      { selector: `input[value="${selectorSecret}"]`, text: selectorSecret },
      '[demo] tab 1 "Search" https://example.com/search\nResult:\nTyped into textbox.\n[since=x]'
    );
    const selectorCard = resolveCard(selectorCall, NOW)!;
    expect(selectorCard.line).toMatch(/^Ввела в /);
    expect(selectorCard.line).not.toContain(selectorSecret);
    for (const open of [false, true]) assertNoSentinel(render(selectorCall, { open }).target, selectorSecret);
  });

  it('masks_unknown_fields_otp_and_echoed_error_values_while_naming_the_field', () => {
    const searchText = 'SENTINEL_SEARCH_INPUT';
    const search = resolveCard(
      browserCall(
        'mcp__agent-f__type',
        { selector: 'input#q', text: searchText },
        `[demo] tab 1 "Search" https://example.com/search\nResult:\nTyped into textbox "Search" [ref=e1]. Its value is now "${searchText}".\n[since=x]`
      ),
      NOW
    )!;
    expect(search.line).toBe('Ввела в «Search»');
    expect(search.line).not.toContain(searchText);
    expect((search.data as BrowserData).typed).toBe('');
    const searchCard = render(browserCall(
      'mcp__agent-f__type',
      { selector: 'input#q', text: searchText },
      `[demo] tab 1 "Search" https://example.com/search\nResult:\nTyped into textbox "Search" [ref=e1]. Its value is now "${searchText}".\n[since=x]`
    ), { open: true });
    assertNoSentinel(searchCard.target, searchText);

    const otp = '654321';
    const otpOutput = [
      '[demo] tab 1 "Проверка" https://example.com/verify',
      'Effects:',
      `- Field "Код подтверждения" contains ${otp}.`,
      'Result:',
      `Error (invalid): Cannot type into textbox "Код подтверждения" because "${otp}" is not allowed.`,
      '[since=x]'
    ].join('\n');
    const otpCall = browserCall('mcp__agent-f__type', { selector: 'input#otp', text: otp }, otpOutput, { result: { summary: 'error' } });
    const failed = resolveCard(otpCall, NOW)!;
    expect(failed.line).toBe('Не ввела в «Код подтверждения»');
    expect(failed.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    const otpData = failed.data as BrowserData;
    expect(otpData.result).not.toContain(otp);
    expect(otpData.error).not.toContain(otp);
    expect(otpData.error).toContain('not allowed');
    expect(otpData.effects.join(' ')).not.toContain(otp);
    for (const open of [false, true]) assertNoSentinel(render(otpCall, { open }).target, otp);

    const numericCode = resolveCard(
      browserCall(
        'mcp__agent-f__type',
        { selector: 'input', text: '123456' },
        [
          '[demo] tab 1 "Проверка" https://example.com/verify',
          'Result:',
          'Typed into spinbutton "Код подтверждения" [ref=e9]. Its value is now "123456".',
          '[since=x]'
        ].join('\n')
      ),
      NOW
    )!;
    expect(numericCode.line).toBe('Ввела в «Код подтверждения»');
    expect(numericCode.line).not.toContain('123456');
    assertNoSentinel(render(browserCall(
      'mcp__agent-f__type',
      { selector: 'input', text: '123456' },
      [
        '[demo] tab 1 "Проверка" https://example.com/verify',
        'Result:',
        'Typed into spinbutton "Код подтверждения" [ref=e9]. Its value is now "123456".',
        '[since=x]'
      ].join('\n')
    ), { open: true }).target, '123456');
  });

  it('keeps_the_evidenced_day_of_month_spinbutton_value', () => {
    const call = browserCall(
      'mcp__agent-f__type',
      { selector: 'input', text: '30' },
      [
        '[demo] tab 12 "Settings" https://example.com/settings',
        'Result:',
        'Typed into spinbutton "Claude Max: день месяца" [ref=e483]. Its value is now "30".',
        '[since=x]'
      ].join('\n')
    );
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Ввела в «Claude Max: день месяца»: 30');
    expect((resolved.data as BrowserData).typed).toBe('30');
  });

  it('fails_closed_for_missing_empty_and_incomplete_type_input_including_echoes_and_lengths', () => {
    const echo = 'SENTINEL_MISSING_VALUE';
    const lengthPattern = new RegExp(`\\b${echo.length}\\b|length|длин|символ`, 'i');
    const output = [
      `[demo] tab 12 "Password" https://example.com/settings?show=${echo}`,
      'Effects:',
      `- Field "Password" got value "${echo}" (length ${echo.length}).`,
      'Changes since your last call:',
      `- Another Agent F call typed ${echo} (length ${echo.length}) into Search.`,
      'Result:',
      `Typed into textbox "Password" [ref=e1]. Its value is now "${echo}" (length ${echo.length}).`,
      '[since=x]'
    ].join('\n');
    const inputs: unknown[] = [{}, { selector: 'input#pass' }, { selector: 'input#pass', text: '' }, '{"selector":"input#pass"'];
    for (const input of inputs) {
      const call = browserCall('mcp__agent-f__type', input, output);
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line).toBe('Ввела в «Password»');
      expect(resolved.line).not.toMatch(lengthPattern);
      const data = resolved.data as BrowserData;
      expect(data.typed).toBe('');
      for (const value of [data.result, data.error, data.effects.join(' '), data.changes.join(' '), data.title, data.url, data.name]) {
        expect(value, JSON.stringify(input)).not.toContain(echo);
      }
      for (const value of [data.result, data.error, data.effects.join(' '), data.changes.join(' ')].filter(Boolean)) {
        expect(value, JSON.stringify(input)).not.toMatch(lengthPattern);
      }
      for (const open of [false, true]) {
        const { target } = render(call, { open });
        assertNoSentinel(target, echo);
        assertDomNoMatch(target, lengthPattern);
      }
    }

    const errorEcho = 'SENTINEL_MISSING_ERROR';
    const errorOutput = [
      '[demo] tab 1 "Проверка" https://example.com/verify',
      'Effects:',
      `- Field "Код подтверждения" contains "${errorEcho}" (length ${errorEcho.length}).`,
      'Result:',
      `Error (invalid): Could not type into textbox "Код подтверждения" value "${errorEcho}" (length ${errorEcho.length}).`,
      '[since=x]'
    ].join('\n');
    for (const input of [{}, { selector: 'input#otp', text: '' }, '{"selector":"input#otp"']) {
      const call = browserCall('mcp__agent-f__type', input, errorOutput, { result: { summary: 'error' } });
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line).toBe('Не ввела в «Код подтверждения»');
      expect(resolved.line).not.toMatch(lengthPattern);
      const data = resolved.data as BrowserData;
      expect(data.error).not.toContain(errorEcho);
      expect(data.error).not.toMatch(lengthPattern);
      expect(data.result).not.toContain(errorEcho);
      expect(data.effects.join(' ')).not.toContain(errorEcho);
      for (const open of [false, true]) {
        const { target } = render(call, { open });
        assertNoSentinel(target, errorEcho);
        assertDomNoMatch(target, lengthPattern);
      }
    }

    const noInputBenign = browserCall(
      'mcp__agent-f__type',
      {},
      '[demo] tab 12 "Settings" https://example.com/settings\nResult:\nTyped into spinbutton "Claude Max: день месяца" [ref=e1]. Its value is now "30".\n[since=x]'
    );
    const noInputResolved = resolveCard(noInputBenign, NOW)!;
    expect(noInputResolved.line).toBe('Ввела в «Claude Max: день месяца»');
    expect((noInputResolved.data as BrowserData).result).not.toMatch(/\b30\b/);
    assertDomNoMatch(render(noInputBenign, { open: true }).target, /\b30\b/);
  });

  it('redacts_oversized_and_escaped_typed_values_before_shortening_and_url_normalization', () => {
    const longSecret = `SENTINEL_LONG_${'a'.repeat(140)}_END`;
    const longOutput = [
      `[demo] tab 12 "Settings" https://example.com/settings?secret=${longSecret}`,
      'Effects:',
      `- Field "Пароль" got value "${longSecret}".`,
      'Result:',
      `Typed into textbox "Пароль" [ref=e1]. Its value is now "${longSecret}".`,
      '[since=x]'
    ].join('\n');
    const longCall = browserCall('mcp__agent-f__type', { selector: 'input#pass', text: longSecret }, longOutput);
    const longResolved = resolveCard(longCall, NOW)!;
    expect(longResolved.line).toBe('Ввела в «Пароль»');
    expect((longResolved.data as BrowserData).result).not.toContain('SENTINEL_LONG_');
    expect((longResolved.data as BrowserData).effects.join(' ')).not.toContain('SENTINEL_LONG_');
    expect((longResolved.data as BrowserData).effects.join(' ')).not.toContain('a'.repeat(20));
    for (const open of [false, true]) {
      const { target } = render(longCall, { open });
      assertNoSentinel(target, 'SENTINEL_LONG_');
      for (const value of domStrings(target)) expect(value).not.toContain('a'.repeat(30));
    }

    const escapedSecret = 'SENTINEL ESCAPED/VALUE';
    const encoded = 'SENTINEL%20ESCAPED%2FVALUE';
    const escapedOutput = [
      `[demo] tab 12 "Settings ${encoded}" https://example.com/search/${encoded}?token=SENTINEL_QUERY`,
      'Effects:',
      `- Field "Пароль" got value "${encoded}".`,
      'Changes since your last call:',
      `- Another Agent F call typed ${encoded} into Search.`,
      'Result:',
      `Typed into textbox "Пароль" [ref=e1]. Its value is now "${encoded}".`,
      '[since=x]'
    ].join('\n');
    const escapedCall = browserCall('mcp__agent-f__type', { selector: 'input#pass', text: escapedSecret }, escapedOutput);
    const escapedResolved = resolveCard(escapedCall, NOW)!;
    expect(escapedResolved.line).toBe('Ввела в «Пароль»');
    const escapedData = escapedResolved.data as BrowserData;
    for (const value of [escapedData.result, escapedData.effects.join(' '), escapedData.changes.join(' '), escapedData.title, escapedData.url, escapedData.name]) {
      expect(value).not.toContain('SENTINEL');
      expect(value).not.toContain('ESCAPED');
    }
    for (const open of [false, true]) {
      const { target } = render(escapedCall, { open });
      assertNoSentinel(target, 'SENTINEL');
      assertNoSentinel(target, 'ESCAPED');
    }
  });

  it('drops_unknown_raw_type_replies_and_lengths_instead_of_falling_back_to_them', () => {
    const rawSecret = 'SENTINEL_RAW_123';
    const rawOutput = [
      '[demo] tab 12 "Settings" https://example.com/settings',
      'Result:',
      `Unexpected reply (length ${rawSecret.length}): ${rawSecret}`,
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__type', { selector: 'input#q', text: rawSecret }, rawOutput);
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Ввела в «input#q»');
    const data = resolved.data as BrowserData;
    expect(data.result).not.toContain(rawSecret);
    expect(data.result).not.toContain('Unexpected reply');
    expect(data.result).not.toMatch(/\b16\b|length|длин|символ/i);
    for (const open of [false, true]) {
      const { target } = render(call, { open });
      assertNoSentinel(target, rawSecret);
      assertDomNoMatch(target, /\b16\b|length|длин|символ/i);
      expect(target.textContent).not.toContain('Unexpected reply');
    }
  });

  it('frames_screenshot_media_as_a_quiet_browser_preview_without_address_bar_or_base64', () => {
    const shots = [
      { media_id: 'shot-1', mime: 'image/png', width: 320, height: 180, ready: true },
      { media_id: 'shot-2', mime: 'image/png', width: 320, height: 180, ready: false },
      { media_id: 'shot-3', mime: 'image/png', width: 320, height: 180, ready: false, failed: true },
      { media_id: 'shot-4', mime: 'image/png', width: 320, height: 180, ready: true }
    ];
    const output = [
      '[demo] tab 7 "Example Console" https://example.com/console?token=SENTINEL_SHOT#part',
      'Result:',
      'Done.',
      '[since=x]'
    ].join('\n');
    const call = browserCall('mcp__agent-f__screenshot', {}, output, { result: { media: shots } });
    const { target } = render(call, { open: true });
    const preview = target.querySelector<HTMLElement>('[data-role="browser-shots"]');
    expect(preview).not.toBeNull();
    expect(preview!.textContent).toContain('Example Console');
    expect(preview!.textContent).toContain('example.com');
    assertNoSentinel(target, 'SENTINEL_SHOT');
    expect(preview!.querySelectorAll('figure')).toHaveLength(4);
    expect([...preview!.querySelectorAll('figure')].map((figure) => figure.getAttribute('data-state'))).toEqual(['ready', 'loading', 'failed', 'ready']);
    expect(preview!.textContent).toContain('Картинка загружается');
    expect(preview!.textContent).toContain('Картинка недоступна');
    expect(preview!.querySelectorAll('[data-viewer-thumb="shot-1"]')).toHaveLength(1);
    expect(preview!.querySelectorAll('[data-viewer-thumb="shot-4"]')).toHaveLength(1);
    const anchors = [...preview!.querySelectorAll<HTMLAnchorElement>('a')];
    expect(anchors.map((anchor) => anchor.getAttribute('href'))).toEqual(['/api/v1/media/shot-1', '/api/v1/media/shot-4']);
    expect(anchors.every((anchor) => anchor.getAttribute('aria-label') === 'Открыть картинку')).toBe(true);
    expect(anchors.map((anchor) => anchor.querySelector('img')?.getAttribute('src'))).toEqual(['/api/v1/media/shot-1/preview', '/api/v1/media/shot-4/preview']);
    for (const element of preview!.querySelectorAll('*')) {
      for (const attribute of element.attributes) expect(attribute.value, `${element.tagName}.${attribute.name}`).not.toContain('data:image');
    }
  });

  it('does_not_invent_page_context_for_screenshot_without_a_tab_header', () => {
    const call = browserCall('mcp__agent-f__screenshot', {}, 'Result:\nDone.\n[since=x]', {
      result: { media: [{ media_id: 'shot-unknown', mime: 'image/png', width: 320, height: 180, ready: true }] }
    });
    const { target } = render(call, { open: true });
    const preview = target.querySelector<HTMLElement>('[data-role="browser-shots"]');
    expect(preview).not.toBeNull();
    expect(preview!.textContent).not.toMatch(/https?:|example\.|address/i);
    expect(target.querySelector('[data-role="browser-preview-caption"]')).toBeNull();
  });
});

describe('pi nested browser calls', () => {
  let seq = 0;
  const stamp = () => START - 60_000 + ++seq * 1000;

  function piBlock(kind: BlockModel['kind'], opts: { tool?: string; text?: string; summary?: string; parent?: string } = {}): TimelineEntry {
    const model = new BlockModel(`pi-b${++seq}`, kind);
    model.toolName = opts.tool ?? null;
    model.parentId = opts.parent ?? null;
    model.summary = opts.summary ?? null;
    model.text = opts.text ?? '';
    model.state = 'final';
    model.agent = 'orchestrator';
    model.inputCommandId = 'run';
    model.createdSeq = String(seq);
    model.createdAt = stamp();
    model.startedAt = model.createdAt;
    model.finishedAt = model.createdAt;
    return { kind: 'block', key: `block:${model.id}`, seq: String(seq), block: model };
  }

  function piStep(tool: string, input: unknown, output: string, parent?: string): TimelineEntry[] {
    const call = piBlock('tool_call', { tool, text: JSON.stringify(input), summary: `${tool}, completed`, parent });
    return [
      call,
      piBlock('tool_result', { text: output, summary: 'completed', parent: call.kind === 'block' ? call.block.id : undefined })
    ];
  }

  it('renders_browser_actions_and_reads_nested_in_pi_codemode_without_a_duplicate_journal', () => {
    const clickOutput = [
      '[demo] tab 1 "Settings" https://example.com/settings',
      'Effects:',
      '- A dialog "Saved" [ref=e1] appeared.',
      'Result:',
      'Clicked button "Save" [ref=e2].',
      '[since=x]'
    ].join('\n');
    const readOutput = [
      '[demo] tab 1 "Docs" https://example.com/docs',
      'Result:',
      'Title: Docs',
      '[since=x]'
    ].join('\n');
    const scriptEntries = piStep('codemode', { code: 'await tools.mcp__agent-f__click({selector:"#save"});' }, 'ok');
    const scriptCall = scriptEntries[0];
    const scriptResult = scriptEntries[1];
    if (!scriptCall || scriptCall.kind !== 'block' || !scriptResult || scriptResult.kind !== 'block') {
      throw new Error('Expected Pi script call and result blocks');
    }
    const scriptId = scriptCall.block.id;
    const all: TimelineEntry[] = [
      scriptCall,
      ...piStep('mcp__agent-f__click', { selector: '#save' }, clickOutput, scriptId),
      ...piStep('mcp__agent-f__read_page', { tab: '1' }, readOutput, scriptId),
      scriptResult
    ];
    const { links, rows } = new RowsCache().build(all, { now: NOW });
    const target = document.createElement('div');
    document.body.appendChild(target);
    const instance = mount(AnswerCard, {
      target,
      props: {
        cardKey: 'answer:run',
        entries: rows.find((row) => row.kind === 'answer')!.entries,
        folds: new FeedFolds(),
        links,
        conversationId: 'c',
        now: NOW,
        load: async () => ({ content: '', offset: 0, next_offset: null, rev: 0, state: 'final', total_bytes: 0 }) as never,
        markable: false
      }
    });
    instances.push(instance);
    flushSync();
    const cards = [...target.querySelectorAll<HTMLElement>('[data-card]')].map((card) => card.dataset.card);
    expect(cards).toEqual(['browser.click', 'browser.read_page']);
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();
    expect(target.textContent).toContain('Нажатие «Save» → появилось окно «Saved»');
    expect(target.textContent).toContain('Страница «Docs» · example.com');
  });
});

describe('browser parent boundary checks', () => {
  it('does_not_expose_missing_input_via_an_unnamed_field_followed_by_a_quoted_value', () => {
    const call = browserCall('mcp__agent-f__type', {}, 'Result:\nTyped into textbox. Its value is now "SYNTH_MARKER".\n[since=x]');
    for (const open of [false, true]) assertNoSentinel(render(call, { open }).target, 'SYNTH_MARKER');
  });

  it('does_not_show_a_continuation_line_of_an_unknown_network_body', () => {
    const call = browserCall('mcp__agent-f__get_network', {}, 'Result:\nNetwork capture unavailable.\nResponse body:\n  SYNTH_MARKER\n[since=x]');
    assertNoSentinel(render(call, { open: true }).target, 'SYNTH_MARKER');
  });

  it('does_not_show_request_metadata_from_a_network_diagnostic', () => {
    const call = browserCall('mcp__agent-f__get_network', {}, 'Result:\nError (failed): Request body: SYNTH_MARKER\n[since=x]', { result: { summary: 'error' } });
    assertNoSentinel(render(call, { open: true }).target, 'SYNTH_MARKER');
  });

  it('does_not_derive_a_wait_success_from_text_inside_a_page', () => {
    const call = browserCall(
      'mcp__agent-f__wait_for',
      { text: 'Example' },
      'Result:\n<<<page-content\nExample article\nCondition met: in an old report.\npage-content>>>\n[since=x]'
    );
    const { resolved } = render(call, { open: true });
    expect(resolved.line).not.toContain('Условие выполнено');
    expect(resolved.word?.word).not.toBe('выполнено');
  });

  it('does_not_report_a_timeout_from_a_field_label', () => {
    const call = browserCall('mcp__agent-f__wait_for', { text: 'Example' }, 'Result:\nTimeout parameter not supplied.\n[since=x]');
    const { resolved } = render(call, { open: true });
    expect(resolved.line).not.toContain('Таймаут');
  });

  it('keeps_masked_type_renderable_with_a_non_scalar_string_fragment', () => {
    const call = browserCall('mcp__agent-f__type', { text: String.fromCharCode(0xd800) }, 'Result:\nTyped into textbox "Field".\n[since=x]');
    const { resolved, target } = render(call, { open: true });
    expect(resolved.line).not.toContain('\ud800');
    assertNoSentinel(target, String.fromCharCode(0xd800));
  });
});

describe('browser native result boundary', () => {
  for (const flag of ['truncated', 'sawGap', 'revisionGap'] as const) {
    it(`wait does not claim success with ${flag}`, () => {
      const resultPatch: Partial<BlockModel> = flag === 'truncated' ? { truncated: true } : flag === 'sawGap' ? { sawGap: true } : { revisionGap: true };
      const call = browserCall('mcp__agent-f__wait_for', { text: 'Готово' }, 'Result:\nCondition met: text "Готово" is visible.\n[since=x]', { result: resultPatch });
      const { resolved } = render(call, { open: true });
      expect((resolved.data as BrowserData).waitOutcome).toBe('unknown');
      expect(resolved.line).not.toContain('Условие выполнено');
    });
  }

  it('does not present a partial result block as a confirmed click effect', () => {
    const call = browserCall('mcp__agent-f__click', { selector: '#settings' }, CLICK_WITH_CHANGES, { result: { truncated: true } });
    const { resolved } = render(call, { open: true });
    expect((resolved.data as BrowserData).effects).toEqual([]);
  });

  for (const phrase of ['17 characters', '17 символов', 'длина: 17']) {
    it(`masks free standing length in ${phrase}`, () => {
      const value = 'SYNTHETIC_ABC1234';
      const call = browserCall(
        'mcp__agent-f__type',
        { text: value },
        `Effects:\n- Filled password (${phrase}).\nChanges since your last call:\n- Field now contains ${phrase}.\nResult:\nTyped into textbox "Пароль" [ref=e5].\n[since=x]`
      );
      const { target } = render(call, { open: true });
      assertNoSentinel(target, value);
      assertDomNoMatch(target, /\b17\b/);
    });
  }
});

describe('masked typing evidence in labels and errors', () => {
  it('does not reprint the typed value as an unknown diagnostic category', () => {
    const value = 'synthetic_marker';
    const call = browserCall('mcp__agent-f__type', { text: value }, `Result:\nError (${value}): Cannot type into textbox "Password".\n[since=x]`, { result: { summary: 'error' } });
    const { target, resolved } = render(call, { open: true });
    expect(resolved.word?.tone).toBe('danger');
    assertNoSentinel(target, value);
    expect((resolved.data as BrowserData).errorCode).not.toContain(value);
  });

  it('does not name a masked field from an incomplete echo in a truncated result', () => {
    const call = browserCall('mcp__agent-f__type', { text: 'SYNTH_MARKER_MORE' }, 'Result:\nTyped into textbox "SYNTH_MARKER"', { result: { truncated: true } });
    for (const open of [false, true]) assertNoSentinel(render(call, { open }).target, 'SYNTH_MARKER');
  });

  it('does not use a quoted click fragment as a typed field in an unrelated reply', () => {
    const call = browserCall('mcp__agent-f__type', {}, 'Result:\nUnknown reply: Clicked button "SYNTH_MARKER".\n[since=x]');
    for (const open of [false, true]) assertNoSentinel(render(call, { open }).target, 'SYNTH_MARKER');
  });
});
