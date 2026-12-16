import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import BrowserCard from '../../../../src/lib/timeline/cards/BrowserCard.svelte';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { resolveCard, cardFold, cardNoise } from '../../../../src/lib/timeline/cards/registry';
import {
  browserLine,
  browserTally,
  clickedName,
  parseAgentResult,
  shortenEffect,
  typedField,
  type BrowserData
} from '../../../../src/lib/timeline/cards/defs/browser';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

const CLICK = [
  '[release-0000] tab 12 "Example Console" https://example.com/console/go',
  'Effects:',
  '- A dialog "Manage subscription" [ref=e509] appeared.',
  '- Focus moved to dialog "Manage subscription" [ref=e509].',
  'Result:',
  'Clicked button "Manage subscription" [ref=e508].',
  '[since=ab12-3075]'
].join('\n');

const TYPE = [
  '[release-0000] tab 12 "Settings" https://example.com/settings?c=limits',
  'Result:',
  'Typed into spinbutton "Claude Max: день месяца" [ref=e483]. Its value is now "30".',
  '[since=ab12-3057]'
].join('\n');

const READ = [
  '[release-0000] tab 12 "Billing" https://example.com/settings/billing',
  'Changes since your last call:',
  '- Another Agent F call navigated tab 12 to https://example.com/settings/billing.',
  'Result:',
  'Title: Example',
  'Main article content:',
  '<<<page-content',
  '## Go subscription',
  'Calls: 3',
  'page-content>>>',
  '[since=ab12-3036]'
].join('\n');

const BAD = [
  '[release-0000] tab 12 "Go" https://example.com/go',
  'Result:',
  "Error (bad_selector): button:has-text('Manage') is not a valid CSS selector.",
  '[since=ab12-3048]'
].join('\n');

function card<D>(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: D }) | null;
}

describe('browser tool ids', () => {
  it('claude_opencode_and_codex_names_land_in_the_browser_family', () => {
    for (const name of ['mcp__agent-f__click', 'agent-f_click', 'agent_f_click', 'agent-f.click']) {
      expect(toolId(name), name).toBe('browser.click');
    }
    expect(toolId('mcp__agent-f__open_tab')).toBe('browser.open_tab');
    expect(toolId('mcp__agent-f-mini2__open_tab')).toBe('browser.open_tab');
    expect(toolId('agent-f-mini2_open_tab')).toBe('browser.open_tab');
    expect(toolId('agent_f_mini2_open_tab')).toBe('browser.open_tab');
    expect(toolId('agent-f-mini2.open_tab')).toBe('browser.open_tab');
    // Codex: сервер с подчёркиваниями приходит в точечной форме как есть.
    expect(toolId('agent_f_blue7.click')).toBe('browser.click');
    expect(toolId('agent_f_mini2.open_tab')).toBe('browser.open_tab');
    expect(toolId('agent_f.set_dialog_policy')).toBe('browser.set_dialog_policy');
    expect(toolId('meeting_pipeline.list_runs')).toBe('meeting.list_runs');
  });

  it('reads_are_noise_in_the_browser_fold_and_actions_stand_alone', () => {
    for (const op of ['read_page', 'snapshot', 'find', 'find_in_page', 'get_html', 'wait_for', 'list_tabs', 'list_browsers', 'list_containers', 'search_history', 'search_bookmarks', 'list_downloads', 'recently_closed', 'get_console', 'get_network', 'get_prefs', 'set_capture', 'set_dialog_policy', 'label_browser', 'reload_extension']) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__agent-f__${op}` };
      expect(cardNoise(block), op).toBe(true);
      expect(cardFold(block), op).toBe('browser');
    }
    for (const op of ['open_tab', 'open_window', 'navigate', 'click', 'hover', 'type', 'press_key', 'scroll', 'screenshot', 'eval_page']) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__agent-f__${op}` };
      expect(cardNoise(block), op).toBe(false);
      expect(cardFold(block), op).toBeNull();
    }
  });
});

