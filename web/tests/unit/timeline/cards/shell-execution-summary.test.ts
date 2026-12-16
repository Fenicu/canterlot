import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { parseExecutionSummaries as inspectSummary } from '../../../../src/lib/timeline/cards/executionSummary';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { callBlock, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
let instances: ReturnType<typeof mount>[] = [];

afterEach(() => {
  for (const instance of instances) void unmount(instance);
  instances = [];
  document.body.textContent = '';
});

function shellCall(command: string, output: string, exit = 0): CardCall {
  const body = exit === 0 ? output : `Exit code ${exit}\n${output}`;
  return cardCall(callBlock('Bash', { command, description: 'Run command' }), resultBlock(body, { summary: exit === 0 ? 'exit 0' : 'error' }), { root: true });
}

function render(call: CardCall, open = false): HTMLElement {
  const resolved = resolveCard(call, NOW);
  if (!resolved) throw new Error('card was not resolved');
  const target = document.createElement('div');
  document.body.appendChild(target);
  const env: CardEnv = {
    open,
    onToggle: () => {},
    icon: null,
    folds: new FeedFolds(),
    load: async () => {
      throw new Error('unused');
    },
    now: NOW,
    working: false,
    links: null as unknown as CardEnv['links'],
    background: null,
    conversationId: '',
    requested: false
  };
  instances.push(
    mount(resolved.view.render as Parameters<typeof mount>[0], {
      target,
      props: { call, data: resolved.data, line: resolved.line, link: resolved.link, word: resolved.word, quiet: resolved.def.quiet, grows: false, env }
    })
  );
  flushSync();
  return target;
}

const clean = (node: Node | null | undefined): string => (node?.textContent ?? '').replace(/\s+/g, ' ').trim();
const summaries = (root: ParentNode): HTMLElement[] => Array.from(root.querySelectorAll<HTMLElement>('[data-role="execution-summary"]'));

function only(root: ParentNode): HTMLElement {
  const list = summaries(root);
  expect(list).toHaveLength(1);
  return list[0]!;
}

function count(root: ParentNode, key: string): string {
  return clean(root.querySelector(`[data-role="execution-count"][data-key="${key}"]`));
}

function parts(root: ParentNode): { key: string; value: string }[] {
  return Array.from(root.querySelectorAll<HTMLElement>('[data-role="execution-segment"]')).map((part) => ({
    key: part.dataset.key ?? '',
    value: part.dataset.value ?? ''
  }));
}

function failures(root: ParentNode): string[] {
  return Array.from(root.querySelectorAll<HTMLElement>('[data-role="execution-failure"]')).map((item) => clean(item));
}

function cause(root: ParentNode): string {
  return clean(root.querySelector('[data-role="execution-cause"]'));
}

function timing(root: ParentNode): string {
  return clean(root.querySelector('[data-role="execution-timing"]'));
}

describe('shell execution result summaries', () => {
  it('summarizes_wrapped_cargo_nextest_with_ansi_crlf_failures_and_keeps_raw_output', () => {
    const body = [
      '\x1b[31m        FAIL [   0.028s] (1/3) fixture tests::first\x1b[0m',
      "    thread 'tests::first' panicked at src/lib.rs:1:2:",
      '    assertion failed: left == right',
      '        FAIL [   0.028s] (2/3) fixture tests::second',
      "    thread 'tests::second' panicked at src/lib.rs:2:3:",
      '    assertion failed: expected green',
      '     Summary [   0.105s] 3 tests run: 1 passed, 2 failed'
    ].join('\r\n');
    const call = shellCall('/bin/bash -lc "cd /srv/proj && cargo nextest run --workspace"', body, 1);
    const summary = only(render(call));
    expect(summary.dataset.kind).toBe('tests');
    expect(summary.dataset.verdict).toBe('failure');
    expect(summary.dataset.tone).toBe('danger');
    expect(count(summary, 'tests')).toBe('Тесты: 3');
    expect(count(summary, 'passed')).toBe('Пройдено: 1');
    expect(count(summary, 'failed')).toBe('Провалено: 2');
    expect(summary.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label')).toContain('из 3');
    expect(parts(summary)).toEqual([
      { key: 'passed', value: '1' },
      { key: 'failed', value: '2' }
    ]);
    expect(failures(summary)).toEqual(['tests::first', 'tests::second']);
    expect(cause(summary)).toContain('assertion failed');
    expect(timing(summary)).toBe('Время: 0,1 с');

    const opened = render(call, true);
    const raw = clean(opened.querySelector('[data-role="card-fold"]'));
    expect(raw).toContain('Summary [');
    expect(raw).toContain('tests::second');
  });

  it('summarizes_cargo_test_counts_including_ignored_and_panic_cause', () => {
    const body = [
      'running 3 tests',
      'test tests::ok ... ok',
      'test tests::bad ... FAILED',
      'test tests::slow ... ignored',
      '',
      'failures:',
      '',
      '---- tests::bad stdout ----',
      "thread 'tests::bad' panicked at src/lib.rs:4:5:",
      'assertion `left == right` failed',
      '  left: 1',
      ' right: 2',
      '',
      'test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.10s'
    ].join('\n');
    const summary = only(render(shellCall('env CI=1 timeout 60 cargo test --workspace', body, 1)));
    expect(summary.dataset.kind).toBe('tests');
    expect(count(summary, 'tests')).toBe('Тесты: 3');
    expect(count(summary, 'passed')).toBe('Пройдено: 1');
    expect(count(summary, 'failed')).toBe('Провалено: 1');
    expect(count(summary, 'ignored')).toBe('Игнорировано: 1');
    expect(summary.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label')).toContain('из 3');
    expect(parts(summary)).toEqual([
      { key: 'passed', value: '1' },
      { key: 'failed', value: '1' },
      { key: 'ignored', value: '1' }
    ]);
    expect(failures(summary)).toEqual(['tests::bad']);
    expect(cause(summary)).toContain('assertion');
    expect(timing(summary)).toBe('Время: 0,1 с');
  });

  it('summarizes_pytest_passed_failed_skipped_and_short_failure_name', () => {
    const body = [
      '============================= test session starts =============================',
      'collected 4 items',
      '',
      'tests/test_a.py::test_one FAILED',
      'tests/test_a.py::test_skip SKIPPED',
      '',
      '=================================== FAILURES ===================================',
      '_____________________________ test_one ________________________________________',
      '    def test_one():',
      '>       assert 1 == 2',
      'E       assert 1 == 2',
      '',
      'FAILED tests/test_a.py::test_one - AssertionError: assert 1 == 2',
      '========================= 1 failed, 2 passed, 1 skipped in 0.50s ========================='
    ].join('\n');
    const summary = only(render(shellCall('python -m pytest tests', body, 1)));
    expect(summary.dataset.kind).toBe('tests');
    expect(summary.dataset.verdict).toBe('failure');
    expect(count(summary, 'tests')).toBe('Тесты: 4');
    expect(count(summary, 'passed')).toBe('Пройдено: 2');
    expect(count(summary, 'failed')).toBe('Провалено: 1');
    expect(count(summary, 'skipped')).toBe('Пропущено: 1');
    expect(summary.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label')).toContain('из 4');
    expect(parts(summary)).toEqual([
      { key: 'passed', value: '2' },
      { key: 'failed', value: '1' },
      { key: 'skipped', value: '1' }
    ]);
    expect(failures(summary)).toEqual(['test_a.py::test_one']);
    expect(cause(summary)).toContain('AssertionError');
    expect(timing(summary)).toBe('Время: 0,5 с');
  });

  it('distinguishes_vitest_test_files_from_tests_and_builds_truthful_segments', () => {
    const body = [
      ' ❯ src/b.test.ts (2 tests | 1 failed) 20ms',
      ' ✓ src/a.test.ts (3 tests) 12ms',
      ' FAIL  src/b.test.ts > calculator > adds numbers',
      '',
      ' Test Files  1 failed | 1 passed (2)',
      '      Tests  1 failed | 3 passed | 1 skipped (5)',
      '   Duration  0.50s'
    ].join('\n');
    const summary = only(render(shellCall('npx vitest run', body, 1)));
    expect(summary.dataset.kind).toBe('tests');
    expect(count(summary, 'files')).toBe('Файлы тестов: 2');
    expect(count(summary, 'tests')).toBe('Тесты: 5');
    expect(count(summary, 'passed')).toBe('Пройдено: 3');
    expect(count(summary, 'failed')).toBe('Провалено: 1');
    expect(count(summary, 'skipped')).toBe('Пропущено: 1');
    expect(summary.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label')).toContain('из 5');
    expect(parts(summary)).toEqual([
      { key: 'passed', value: '3' },
      { key: 'failed', value: '1' },
      { key: 'skipped', value: '1' }
    ]);
    expect(failures(summary)).toEqual(['adds numbers']);
    expect(timing(summary)).toBe('Время: 0,5 с');
  });

  it('summarizes_rust_and_typescript_compiler_diagnostics_without_paths', () => {
    const rust = [
      'warning: unused variable: `retries`',
      ' --> src/lib.rs:3:9',
      'error[E0425]: cannot find value `answer` in this scope',
      ' --> src/lib.rs:8:13',
      'error: could not compile `demo` (lib) due to 1 previous error'
    ].join('\r\n');
    const summary = only(render(shellCall('cargo check --workspace', `\x1b[31m${rust}\x1b[0m`, 1)));
    expect(summary.dataset.kind).toBe('diagnostics');
    expect(summary.dataset.verdict).toBe('failure');
    expect(count(summary, 'errors')).toBe('Ошибок: 1');
    expect(count(summary, 'warnings')).toBe('Предупреждений: 1');
    expect(cause(summary)).toContain('cannot find value `answer`');
    expect(clean(summary)).not.toContain('src/lib.rs');

    const typescript = [
      "src/app.ts(4,5): error TS2322: Type 'string' is not assignable to type 'number'.",
      "src/app.ts(8,1): warning TS6133: 'old' is declared but its value is never read."
    ].join('\n');
    const ts = only(render(shellCall('npx tsc --noEmit', typescript, 1)));
    expect(ts.dataset.kind).toBe('diagnostics');
    expect(count(ts, 'errors')).toBe('Ошибок: 1');
    expect(count(ts, 'warnings')).toBe('Предупреждений: 1');
    expect(cause(ts)).toContain('TS2322');
    expect(clean(ts)).not.toContain('src/app.ts');
  });

  it('summarizes_git_diff_stat_and_commit_footer_without_hashes', () => {
    const diff = [
      ' src/a.ts | 5 +++--',
      ' src/b.ts | 10 +++++++---',
      ' 2 files changed, 12 insertions(+), 3 deletions(-)'
    ].join('\n');
    const changes = only(render(shellCall('git diff --stat', diff, 0)));
    expect(changes.dataset.kind).toBe('changes');
    expect(count(changes, 'files')).toBe('Файлов: 2');
    expect(count(changes, 'insertions')).toBe('Добавлено: 12');
    expect(count(changes, 'deletions')).toBe('Удалено: 3');
    expect(changes.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label')).toContain('из 15');
    expect(parts(changes)).toEqual([
      { key: 'insertions', value: '12' },
      { key: 'deletions', value: '3' }
    ]);

    const commit = [
      '[main 1a2b3c4] Mock change',
      ' 2 files changed, 8 insertions(+), 1 deletion(-)',
      ' create mode 100644 src/a.ts'
    ].join('\n');
    const committed = only(render(shellCall('git commit -m "Mock change"', commit, 0)));
    expect(committed.dataset.kind).toBe('changes');
    expect(count(committed, 'files')).toBe('Файлов: 2');
    expect(count(committed, 'insertions')).toBe('Добавлено: 8');
    expect(count(committed, 'deletions')).toBe('Удалено: 1');
    expect(clean(committed)).not.toContain('1a2b3c4');
  });

  it('summarizes_git_status_short_counts_without_invented_line_totals', () => {
    const status = only(render(shellCall('git status --short', ' M src/a.ts\nM  src/b.ts\n?? docs/new.md', 0)));
    expect(status.dataset.kind).toBe('changes');
    expect(count(status, 'modified')).toBe('Изменено: 2');
    expect(count(status, 'untracked')).toBe('Без отслеживания: 1');
    expect(status.querySelector('[data-role="execution-segments"]')).toBeNull();
    expect(status.querySelector('[data-role="execution-count"][data-key="insertions"]')).toBeNull();
  });

  it('summarizes_docker_build_and_compose_without_image_hashes', () => {
    const build = [
      '#1 [internal] load build definition from Dockerfile',
      '#1 DONE 0.0s',
      '#7 [builder 2/4] RUN cargo build --release',
      '#7 DONE 1.5s',
      '#12 [stage 4/4] COPY --from=builder /app/demo /usr/local/bin/demo',
      '#12 DONE 0.5s',
      '#13 exporting to image',
      '#13 writing image sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
      '#13 DONE 0.1s'
    ].join('\n');
    const image = only(render(shellCall('docker build .', build, 0)));
    expect(image.dataset.kind).toBe('docker');
    expect(count(image, 'steps')).toBe('Шагов: 4');
    expect(clean(image)).not.toContain('sha256');
    expect(clean(image)).not.toContain('0123456789abcdef');

    const compose = [
      '[+] Running 3/3',
      ' ✔ Network demo_default  Created',
      ' ✔ Container demo-web-1  Started',
      ' ✔ Container demo-db-1   Started'
    ].join('\n');
    const stack = only(render(shellCall('docker compose up -d', compose, 0)));
    expect(stack.dataset.kind).toBe('docker');
    expect(count(stack, 'created')).toBe('Создано: 1');
    expect(count(stack, 'started')).toBe('Запущено: 2');
  });

  it('summarizes_npm_and_pip_install_counts', () => {
    const npm = [
      'added 123 packages, removed 2 packages, changed 1 package, and audited 124 packages in 1s',
      '',
      '10 packages are looking for funding',
      '  run `npm fund` for details',
      '',
      'found 0 vulnerabilities'
    ].join('\n');
    const install = only(render(shellCall('npm ci', npm, 0)));
    expect(install.dataset.kind).toBe('install');
    expect(count(install, 'added')).toBe('Добавлено: 123');
    expect(count(install, 'removed')).toBe('Удалено: 2');
    expect(count(install, 'changed')).toBe('Изменено: 1');
    expect(count(install, 'vulnerabilities')).toBe('Уязвимостей: 0');
    expect(install.dataset.verdict).toBe('success');

    const pip = only(render(shellCall('python -m pip install foo bar', 'Successfully installed foo-1.0 bar-2.0', 0)));
    expect(pip.dataset.kind).toBe('install');
    expect(count(pip, 'installed')).toBe('Установлено: 2');
  });

  it('ignores_echoed_file_and_unrelated_command_output_that_only_looks_like_a_summary', () => {
    const cases: [string, string][] = [
      ["echo 'Summary [ 0.105s] 3 tests run: 1 passed, 2 failed'", 'Summary [ 0.105s] 3 tests run: 1 passed, 2 failed'],
      ["sh -lc \"printf '%s\\n' 'Tests  3 passed (3)'\"", 'Tests  3 passed (3)'],
      ['cat report.txt', 'Test Files  1 passed (1)\n     Tests  3 passed (3)'],
      ['bash -lc "cat diff.log"', ' 2 files changed, 12 insertions(+), 3 deletions(-)'],
      ['cargo test --workspace', 'Tests  3 passed (3)'],
      ['git status --short', 'Tests  3 passed (3)']
    ];
    for (const [command, output] of cases) {
      const summaryList = summaries(render(shellCall(command, output, 0)));
      expect(summaryList).toHaveLength(0);
    }
  });

  it('deduplicates_repeated_tail_and_keeps_distinct_suites_unsummed', () => {
    const block = ['Test Files  1 passed (1)', '     Tests  3 passed (3)', '  Duration  0.20s'].join('\n');
    const repeated = only(render(shellCall('npx vitest run', `${block}\n${block}`, 0)));
    expect(count(repeated, 'tests')).toBe('Тесты: 3');

    const two = [
      '========================= 2 passed in 0.10s =========================',
      '',
      block
    ].join('\n');
    const root = render(shellCall('bash -lc "pytest && npx vitest run"', two, 0));
    const list = summaries(root);
    expect(list).toHaveLength(2);
    expect(list.map((item) => count(item, 'passed')).sort()).toEqual(['Пройдено: 2', 'Пройдено: 3']);
    expect(clean(root)).not.toContain('Пройдено: 5');
  });

  it('omits_proportional_segments_on_a_mismatched_denominator', () => {
    const summary = only(render(shellCall('npx vitest run', 'Test Files  1 passed (1)\n     Tests  3 passed (7)', 0)));
    expect(count(summary, 'passed')).toBe('Пройдено: 3');
    expect(summary.querySelector('[data-role="execution-segments"]')).toBeNull();
    expect(clean(summary)).not.toContain('из 7');
  });

  it('bounds_long_failure_names_and_causes', () => {
    const huge = [
      ` FAIL  src/b.test.ts > suite > ${'x'.repeat(5000)}`,
      '     Tests  1 failed (1)'
    ].join('\n');
    const summary = only(render(shellCall('npx vitest run', huge, 1)));
    const failureText = failures(summary).join(' ');
    expect(count(summary, 'failed')).toBe('Провалено: 1');
    expect(failureText.length).toBeLessThanOrEqual(120);
    expect(failureText).not.toContain('x'.repeat(200));
    expect(clean(summary).length).toBeLessThan(1200);
  });

  it('keeps_ordinary_compact_ui_without_evidence', () => {
    const target = render(shellCall('ls -la', 'total 4\n-rw-r--r-- 1 user group 0 README.md', 0));
    expect(summaries(target)).toHaveLength(0);
    expect(clean(target.querySelector('[data-role="shell-title"]'))).toBe('Run command');
    expect(target.querySelector('pre.code')?.getAttribute('aria-label')).toBe('Команда');
    expect(target.querySelector('pre.code')?.textContent).toContain('ls -la');
  });
});

describe('execution summary regressions', () => {
  it('does_not_attach_the_timing_of_an_unrelated_task_to_the_active_stage', () => {
    const result = inspectSummary('==> сборка\n    fake fixture: 77s\n    сборка: 4s\n', { succeeded: true });
    expect(result).toHaveLength(1);
    const stage = result.flatMap((item) => item.stages).find((item) => item.name === 'сборка');
    expect(stage?.durationMs).toBe(4000);
  });

  it('does_not_deduplicate_different_failures_just_because_their_timings_and_counts_coincide', () => {
    const suite = (label: string) => `test ${label} ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s`;
    const result = inspectSummary(`${suite('alpha')}\n${suite('beta')}`, { command: 'cargo test', failed: true });
    expect(result).toHaveLength(2);
    expect(result.flatMap((item) => item.failures)).toEqual(expect.arrayContaining(['alpha', 'beta']));
  });

  it('does_not_show_private_directories_in_a_compact_failure_explanation', () => {
    const result = inspectSummary('==> Проверка\nFATAL: could not read /srv/SYNTH_PRIVATE/fixtures/item.json\n', { failed: true });
    expect(result).toHaveLength(1);
    expect(JSON.stringify(result)).not.toContain('SYNTH_PRIVATE');
    const cause = result[0]?.cause ?? '';
    expect(cause).toContain('could not read');
    expect(cause).not.toContain('/srv/');
  });

  it('sanitizes_private_paths_in_stage_labels_and_failure_names', () => {
    const result = inspectSummary(
      '==> /srv/SYNTH_PRIVATE/build\n    /srv/SYNTH_PRIVATE/build: 2s\nFAIL  /srv/SYNTH_PRIVATE/a.test.ts > /srv/SYNTH_PRIVATE/case\n     Tests  1 failed (1)',
      { failed: true }
    );
    expect(result.length).toBeGreaterThan(0);
    expect(JSON.stringify(result)).not.toContain('SYNTH_PRIVATE');
  });

  it('labels_internally_clipped_output_as_incomplete_rather_than_green', () => {
    const result = inspectSummary(`${'ordinary line\n'.repeat(4100)}Summary [  0.101s] 4 tests run: 4 passed, 0 skipped`, { succeeded: true });
    expect(result).toHaveLength(1);
    expect(result[0]?.kind).toBe('tests');
    expect(result.some((item) => item.verdict === 'success')).toBe(false);
    expect(result.every((item) => item.incomplete)).toBe(true);
  });

  it('does_not_mark_a_truncated_tool_reply_successful', () => {
    const call = shellCall('cargo test', 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s', 0);
    call.result!.truncated = true;
    const root = render(call);
    const found = root.querySelector<HTMLElement>('[data-role="execution-summary"]');
    expect(found).not.toBeNull();
    expect(found?.hasAttribute('data-incomplete')).toBe(true);
    expect(found?.dataset.verdict).not.toBe('success');
    expect(root.querySelector('[data-role="execution-summary"][data-verdict="success"]')).toBeNull();
  });

  it('keeps_independent_equal_suites_separate_but_still_dedupes_adjacent_repeated_tail', () => {
    const pytest = '========================= 1 passed in 0.10s =========================';
    const vitest = 'Test Files  1 passed (1)\n     Tests  3 passed (3)\n  Duration  0.20s';
    const separate = inspectSummary(`${pytest}\n${vitest}\n${pytest}`, {
      command: 'bash -lc "pytest && npx vitest run && pytest"',
      succeeded: true
    });
    expect(separate).toHaveLength(3);
    const repeated = inspectSummary(`${vitest}\n${vitest}`, { command: 'npx vitest run', succeeded: true });
    expect(repeated).toHaveLength(1);
  });
});
