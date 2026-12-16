import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { parseExecutionSummaries as parentSummary } from '../../../../src/lib/timeline/cards/executionSummary';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { callBlock, hub, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-21T10:00:00Z');
const ID = '01a1b3b9-0000-7000-8000-00000000cc01';
const RUN = { machine: 'machine-b', workdir: '/srv/demo', shell: 'scripts/check.sh', title: 'Проверка', wait_seconds: 20 };
const PASSED = ['Test Files  1 passed (1)', '     Tests  3 passed (3)', '  Duration  0.50s'].join('\n');
const MIXED = [' FAIL  src/b.test.ts > calculator > adds numbers', 'Test Files  1 failed | 1 passed (2)', '     Tests  1 failed | 3 passed | 1 skipped (5)', '  Duration  0.50s'].join('\n');
const bytes = (text: string): number => new TextEncoder().encode(text).length;

let instances: ReturnType<typeof mount>[] = [];

afterEach(() => {
  for (const instance of instances) void unmount(instance);
  instances = [];
  document.body.textContent = '';
});

function jobRun(patch: Record<string, unknown> = {}): CardCall {
  const tail = typeof patch.output_tail === 'string' ? patch.output_tail : '';
  const answer = { job_id: ID, state: 'succeeded', machine: 'machine-b', exit_code: 0, duration_ms: 4200, output_tail: tail, output_bytes: bytes(tail), truncated: false, ...patch };
  return cardCall(callBlock('mcp__canterlot__job_run', RUN), resultBlock(hub(answer)), { root: true });
}

function jobStatus(patch: Record<string, unknown> = {}): CardCall {
  const tail = typeof patch.output_tail === 'string' ? patch.output_tail : '';
  const answer = { job_id: ID, state: 'succeeded', machine: 'machine-b', exit_code: 0, duration_ms: 4200, output_tail: tail, output_bytes: bytes(tail), truncated: false, ...patch };
  return cardCall(callBlock('mcp__canterlot__job_status', { job_id: ID }), resultBlock(hub(answer)), { root: true });
}

function jobLog(patch: Record<string, unknown> = {}): CardCall {
  const text = typeof patch.text === 'string' ? patch.text : '';
  const answer = {
    job_id: ID,
    state: 'running',
    source: 'tail',
    offset: 0,
    next_offset: bytes(text),
    total_bytes: bytes(text),
    eof: false,
    text,
    note: null,
    ...patch
  };
  return cardCall(callBlock('mcp__canterlot__job_log', { job_id: ID }), resultBlock(hub(answer)), { root: true });
}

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

function snapshot(root: ParentNode): Record<string, unknown> {
  return {
    kind: (root as HTMLElement).dataset.kind,
    verdict: (root as HTMLElement).dataset.verdict,
    tone: (root as HTMLElement).dataset.tone,
    counts: Array.from(root.querySelectorAll<HTMLElement>('[data-role="execution-count"]')).map((item) => clean(item)),
    segments: parts(root),
    segmentsLabel: root.querySelector('[data-role="execution-segments"]')?.getAttribute('aria-label') ?? '',
    failures: failures(root),
    cause: cause(root),
    timing: timing(root),
    incomplete: (root as HTMLElement).hasAttribute('data-incomplete')
  };
}

describe('job execution result summaries', () => {
  it('shares_identical_result_evidence_between_shell_job_run_status_and_log', () => {
    const shell = only(render(shellCall('npx vitest run', MIXED, 1)));
    const run = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: MIXED })));
    const status = only(render(jobStatus({ state: 'failed', exit_code: 1, output_tail: MIXED })));
    const log = only(render(jobLog({ state: 'failed', source: 'log', eof: true, offset: 0, next_offset: bytes(MIXED), total_bytes: bytes(MIXED), text: MIXED })));
    expect(snapshot(run)).toEqual(snapshot(shell));
    expect(snapshot(status)).toEqual(snapshot(shell));
    expect(snapshot(log)).toEqual(snapshot(shell));
    expect(count(run, 'files')).toBe('Файлы тестов: 2');
    expect(count(run, 'tests')).toBe('Тесты: 5');
    expect(parts(run)).toEqual([
      { key: 'passed', value: '3' },
      { key: 'failed', value: '1' },
      { key: 'skipped', value: '1' }
    ]);
    expect(failures(run)).toEqual(['adds numbers']);
    expect(timing(run)).toBe('Время: 0,5 с');

    const shellOk = only(render(shellCall('npx vitest run', PASSED, 0)));
    const jobOk = only(render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: PASSED })));
    expect(snapshot(jobOk)).toEqual(snapshot(shellOk));
    expect(jobOk.dataset.verdict).toBe('success');
    expect(count(jobOk, 'passed')).toBe('Пройдено: 3');
  });

  it('never_paints_success_from_passed_text_in_failed_or_later_failed_jobs', () => {
    const failed = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: PASSED })));
    expect(failed.dataset.verdict).toBe('failure');
    expect(failed.dataset.tone).toBe('danger');
    expect(failed.querySelector('[data-tone="success"]')).toBeNull();
    expect(count(failed, 'passed')).toBe('Пройдено: 3');

    const later = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: `${PASSED}\nerror: test run failed` })));
    expect(later.dataset.verdict).toBe('failure');
    expect(later.dataset.tone).toBe('danger');
    expect(later.querySelector('[data-tone="success"]')).toBeNull();
    expect(cause(later)).toContain('test run failed');
  });

  it('marks_only_fragments_as_incomplete_and_never_guesses_completion', () => {
    const truncated = only(
      render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: MIXED, output_bytes: bytes(MIXED) + 100, truncated: true }))
    );
    expect(truncated.hasAttribute('data-incomplete')).toBe(true);
    expect(clean(truncated)).toContain('по фрагменту');
    expect(truncated.dataset.verdict).not.toBe('success');
    expect(truncated.querySelector('[data-role="execution-segments"]')).toBeNull();
    expect(count(truncated, 'passed')).toBe('Пройдено: 3');

    const cut = render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: 'Test Files  1 passed (1)\n     Tests  3 pass', output_bytes: 999 }));
    expect(summaries(cut)).toHaveLength(0);

    const tail = only(
      render(jobLog({ state: 'running', text: MIXED, source: 'tail', eof: false, total_bytes: bytes(MIXED) + 50 }))
    );
    expect(tail.hasAttribute('data-incomplete')).toBe(true);
    expect(clean(tail)).toContain('по фрагменту');
    expect(tail.dataset.verdict).not.toBe('success');
    expect(tail.querySelector('[data-role="execution-segments"]')).toBeNull();

    const full = only(
      render(jobLog({ state: 'failed', source: 'log', eof: true, offset: 0, next_offset: bytes(MIXED), total_bytes: bytes(MIXED), text: MIXED }))
    );
    expect(full.hasAttribute('data-incomplete')).toBe(false);
    expect(full.querySelector('[data-role="execution-segments"]')).not.toBeNull();
  });

  it('shows_anchored_job_stages_with_measured_durations_and_visible_failure', () => {
    const log = [
      '==> fmt',
      '    fmt: 2s',
      '==> линт и тесты (параллельно)',
      '--- линт упал ---',
      'error: lint failed',
      '    линт и тесты: 45s'
    ].join('\n');
    const summary = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: log })));
    expect(summary.dataset.kind).toBe('stages');
    expect(summary.dataset.verdict).toBe('failure');
    expect(summary.querySelector('[data-role="execution-stages"]')).not.toBeNull();
    const stages = Array.from(summary.querySelectorAll<HTMLElement>('[data-role="execution-stage"]'));
    expect(stages).toHaveLength(2);
    expect(stages[0]!.dataset.state).toBe('done');
    expect(clean(stages[0])).toContain('fmt');
    expect(clean(stages[0])).toContain('2 с');
    expect(stages[1]!.dataset.state).toBe('failed');
    expect(clean(stages[1])).toContain('линт и тесты (параллельно)');
    expect(clean(stages[1])).toContain('45 с');
    expect(cause(summary)).toContain('lint failed');
    expect(clean(summary)).not.toContain('---');
  });

  it('keeps_install_lockfile_negative_fixture_and_earlier_ok_out_of_final_diagnosis', () => {
    const log = [
      '==> храповик флейковых паттернов',
      '    храповик флейковых паттернов: 1s',
      '==> реестр в лок-файлах',
      'fixture: package-lock.json resolved https://mirror.example.invalid/pkg?token=mock',
      'error: lockfile registry check failed'
    ].join('\n');
    const summary = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: log })));
    const stages = Array.from(summary.querySelectorAll<HTMLElement>('[data-role="execution-stage"]'));
    expect(stages).toHaveLength(2);
    expect(stages[0]!.dataset.state).toBe('done');
    expect(clean(stages[0])).toContain('1 с');
    expect(stages[1]!.dataset.state).toBe('failed');
    expect(stages[1]!.querySelector('[data-role="execution-stage-duration"]')).toBeNull();
    expect(cause(summary)).toBe('lockfile registry check failed');
    expect(clean(summary)).not.toContain('https://');
    expect(clean(summary)).not.toContain('mirror.example.invalid');
    expect(clean(summary)).not.toContain('token=mock');
    expect(clean(summary)).not.toContain('флейковых паттернов: 1 с');
  });

  it('does_not_fabricate_stages_from_arbitrary_duration_lines', () => {
    const target = render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: 'step: 3s\nok: done\n' }));
    expect(summaries(target)).toHaveLength(0);
  });

  it('keeps_unfinished_canceled_lost_and_offline_states_distinct_and_not_green', () => {
    const wordCases: [Record<string, unknown>, string][] = [
      [{ state: 'queued', exit_code: null, duration_ms: null, output_tail: '' }, 'в очереди'],
      [{ state: 'dispatched', exit_code: null, duration_ms: null, output_tail: '' }, 'передана машине'],
      [{ state: 'waiting_lease', exit_code: null, duration_ms: null, output_tail: '' }, 'ждёт очереди сборок'],
      [{ state: 'staging', exit_code: null, duration_ms: null, output_tail: '' }, 'подвозит код'],
      [{ state: 'running', exit_code: null, duration_ms: null, output_tail: '' }, 'идёт'],
      [{ state: 'running', exit_code: null, duration_ms: null, output_tail: '', cancel_requested: true }, 'отменяется'],
      [{ state: 'collecting', exit_code: null, duration_ms: null, output_tail: '' }, 'собирает результаты'],
      [{ state: 'succeeded', exit_code: 0, output_tail: '' }, 'готово'],
      [{ state: 'failed', exit_code: 2, output_tail: '' }, 'код 2'],
      [{ state: 'canceled', exit_code: null, output_tail: '' }, 'отменена'],
      [{ state: 'lost', exit_code: null, output_tail: '', late_report: { phase: 'finished', outcome: 'succeeded' } }, 'потеряна']
    ];
    for (const [patch, word] of wordCases) {
      const target = render(jobStatus(patch));
      expect(clean(target.querySelector('[data-role="card-state"]'))).toBe(word);
    }

    for (const state of ['queued', 'waiting_lease', 'staging', 'running', 'collecting']) {
      const target = render(jobRun({ state, exit_code: null, duration_ms: null, output_tail: MIXED }));
      const list = summaries(target);
      expect(list).toHaveLength(1);
      expect(list[0]!.hasAttribute('data-incomplete')).toBe(true);
      expect(clean(list[0])).toContain('по фрагменту');
      expect(list[0]!.dataset.verdict).not.toBe('success');
      expect(list[0]!.querySelector('[data-tone="success"]')).toBeNull();
    }

    for (const state of ['lost', 'timed_out', 'canceled']) {
      const patch: Record<string, unknown> = { state, exit_code: null, duration_ms: null, output_tail: MIXED };
      if (state === 'lost') patch.late_report = { phase: 'finished', outcome: 'succeeded' };
      const target = render(jobRun(patch));
      const list = summaries(target);
      expect(list).toHaveLength(1);
      expect(list[0]!.dataset.verdict).not.toBe('success');
      expect(list[0]!.querySelector('[data-tone="success"]')).toBeNull();
    }
  });

  it('shows_late_report_and_offline_notes_distinctly_without_green', () => {
    const late = render(jobStatus({ state: 'lost', exit_code: null, output_tail: PASSED, late_report: { phase: 'finished', state: 'succeeded', exit_code: 62 } }));
    expect(clean(late.querySelector('[data-role="card-state"]'))).toBe('потеряна');
    expect(clean(late)).toContain('после потери связи');
    expect(only(late).dataset.verdict).not.toBe('success');

    const offline = render(jobStatus({ state: 'running', exit_code: null, output_tail: PASSED, machine_offline: true }));
    expect(clean(offline.querySelector('[data-role="card-state"]'))).toBe('идёт');
    expect(clean(offline)).toContain('машина не на связи');
    expect(only(offline).dataset.verdict).not.toBe('success');
  });

  it('moves_from_staging_to_done_with_the_final_summary', () => {
    const staged = render(jobRun({ state: 'staging', exit_code: null, duration_ms: null, output_tail: PASSED }));
    expect(clean(staged.querySelector('[data-role="card-state"]'))).toBe('подвозит код');
    expect(only(staged).hasAttribute('data-incomplete')).toBe(true);
    expect(only(staged).dataset.verdict).not.toBe('success');

    const done = render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: PASSED }));
    expect(clean(done.querySelector('[data-role="card-state"]'))).toBe('готово');
    expect(only(done).hasAttribute('data-incomplete')).toBe(false);
    expect(only(done).dataset.verdict).toBe('success');
    expect(count(only(done), 'passed')).toBe('Пройдено: 3');
    expect(clean(done)).not.toContain('по фрагменту');
  });

  it('anchors_final_diagnosis_after_earlier_error_or_earlier_success', () => {
    const ok = only(render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: `error: transient fixture failure\n${PASSED}` })));
    expect(ok.dataset.verdict).toBe('success');
    expect(count(ok, 'passed')).toBe('Пройдено: 3');
    expect(clean(ok)).not.toContain('transient');

    const bad = only(render(jobRun({ state: 'failed', exit_code: 1, output_tail: `${PASSED}\nerror: test run failed` })));
    expect(bad.dataset.verdict).toBe('failure');
    expect(cause(bad)).toContain('test run failed');
    expect(bad.querySelector('[data-tone="success"]')).toBeNull();
  });

  it('keeps_output_detail_outputs_dir_copy_and_log_lookup_with_summary', () => {
    const longTail = [...Array.from({ length: 40 }, (_, index) => `line ${index + 1}`), 'Tests  3 passed (3)'].join('\n');
    const root = render(jobRun({ state: 'succeeded', exit_code: 0, output_tail: longTail, outputs_dir: '/srv/results/job-1', outputs_note: 'outputs truncated at the size cap' }), true);
    expect(only(root).dataset.kind).toBe('tests');
    expect(root.querySelector('[data-role="job-outputs-dir"]')?.textContent).toBe('/srv/results/job-1');
    expect(root.querySelector('[aria-label="Скопировать путь к результатам"]')).not.toBeNull();
    expect(clean(root)).toContain('Последние 30 из 41 строк');
    expect(clean(root.querySelector('[data-role="card-fold"]'))).toContain('Tests 3 passed (3)');
    expect(root.querySelector('[data-role="job-open"]')?.textContent).toBe('Открыть задачу');

    const logText = [...Array.from({ length: 40 }, (_, index) => `log ${index + 1}`), 'Tests  3 passed (3)'].join('\n');
    const logRoot = render(jobLog({ state: 'succeeded', text: logText, source: 'log', eof: true, note: 'full log expired' }), true);
    expect(logRoot.querySelector('[data-role="job-log-expired"]')).not.toBeNull();
    expect(Array.from(logRoot.querySelectorAll('a')).map((link) => clean(link))).toContain('Открыть задачу');
    expect(only(logRoot).dataset.kind).toBe('tests');
    expect(clean(logRoot)).toContain('Последние 30 из 41 строк');
  });

  it('bounds_long_stage_names_and_failure_text', () => {
    const longName = `этап ${'a'.repeat(300)}`;
    const log = [
      `==> ${longName}`,
      `    ${longName}: 3s`,
      ` FAIL  src/x.test.ts > suite > ${'b'.repeat(1000)}`,
      '      Tests  1 failed (1)'
    ].join('\n');
    const root = render(jobRun({ state: 'failed', exit_code: 1, output_tail: log }));
    const list = summaries(root);
    expect(list.length).toBeGreaterThan(0);
    for (const summary of list) {
      expect(clean(summary).length).toBeLessThan(1200);
      expect(clean(summary)).not.toContain('a'.repeat(200));
      expect(clean(summary)).not.toContain('b'.repeat(200));
    }
  });
});

