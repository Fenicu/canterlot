import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import ShellCard from '../../../../src/lib/timeline/cards/ShellCard.svelte';
import CodeLines from '../../../../src/lib/timeline/cards/CodeLines.svelte';
import type { ShellData } from '../../../../src/lib/timeline/cards/defs/shell';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const LONG = 'cd web && npm ci --no-audit --no-fund && npm run lint:tokens && npm run test:unit';

function shell(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: ShellData }) | null;
}

describe('shell card', () => {
  it('claude_bash_reads_its_description_and_keeps_the_original_command_for_copy', () => {
    const card = shell(made('Bash', { command: LONG, description: 'Run web checks' }, 'ok'))!;
    expect(card.line).toBe('Run web checks');
    expect(card.data.command).toBe(LONG);
    expect(card.data.formatted.split('\n')).toEqual(['cd web', '  && npm ci --no-audit --no-fund', '  && npm run lint:tokens', '  && npm run test:unit']);
    expect(card.word).toBeNull();
  });

  it('a_command_without_description_names_the_command', () => {
    expect(shell(made('Bash', { command: 'ls -la' }, ''))!.line).toBe('Команда: ls -la');
  });

  it('opencode_bash_reads_the_description_and_cwd_saved_in_its_call', () => {
    const card = shell(made('shell', { command: 'echo ready', description: 'Проверка готовности', cwd: '/work/demo' }, 'ready\n'))!;
    expect(card.line).toBe('Проверка готовности');
    expect(card.data.cwd).toBe('/work/demo');
    expect(card.data.command).toBe('echo ready');
  });

  it('claude_failure_takes_the_exit_code_from_the_output', () => {
    const call = cardCall(callBlock('Bash', { command: 'npm test' }), resultBlock('Exit code 2\nFAIL src/a.test.ts', { summary: 'error' }), { root: true });
    const card = shell(call)!;
    expect(card.data.outcome).toEqual({ exit: 2, denied: false, failed: false });
    expect(card.word).toEqual({ word: 'код 2', tone: 'danger' });
  });

  it('claude_success_reports_the_zero_code_named_by_the_worker', () => {
    const call = cardCall(callBlock('Bash', { command: 'echo hi' }), resultBlock('hi', { summary: 'exit 0' }), { root: true });
    expect(shell(call)!.data.outcome).toEqual({ exit: 0, denied: false, failed: false });
    expect(shell(call)!.word).toBeNull();
    const unknown = cardCall(callBlock('Bash', { command: 'echo hi' }), resultBlock('hi'), { root: true });
    expect(shell(unknown)!.data.outcome.exit).toBeNull();
  });

  it('claude_denial_reads_as_denied_not_as_an_error', () => {
    const call = cardCall(callBlock('Bash', { command: 'rm -rf build' }), resultBlock('Denied by the owner. Do not retry with different arguments; end your turn or ask the owner what to do.', { summary: 'error' }), { root: true });
    expect(shell(call)!.word).toEqual({ word: 'отклонено', tone: 'warning' });
  });

  it('opencode_and_codex_send_the_raw_command_and_the_status_in_the_summary', () => {
    const opencode = cardCall(callBlock('bash', LONG, { summary: 'bash: cd web, exit 1' }), resultBlock('boom'), { root: true });
    const card = shell(opencode)!;
    expect(card.data.command).toBe(LONG);
    expect(card.data.outcome).toEqual({ exit: 1, denied: false, failed: false });
    expect(card.word).toEqual({ word: 'код 1', tone: 'danger' });
    const codex = cardCall(callBlock('shell', 'cargo test', { summary: 'cargo test, exit 0' }), resultBlock('ok'), { root: true });
    expect(shell(codex)!.data.outcome).toEqual({ exit: 0, denied: false, failed: false });
    expect(shell(codex)!.word).toBeNull();
    const declined = cardCall(callBlock('shell', 'rm -rf /tmp/x', { summary: 'rm -rf /tmp/x, declined' }), resultBlock(''), { root: true });
    expect(shell(declined)!.word).toEqual({ word: 'отклонено', tone: 'warning' });
  });

  it('a_running_codex_command_without_text_reads_the_summary', () => {
    const block = callBlock('shell', '', { state: 'streaming', summary: 'npm run build' });
    const card = shell(cardCall(block, null, { root: true, working: true }))!;
    expect(card.data.command).toBe('npm run build');
    expect(card.word).toMatchObject({ word: 'идёт', live: true });
  });

  it('cwd_and_background_come_from_the_input_and_codex_argv_is_unwrapped', () => {
    const card = shell(made('Bash', { command: 'npm run dev', cwd: '/srv/app', run_in_background: true }, 'Command running in background with ID: b1'))!;
    expect(card.data.cwd).toBe('/srv/app');
    expect(card.data.background).toBe(true);
    expect(shell(made('shell', { command: ['bash', '-lc', 'ls && pwd'] }, ''))!.data.command).toBe('ls && pwd');
    expect(shell(made('exec_command', { cmd: 'git status' }, ''))!.data.command).toBe('git status');
  });

  it('a_call_without_any_command_falls_back_to_the_generic_block', () => {
    expect(resolveCard(made('Bash', { nothing: true }, 'out'), NOW)).toBeNull();
  });

  it('only_a_whole_call_text_copies_the_command_itself', () => {
    const call = made('Bash', { command: 'npm test', description: 'Run tests' }, 'ok');
    expect(shell(call)!.data.copy).toBe('npm test');
    call.block.truncated = true;
    expect(shell(call)!.data.copy).toBeNull();
    const cut = cardCall(callBlock('Bash', '{"command":"npm test","description":"Run tes'), resultBlock('ok'), { root: true });
    expect(shell(cut)!.data.copy).toBeNull();
  });

  it('keeps_the_leading_space_and_trailing_newline_of_the_copied_command', () => {
    const call = made('Bash', { command: '  cargo test --all\n', description: 'Run tests' }, 'ok');
    expect(shell(call)!.data.copy).toBe('  cargo test --all\n');
    expect(shell(call)!.data.command).toBe('cargo test --all');
  });

  // Склейка argv теряет границы аргументов и дописывает лишнее к скрипту: это показ, а не команда.
  it('shows_a_legacy_argv_command_but_never_copies_it', () => {
    const flat = shell(made('shell', { command: ['printf', '%s', 'a; echo b'] }, 'ok'))!;
    expect(flat.data.command).toBe('printf %s a; echo b');
    expect(flat.data.copy).toBeNull();
    const wrapped = shell(made('shell', { command: ['bash', '-lc', 'echo ok', 'arg0'] }, 'ok'))!;
    expect(wrapped.data.command).toBe('echo ok arg0');
    expect(wrapped.data.copy).toBeNull();
    const mixed = shell(made('shell', { command: ['bash', '-lc', 'echo ok', 42, null] }, 'ok'))!;
    expect(mixed.data.command).toBe('echo ok');
    expect(mixed.data.copy).toBeNull();
    const single = shell(made('shell', { command: ['echo ok'] }, 'ok'))!;
    expect(single.data.command).toBe('echo ok');
    expect(single.data.copy).toBeNull();
  });

  it('a_command_that_is_neither_a_string_nor_a_list_keeps_the_generic_block', () => {
    expect(resolveCard(made('shell', { command: 42 }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('shell', { command: { script: 'echo ok' } }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('shell', { command: [] }, 'ok'), NOW)).toBeNull();
  });
});

describe('skill card', () => {
  it('claude_skill_splits_plugin_and_keeps_args', () => {
    const card = resolveCard(made('Skill', { skill: 'superpowers:brainstorming', args: 'карточки ленты' }, 'Launching skill: superpowers:brainstorming'), NOW)!;
    expect(card.line).toBe('Навык: brainstorming');
    expect(card.data).toEqual({ name: 'brainstorming', plugin: 'superpowers', args: 'карточки ленты' });
  });

  it('opencode_skill_reads_its_name', () => {
    expect(resolveCard(made('skill', { name: 'frontend-design' }, 'ok'), NOW)!.data).toEqual({ name: 'frontend-design', plugin: '', args: '' });
  });

  it('a_running_skill_reads_as_running', () => {
    const call = cardCall(callBlock('Skill', { skill: 'x:y' }), null, { root: true, working: true });
    expect(resolveCard(call, NOW)!.word).toMatchObject({ word: 'идёт', live: true });
  });

  it('copies_the_original_command_while_showing_the_unwrapped_script', () => {
    const command = `/bin/bash -lc "sed -n '1,173p' tests/a.py; rg -n 'build_context' tests/test_webhooks.py tests/test_channels.py app/worker/{channel,webhook,group}.py"`;
    const card = shell(made('Bash', { command }, 'ok'))!;
    expect(card.data.command).toBe(command);
    expect(card.data.rows[0]).toEqual({ text: '/bin/bash -lc', lang: 'bash' });
    expect(card.data.rows.length).toBeGreaterThan(2);
  });
});

describe('shell card row cap', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
    Reflect.deleteProperty(navigator, 'clipboard');
  });

  /** Синтетический буфер обмена: кнопка копирует в него, а не в системный. */
  function clipboard(): ReturnType<typeof vi.fn> {
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
    return writeText;
  }

  function render(command: string, requested = false): HTMLElement {
    return show(made('Bash', { command }, 'ok'), requested);
  }

  function show(call: ReturnType<typeof made>, requested = false): HTMLElement {
    const card = shell(call)!;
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
      requested
    };
    instance = mount(ShellCard, { target: document.body, props: { call, data: card.data, line: card.line, link: card.link, word: card.word, grows: false, quiet: false, env } });
    flushSync();
    return document.body;
  }

  function command(rows: number): string {
    return Array.from({ length: rows }, (_, index) => `echo ${index}`).join(' && ');
  }

  it('shows_15_rows_with_the_toggle_when_the_command_has_more_than_18_rows', () => {
    const target = render(command(19));
    expect(target.querySelectorAll('pre.code .row')).toHaveLength(15);
    const more = target.querySelector<HTMLButtonElement>('.more')!;
    expect(more.textContent).toContain('Вся команда · 19 строк');
    more.click();
    flushSync();
    expect(target.querySelectorAll('pre.code .row')).toHaveLength(19);
  });

  it('shows_all_rows_without_the_toggle_at_18_or_fewer', () => {
    const target = render(command(18));
    expect(target.querySelectorAll('pre.code .row')).toHaveLength(18);
    expect(target.querySelector('.more')).toBeNull();
  });

  it('keeps_the_row_but_hides_its_command_while_the_request_card_shows_it', () => {
    const target = render(command(3), true);
    expect(target.textContent).toContain('Команда');
    expect(target.querySelector('pre.code')).toBeNull();
    expect(target.querySelector('[aria-label="Скопировать команду"]')).toBeNull();
  });

  it('wraps_a_narrow_command_with_long_tokens_instead_of_cutting_them', () => {
    const long = `rg -n '${'very long quoted alternation '.repeat(4).trim()}' src/example.rs | head -24; git status -sb; df -h /`;
    const target = render(long);
    const pre = target.querySelector<HTMLElement>('pre.code')!;
    expect(pre.hasAttribute('data-wrap')).toBe(true);
    expect(pre.textContent).toContain('very long quoted alternation');
  });

  it('leaves_unrelated_code_blocks_unwrapped', () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(CodeLines, { target, props: { lines: [{ text: `${'x'.repeat(120)}` }], lang: 'ts', label: 'Код' } });
    flushSync();
    expect(target.querySelector('pre.code')!.hasAttribute('data-wrap')).toBe(false);
  });

  it('codex_call_input_shows_the_folder_beside_the_whole_command', () => {
    // Так воркер пишет вызов Codex: команда и папка кадра во входе.
    const target = show(made('shell', { command: 'npm run build', cwd: '/srv/proj' }, 'ok'));
    expect(target.querySelector('[data-role="shell-cwd"]')?.textContent).toBe('/srv/proj');
    expect(target.querySelector('[data-role="shell-title"]')?.textContent).toBe('Команда');
    expect(target.querySelector('pre.code')?.textContent).toContain('npm run build');
    expect(target.querySelector('[aria-label="Скопировать команду"]')).not.toBeNull();
  });

  it('claude_call_input_takes_the_description_as_the_title_and_keeps_the_command', () => {
    const target = show(made('Bash', { command: 'npm test -- --run', description: 'Run unit tests' }, 'ok'));
    expect(target.querySelector('[data-role="shell-title"]')?.textContent).toBe('Run unit tests');
    expect(target.querySelector('pre.code')?.textContent).toContain('npm test -- --run');
    expect(target.querySelector('[data-role="shell-cwd"]')).toBeNull();
  });

  it('copies_the_whole_bash_command_from_the_call_input', () => {
    const command = 'set -e\nrg -n "a\\"b" src | head -3\nprintf \'%s\\n\' "\\t \\\\ слэш"';
    const writeText = clipboard();
    const target = show(made('Bash', { command, description: 'Run checks' }, 'ok'));
    target.querySelector<HTMLButtonElement>('[aria-label="Скопировать команду"]')!.click();
    expect(writeText).toHaveBeenCalledTimes(1);
    expect(writeText).toHaveBeenCalledWith(command);
  });

  it('copies_the_whole_codex_command_with_its_folder_on_the_row', () => {
    const command = 'cd web && npm test 2>&1 | tee "a\\"b.log"';
    const writeText = clipboard();
    const target = show(made('shell', { command, cwd: '/srv/proj' }, 'ok'));
    expect(target.querySelector('[data-role="shell-cwd"]')?.textContent).toBe('/srv/proj');
    target.querySelector<HTMLButtonElement>('[aria-label="Скопировать команду"]')!.click();
    expect(writeText).toHaveBeenCalledWith(command);
  });

  it('hides_copy_when_history_returned_only_the_start_of_the_call', () => {
    const call = made('Bash', { command: 'npm test -- --run', description: 'Run unit tests' }, 'ok');
    call.block.truncated = true;
    const target = show(call);
    expect(target.querySelector('pre.code')?.textContent).toContain('npm test');
    expect(target.querySelector('[aria-label="Скопировать команду"]')).toBeNull();
  });

  it('hides_copy_and_keeps_the_row_when_the_call_text_was_cut', () => {
    const cut = cardCall(callBlock('Bash', '{"command":"npm test","description":"Run tes'), resultBlock('ok'), { root: true });
    const target = show(cut);
    expect(target.querySelector('[aria-label="Скопировать команду"]')).toBeNull();
  });

  it('copies_the_command_without_its_edges_being_shaved', () => {
    const command = '  npm run build 2>&1 | tail -40\n';
    const writeText = clipboard();
    const target = show(made('Bash', { command, description: 'Build' }, 'ok'));
    target.querySelector<HTMLButtonElement>('[aria-label="Скопировать команду"]')!.click();
    expect(writeText).toHaveBeenCalledWith(command);
  });

  it('does_not_offer_copy_for_a_legacy_argv_command', () => {
    const target = show(made('shell', { command: ['bash', '-lc', 'echo ok', 'arg0'] }, 'ok'));
    expect(target.querySelector('pre.code')?.textContent).toContain('echo ok arg0');
    expect(target.querySelector('[aria-label="Скопировать команду"]')).toBeNull();
  });

  // Сводка воркера — не команда: её видно, но копировать её как полную команду нельзя.
  const summaries: { name: string; block: () => ReturnType<typeof callBlock> }[] = [
    { name: 'a_running_call', block: () => callBlock('shell', '', { state: 'streaming', summary: 'npm run build' }) },
    { name: 'a_stale_call', block: () => callBlock('shell', '', { state: 'stale', summary: 'npm run build' }) },
    { name: 'an_incomplete_call', block: () => callBlock('Bash', '', { state: 'incomplete', summary: 'npm test -- --run' }) },
    { name: 'an_empty_final_call', block: () => callBlock('Bash', '', { state: 'final', summary: 'npm test -- --run' }) }
  ];
  for (const state of summaries) {
    it(`shows_but_does_not_copy_the_summary_of_${state.name}`, () => {
      const call = cardCall(state.block(), null, { root: true, working: state.name === 'a_running_call' });
      expect(shell(call)!.data.command).toContain('npm');
      expect(shell(call)!.data.copy).toBeNull();
      const target = show(call);
      expect(target.querySelector('pre.code')?.textContent).toContain('npm');
      expect(target.querySelector('[aria-label="Скопировать команду"]')).toBeNull();
    });
  }
});