describe('agent f result parser', () => {
  it('strips_the_label_tab_header_since_token_and_page_markers', () => {
    const parsed = parseAgentResult(READ);
    expect(parsed.tab).toEqual({ number: '12', title: 'Billing', url: 'https://example.com/settings/billing' });
    expect(parsed.changes).toEqual(['Another Agent F call navigated tab 12 to https://example.com/settings/billing.']);
    expect(parsed.result).toBe('Title: Example\nMain article content:\n\n## Go subscription\nCalls: 3');
    expect(parsed.result).not.toContain('[since=');
    expect(parsed.result).not.toContain('page-content');
  });

  it('unwraps_a_json_result', () => {
    const parsed = parseAgentResult(JSON.stringify({ result: CLICK }));
    expect(parsed.tab?.title).toBe('Example Console');
    expect(parsed.result).toContain('Clicked button');
  });

  it('strips_element_refs_from_the_cleaned_result', () => {
    expect(parseAgentResult(CLICK).result).toBe('Clicked button "Manage subscription".');
    expect(parseAgentResult(TYPE).result).toBe('Typed into spinbutton "Claude Max: день месяца". Its value is now "30".');
  });

  it('takes_click_and_type_names_from_the_result_line', () => {
    expect(clickedName(parseAgentResult(CLICK).result)).toBe('Manage subscription');
    expect(typedField(parseAgentResult(TYPE).result)).toBe('Claude Max: день месяца');
    expect(clickedName('nothing here')).toBe('');
  });

  it('shortens_effects_and_drops_the_focus_move', () => {
    expect(shortenEffect('A dialog "Manage subscription" [ref=e509] appeared.')).toBe('появилось окно «Manage subscription»');
    expect(shortenEffect('Focus moved to dialog "Manage subscription" [ref=e509].')).toBe('');
    expect(shortenEffect('Another Agent F call navigated tab 12 to https://example.com/settings/billing.')).toBe('перешла на example.com');
    expect(shortenEffect('A tab "Docs" opened.')).toBe('открылась вкладка «Docs»');
  });
});