describe('output evidence across complete and provisional jobs', () => {
  it('keeps_the_explicit_nextest_tests_run_total_separate_from_filtered_out_tests', () => {
    const result = parentSummary('     Summary [  12.345s] 17 tests run: 17 passed (1 slow), 4 skipped', { succeeded: true });
    expect(result).toHaveLength(1);
    expect(result[0]?.incomplete).toBe(false);
    expect(result[0]?.verdict).toBe('success');
    expect(result[0]?.counts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ key: 'tests', value: 17 }),
        expect.objectContaining({ key: 'skipped', value: 4 })
      ])
    );
  });

  it('does_not_count_skipped_tests_as_a_substitute_for_missing_executed_tests_in_nextest', () => {
    const result = parentSummary('Summary [  0.001s] 17 tests run: 13 passed, 4 skipped', { succeeded: true });
    expect(result).toHaveLength(1);
    expect(result[0]?.verdict).not.toBe('success');
    expect(result[0]?.segments).toEqual([]);
  });

  it('keeps_adjacent_cargo_reports_from_distinct_test_binaries_even_if_their_totals_and_time_are_the_same', () => {
    const suite = (name: string) =>
      `     Running tests/${name}.rs (target/debug/deps/${name}-abcd)\nrunning 1 test\ntest ${name} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s`;
    const result = parentSummary(`${suite('alpha')}\n\n${suite('beta')}`, { command: 'cargo test', succeeded: true });
    expect(result).toHaveLength(2);
  });

  it('does_not_copy_quoted_sensitive_values_into_compact_failure_text', () => {
    const result = parentSummary('==> Проверка\nFATAL: invalid settings: {"token":"SYNTH_MARKER"}\n', { failed: true });
    expect(result).toHaveLength(1);
    expect(JSON.stringify(result)).not.toContain('SYNTH_MARKER');
  });

  for (const kind of ['run', 'status', 'log', 'shell']) {
    it(`does_not_use_incomplete_native_evidence_for_${kind}`, () => {
      const call =
        kind === 'run'
          ? jobRun({ output_tail: PASSED })
          : kind === 'status'
            ? jobStatus({ output_tail: PASSED })
            : kind === 'log'
              ? jobLog({ state: 'succeeded', source: 'log', text: PASSED, eof: true })
              : shellCall('npx vitest run', PASSED);
      if (kind === 'run') call.result!.truncated = true;
      if (kind === 'status') call.result!.sawGap = true;
      if (kind === 'log') call.result!.revisionGap = true;
      if (kind === 'shell') call.result!.provisional = true;
      const found = only(render(call));
      expect(found.dataset.verdict).not.toBe('success');
      expect(found.hasAttribute('data-incomplete')).toBe(true);
      expect(parts(found)).toEqual([]);
    });
  }
});

describe('execution summary final counts and nested settings', () => {
  it('uses_only_executed_tests_in_a_mixed_nextest_bar', () => {
    const results = parentSummary('     Summary [   2.154s] 46 tests run: 41 passed, 5 failed, 3031 skipped', { failed: true });
    expect(results).toHaveLength(1);
    expect(results[0]?.verdict).toBe('failure');
    expect(results[0]?.incomplete).toBe(false);
    expect(results[0]?.segments.map((item) => [item.key, item.value])).toEqual([
      ['passed', 41],
      ['failed', 5]
    ]);
    expect(results[0]?.counts.find((item) => item.key === 'skipped')?.value).toBe(3031);
  });

  const sensitiveCases: [string, string][] = [
    ['plain assignment after diagnostic label', 'invalid settings: API_TOKEN=SYNTH_MARKER'],
    ['nested configuration', 'invalid settings: {"settings":{"clientSecret":"SYNTH_MARKER"}}'],
    ['quoted compound key', 'invalid settings: {"access_token":"SYNTH_MARKER"}'],
    ['command flag', 'invalid option --api-key "SYNTH_MARKER"']
  ];
  for (const [label, message] of sensitiveCases) {
    it(`does_not_promote_sensitive_values_into_the_cause_${label.replaceAll(' ', '_')}`, () => {
      const results = parentSummary(`==> Проверка\nFATAL: ${message}\n`, { failed: true });
      expect(results).toHaveLength(1);
      expect(results[0]?.verdict).toBe('failure');
      expect(JSON.stringify(results)).not.toContain('SYNTH_MARKER');
    });
  }
});

describe('execution diagnostic compatibility', () => {
  it('keeps_masking_quoted_values_following_a_sensitive_label_without_an_equals_sign', () => {
    const results = parentSummary('==> Проверка\nFATAL: invalid token "SYNTH_MARKER"\n', { failed: true });
    expect(results).toHaveLength(1);
    expect(results[0]?.verdict).toBe('failure');
    expect(JSON.stringify(results)).not.toContain('SYNTH_MARKER');
  });

  it('retains_the_benign_quoted_diagnostic', () => {
    const results = parentSummary('==> Проверка\nFATAL: invalid setting "retry_count"\n', { failed: true });
    expect(results[0]?.cause).toContain('retry_count');
  });
});