describe('browser cards', () => {
  it('a_labelled_agent_f_server_is_named_in_the_line_so_two_browsers_differ', () => {
    const second = card<BrowserData>(made('mcp__agent-f-mini2__open_tab', { url: 'https://example.com/console/go' }, CLICK))!;
    expect(second.data.server).toBe('agent-f-mini2');
    expect(second.line).toBe('agent-f-mini2 · Открыла: Example Console · example.com');

    const first = card<BrowserData>(made('mcp__agent-f__open_tab', { url: 'https://example.com/console/go' }, CLICK))!;
    expect(first.data.server).toBe('agent-f');
    expect(first.line).toBe('Открыла: Example Console · example.com');
  });

  it('hover_scroll_and_open_window_have_their_own_word', () => {
    expect(card<BrowserData>(made('mcp__agent-f__hover', { ref: 'e508' }, CLICK))!.line).toBe('Навела на «Manage subscription»');
    expect(card<BrowserData>(made('mcp__agent-f__scroll', { direction: 'down' }, ''))!.line).toBe('Прокрутила страницу');
    expect(card<BrowserData>(made('mcp__agent-f__open_window', { url: 'https://example.com/console/go' }, ''))!.line).toBe('Открыла окно');
  });

  it('open_tab_names_the_page_and_links_it', () => {
    const resolved = card<BrowserData>(made('mcp__agent-f__open_tab', { url: 'https://example.com/console/go' }, CLICK))!;
    expect(resolved.line).toBe('Открыла: Example Console · example.com');
    expect(resolved.link).toEqual({ text: 'Example Console', href: 'https://example.com/console/go', external: true });
    expect(resolved.icon).toBe('globe');
    expect(resolved.data.result).toBe('Clicked button "Manage subscription".');
  });

  it('navigate_back_forward_and_reload_say_their_word', () => {
    expect(card<BrowserData>(made('mcp__agent-f__navigate', { action: 'back' }, CLICK))!.line).toBe('Назад · Example Console · example.com');
    expect(card<BrowserData>(made('mcp__agent-f__navigate', { action: 'forward' }, CLICK))!.line).toBe('Вперёд · Example Console · example.com');
    expect(card<BrowserData>(made('mcp__agent-f__navigate', { action: 'reload' }, CLICK))!.line).toBe('Обновила страницу · Example Console · example.com');
    expect(card<BrowserData>(made('mcp__agent-f__navigate', { url: 'https://example.com/console/go' }, CLICK))!.line).toBe('Открыла: Example Console · example.com');
  });

  it('click_names_the_element_and_shows_shortened_effects', () => {
    const resolved = card<BrowserData>(made('mcp__agent-f__click', { ref: 'e508' }, CLICK))!;
    expect(resolved.line).toBe('Нажала «Manage subscription» → появилось окно «Manage subscription»');
    expect(resolved.data.effects).toEqual(['появилось окно «Manage subscription»']);
    expect(resolved.data.changes).toEqual([]);
  });

  it('click_falls_back_to_the_selector', () => {
    expect(card<BrowserData>(made('mcp__agent-f__click', { selector: 'button#save' }, 'Result:\nNothing happened.\n[since=x]'))!.line).toBe('Нажала «button#save»');
  });

  it('type_names_the_field_and_clips_the_text', () => {
    const resolved = card<BrowserData>(made('mcp__agent-f__type', { selector: 'input', text: '30' }, TYPE))!;
    expect(resolved.line).toBe('Ввела в «Claude Max: день месяца»: 30');
    expect(resolved.data.typed).toBe('30');
  });

  it('short_actions_read_in_her_voice', () => {
    expect(card<BrowserData>(made('mcp__agent-f__press_key', { key: 'Escape' }, ''))!.line).toBe('Клавиши Escape');
    expect(card<BrowserData>(made('mcp__agent-f__select_option', { value: '30' }, ''))!.line).toBe('Выбрала «30»');
    expect(card<BrowserData>(made('mcp__agent-f__upload_file', { files: ['/tmp/shot.png'] }, ''))!.line).toBe('Загрузила файл «shot.png»');
    expect(card<BrowserData>(made('mcp__agent-f__drag', { selector: '#card' }, ''))!.line).toBe('Перетащила «#card»');
    expect(card<BrowserData>(made('mcp__agent-f__close_tab', {}, ''))!.line).toBe('Закрыла вкладку');
    expect(card<BrowserData>(made('mcp__agent-f__close_window', {}, ''))!.line).toBe('Закрыла окно');
    expect(card<BrowserData>(made('mcp__agent-f__add_bookmark', { title: 'Docs' }, ''))!.line).toBe('Добавила закладку «Docs»');
    expect(card<BrowserData>(made('mcp__agent-f__set_prefs', { prefs: {} }, ''))!.line).toBe('Изменила настройки браузера');
    expect(card<BrowserData>(made('mcp__agent-f__focus_tab', { title: 'Docs' }, ''))!.line).toBe('Переключилась на вкладку «Docs»');
    expect(card<BrowserData>(made('mcp__agent-f__restore_closed', {}, ''))!.line).toBe('Восстановила закрытую вкладку');
    expect(card<BrowserData>(made('mcp__agent-f__unload_tab', {}, ''))!.line).toBe('Выгрузила вкладку из памяти');
  });

  it('upload_file_reads_the_paths_field_and_shows_only_basenames', () => {
    const one = card<BrowserData>(made('mcp__agent-f-blue7__upload_file', { paths: ['/srv/tester/private/report-final.pdf'] }, ''))!;
    expect(one.data.files).toEqual(['report-final.pdf']);
    expect(one.line).toBe('agent-f-blue7 · Загрузила файл «report-final.pdf»');
    expect(one.line).not.toContain('/srv');
    expect(one.line).not.toContain('private');
    const many = card<BrowserData>(made('mcp__agent-f__upload_file', { paths: ['/tmp/a.txt', 'C:\\Users\\tester\\b.txt'] }, ''))!;
    expect(many.data.files).toEqual(['a.txt', 'b.txt']);
    expect(many.line).toBe('Загрузила файлы: a.txt, b.txt');
    expect(many.line).not.toContain('Users');
    expect(many.line).not.toContain('/tmp');
  });

  it('select_option_reads_the_values_and_labels_arrays', () => {
    expect(card<BrowserData>(made('mcp__agent-f__select_option', { values: ['30'] }, ''))!.line).toBe('Выбрала «30»');
    expect(card<BrowserData>(made('mcp__agent-f__select_option', { labels: ['Thirty'] }, ''))!.line).toBe('Выбрала «Thirty»');
    expect(card<BrowserData>(made('mcp__agent-f__select_option', { values: ['30', '60'] }, ''))!.line).toBe('Выбрала «30, 60»');
    expect(card<BrowserData>(made('mcp__agent-f__select_option', { values: ['30'], labels: ['Thirty'] }, ''))!.line).toBe('Выбрала «Thirty»');
    const leaked = card<BrowserData>(made('mcp__agent-f__select_option', { values: [{ hidden: 'choice-secret' }] }, ''))!;
    expect(leaked.line).toBe('Выбрала вариант');
    expect(leaked.line).not.toContain('choice-secret');
  });

  it('press_key_reads_a_space_separated_string_sequence_on_a_dotted_server', () => {
    const dotted = card<BrowserData>(made('agent_f_blue7.press_key', { keys: 'Control+a Enter' }, ''))!;
    expect(dotted.line).toBe('agent_f_blue7 · Клавиши Control+a Enter');
    expect(dotted.data.keys).toBe('Control+a Enter');
    expect(card<BrowserData>(made('mcp__agent-f__press_key', { keys: ['Control', 'Enter'] }, ''))!.line).toBe('Клавиши Control + Enter');
    expect(card<BrowserData>(made('mcp__agent-f__press_key', { key: 'Escape' }, ''))!.line).toBe('Клавиши Escape');
    const long = card<BrowserData>(made('agent_f_blue7.press_key', { keys: 'Enter '.repeat(12).trim() }, ''))!;
    expect(long.line).toContain('…');
    expect(long.line.match(/Enter/g)).toHaveLength(6);
    expect(long.line.length).toBeLessThan('agent_f_blue7 · Клавиши '.length + 45);
  });

  it('press_key_keeps_a_generic_line_for_arbitrary_or_control_text', () => {
    for (const keys of ['hello world secret', 'Control+a\nrm -rf', 'Enter; drop table', 'a\tb']) {
      const resolved = card<BrowserData>(made('agent_f_blue7.press_key', { keys }, ''))!;
      expect(resolved.data.keys, JSON.stringify(keys)).toBe('');
      expect(resolved.line, JSON.stringify(keys)).toBe('agent_f_blue7 · Клавиши');
    }
  });

  it('focus_tab_names_the_actual_tab_as_string_or_number', () => {
    expect(card<BrowserData>(made('mcp__agent-f__focus_tab', { tab: '3' }, ''))!.line).toBe('Переключилась на вкладку «3»');
    expect(card<BrowserData>(made('mcp__agent-f__focus_tab', { tab: 3 }, ''))!.line).toBe('Переключилась на вкладку «3»');
  });

  it('eval_shows_the_page_or_the_browser_and_keeps_the_code', () => {
    const page = card<BrowserData>(made('mcp__agent-f__eval_page', { code: 'return document.title;' }, 'Result:\nOK\n[since=x]'))!;
    expect(page.line).toBe('Выполнила скрипт на странице');
    expect(page.data.code).toBe('return document.title;');
    expect(card<BrowserData>(made('mcp__agent-f__eval_browser', { code: '1' }, ''))!.line).toBe('Выполнила скрипт в браузере');
  });

  it('screenshot_keeps_the_media_flag', () => {
    expect(card<BrowserData>(made('mcp__agent-f__screenshot', {}, 'Result:\nDone.\n[since=x]'))!.line).toBe('Снимок вкладки');
    const media = resultBlock('Result:\nDone.\n[since=x]', { media: [{ media_id: 'm1', mime: 'image/png', width: 390, height: 844, ready: true }] });
    const call = cardCall(callBlock('mcp__agent-f__screenshot', {}), media, { root: true });
    expect((resolveCard(call, NOW)!.data as BrowserData).hasImage).toBe(true);
  });

  it('a_page_read_is_a_quiet_line_with_the_cleaned_body', () => {
    const resolved = card<BrowserData>(made('mcp__agent-f__read_page', { tab: '12' }, READ))!;
    expect(resolved.line).toBe('Страница «Billing» · example.com');
    expect(resolved.data.changes).toEqual(['Another Agent F call navigated tab 12 to https://example.com/settings/billing.']);
    expect(resolved.data.result).toContain('## Go subscription');
  });

  it('an_error_names_the_code_and_the_message', () => {
    const call = cardCall(callBlock('mcp__agent-f__click', { selector: "button:has-text('Manage')" }), resultBlock(BAD, { summary: 'error' }), { root: true });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe("Не нажала «button:has-text('Manage')»");
    expect(resolved.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    expect(resolved.data).toMatchObject({ errorCode: 'bad_selector', error: "button:has-text('Manage') is not a valid CSS selector." });
  });

  it('an_error_click_says_so_in_both_voices_and_stays_mounted_truthful', () => {
    const failure = [
      '[blue7] tab 3 "Docs Page" https://example.com/docs',
      'Effects:',
      '- Focus moved to dialog "Save" [ref=e9].',
      'Result:',
      'Error (stale_ref): element is gone.',
      '[since=x1]'
    ].join('\n');
    const she = cardCall(
      callBlock('mcp__agent-f-blue7__click', { selector: "button:has-text('Save')" }),
      resultBlock(failure, { summary: 'error' }),
      { root: true }
    );
    const resolved = resolveCard(she, NOW)!;
    expect(resolved.line).toBe("agent-f-blue7 · Не нажала «button:has-text('Save')»");
    expect(resolved.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    expect(resolved.data).toMatchObject({ errorCode: 'stale_ref', error: 'element is gone.' });

    const neutral = cardCall(
      callBlock('mcp__agent-f-blue7__click', { selector: "button:has-text('Save')" }),
      resultBlock(failure, { summary: 'error' }),
      { root: false }
    );
    expect(resolveCard(neutral, NOW)!.line).toBe("agent-f-blue7 · Нажатие «button:has-text('Save')»");

    const hover = cardCall(
      callBlock('mcp__agent-f__hover', { selector: '#card' }),
      resultBlock(BAD, { summary: 'error' }),
      { root: true }
    );
    expect(resolveCard(hover, NOW)!.line).toBe('Не навела на «#card»');

    const failedType = cardCall(
      callBlock('mcp__agent-f__type', { selector: 'input#q', text: 'synthetic-secret-123' }),
      resultBlock(BAD, { summary: 'error' }),
      { root: true }
    );
    const failedTypeLine = resolveCard(failedType, NOW)!.line;
    expect(failedTypeLine).toBe('Не ввела в «input#q»');
    expect(failedTypeLine).not.toContain('synthetic-secret-123');

    const interrupted = cardCall(callBlock('mcp__agent-f-blue7__click', { selector: "button:has-text('Save')" }, { state: 'incomplete' }), null, { root: true });
    const cut = resolveCard(interrupted, NOW)!;
    expect(cut.line).toBe("agent-f-blue7 · Нажатие «button:has-text('Save')»");
    expect(cut.word).toMatchObject({ word: 'прервано', tone: 'warning' });
  });
});

describe('browser card mounted for genuine harness names', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it.each([
    ['agent_f_blue7.click', 'agent_f_blue7 · Нажала «Manage subscription» → появилось окно «Manage subscription»'],
    ['agent_f_mini2.open_tab', 'agent_f_mini2 · Открыла: Example Console · example.com'],
    ['mcp__plugin_sample7_agent_f_blue7__click', 'agent_f_blue7 · Нажала «Manage subscription» → появилось окно «Manage subscription»']
  ])('mounts %s with its line', (toolName, line) => {
    const call = made(toolName, toolName.endsWith('open_tab') ? { url: 'https://example.com/console/go' } : { selector: '#save' }, CLICK);
    const resolved = card<BrowserData>(call)!;
    expect(resolved.line).toBe(line);
    const env: CardEnv = {
      open: false,
      onToggle: () => undefined,
      load: async () => ({ text: '', offset: 0, total: 0 }) as never,
      now: NOW,
      working: false,
      links: new Map() as never,
      background: null,
      conversationId: 'conv-1',
      folds: new FeedFolds(),
      icon: null,
      requested: false
    };
    instance = mount(BrowserCard, { target: document.body, props: { call, data: resolved.data, line: resolved.line, word: resolved.word, link: resolved.link, grows: false, quiet: false, env } });
    flushSync();
    expect(document.body.textContent).toContain(line);
  });

  it('mounts_an_error_click_title_that_agrees_with_the_error_word', () => {
    const failure = [
      '[blue7] tab 3 "Docs Page" https://example.com/docs',
      'Result:',
      'Error (stale_ref): element is gone.',
      '[since=x1]'
    ].join('\n');
    const call = cardCall(
      callBlock('mcp__agent-f-blue7__click', { selector: "button:has-text('Save')" }),
      resultBlock(failure, { summary: 'error' }),
      { root: true }
    );
    const resolved = card<BrowserData>(call)!;
    const env: CardEnv = {
      open: false,
      onToggle: () => undefined,
      load: async () => ({ text: '', offset: 0, total: 0 }) as never,
      now: NOW,
      working: false,
      links: new Map() as never,
      background: null,
      conversationId: 'conv-1',
      folds: new FeedFolds(),
      icon: null,
      requested: false
    };
    instance = mount(BrowserCard, { target: document.body, props: { call, data: resolved.data, line: resolved.line, word: resolved.word, link: resolved.link, grows: false, quiet: false, env } });
    flushSync();
    expect(document.body.textContent).toContain("agent-f-blue7 · Не нажала «button:has-text('Save')»");
    expect(document.body.textContent).toContain('ошибка');
    expect(document.body.textContent).not.toContain('· Нажала «');
  });
});

describe('browser folded line', () => {
  it('counts_pages_searches_and_actions_in_a_short_line', () => {
    expect(browserTally({ pages: 3, searches: 2, actions: 0 })).toBe('3 страницы, 2 поиска');
    expect(browserTally({ pages: 1, searches: 0, actions: 1 })).toBe('1 страница, 1 действие');
    expect(browserLine({ pages: 3, searches: 2, actions: 0 })).toBe('Браузер: 3 страницы, 2 поиска');
    expect(browserLine({ pages: 1, searches: 0, actions: 0 })).toBe('Браузер: 1 страница');
  });
});
