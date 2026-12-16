import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { ForgejoData } from '../../../../src/lib/timeline/cards/defs/forgejo';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { CardCall, CardEnv } from '../../../../src/lib/timeline/cards/types';
import { callBlock, hub, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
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
    conversationId: 'conv-forgejo',
    requested: false
  };
}

function card(call: CardCall): { resolved: NonNullable<ReturnType<typeof resolveCard>>; data: ForgejoData } {
  const resolved = resolveCard(call, NOW);
  expect(resolved, call.id).not.toBeNull();
  if (!resolved) throw new Error('card did not resolve');
  return { resolved, data: resolved.data as ForgejoData };
}

function render(call: CardCall, open = false): HTMLElement {
  if (instance) {
    void unmount(instance);
    instance = undefined;
  }
  document.body.textContent = '';
  const { resolved, data } = card(call);
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(resolved.view.render as Parameters<typeof mount>[0], {
    target,
    props: { call, data, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: resolved.def.quiet, env: env(open) }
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

const RUN_DETAIL = {
  workflow_run: {
    id: 901,
    index_in_repo: 128,
    workflow_id: '.forgejo/workflows/ci.yml',
    status: 'failure',
    prettyref: 'main',
    duration: 252_000_000_000,
    html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128',
    jobs: [
      { id: 801, name: 'unit', stage: 'test', status: 'success', duration: 60_000_000_000, html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128/jobs/801' },
      { id: 802, name: 'e2e', stage: 'test', status: 'failure', duration: 120_000_000_000, html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128/jobs/802' },
      { id: 803, name: 'release', stage: 'deploy', status: 'skipped', html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128/jobs/803' }
    ]
  }
};

const PR_DETAIL = {
  pull_request: {
    id: 9001,
    number: 42,
    index: 42,
    title: 'Карточки ленты',
    state: 'open',
    draft: true,
    mergeable: true,
    head: { ref: 'feature/cards' },
    base: { ref: 'main' },
    additions: 12,
    deletions: 4,
    changed_files: 3,
    html_url: 'https://forgejo.example/owner/canterlot/pulls/42'
  }
};

describe('forgejo run and job pipeline detail', () => {
  it('shows_single_run_detail_with_stages_jobs_durations_and_links', () => {
    const call = cardCall(
      callBlock('mcp__forgejo__get_workflow_run', { owner: 'owner', repo: 'canterlot', run_id: 901 }),
      resultBlock(hub(RUN_DETAIL)),
      { root: true }
    );
    const { resolved } = card(call);
    expect(resolved.line).toBe('CI owner/canterlot · запуск #128: сбой');
    const target = render(call);

    expect(textOf(target, 'ci-status')).toContain('сбой');
    expect(textOf(target, 'forgejo-rows')).toContain('ci');
    const runLink = el(target, '[data-role="forgejo-rows"] a');
    expect(runLink.getAttribute('href')).toBe('https://forgejo.example/owner/canterlot/actions/runs/128');
    expect(runLink.getAttribute('target')).toBe('_blank');
    expect(textOf(target, 'ci-took')).toContain('4 мин');

    const stages = target.querySelectorAll('[data-role="pipeline-stage"]');
    expect(stages).toHaveLength(2);
    const test = stages[0]!;
    expect(test.textContent).toContain('test');
    expect(textOf(test, 'pipeline-stage-status')).toContain('сбой');
    const testJobs = test.querySelectorAll('[data-role="pipeline-job"]');
    expect(testJobs).toHaveLength(2);
    expect(testJobs[0]!.textContent).toContain('unit');
    expect(textOf(testJobs[0]!, 'pipeline-job-status')).toContain('успех');
    expect(textOf(testJobs[0]!, 'pipeline-job-took')).toContain('1 мин');
    expect(el(testJobs[0]!, 'a').getAttribute('href')).toBe('https://forgejo.example/owner/canterlot/actions/runs/128/jobs/801');
    expect(textOf(testJobs[1]!, 'pipeline-job-status')).toContain('сбой');
    expect(textOf(testJobs[1]!, 'pipeline-job-took')).toContain('2 мин');

    const deploy = stages[1]!;
    expect(deploy.textContent).toContain('deploy');
    expect(textOf(deploy, 'pipeline-stage-status')).toContain('пропущен');
  });

  it('groups_action_run_jobs_with_stages_retries_unknowns_and_partial_total', () => {
    const answer = {
      total_count: 8,
      jobs: [
        { id: 1, name: 'unit', stage: 'test', status: 'success', duration: 30_000_000_000, html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128/jobs/1' },
        { id: 2, name: 'unit', stage: 'test', status: 'failure', duration: 45_000_000_000, html_url: 'https://forgejo.example/owner/canterlot/actions/runs/128/jobs/2' },
        { id: 3, name: 'e2e', stage: 'e2e', status: 'skipped' },
        { id: 4, name: 'deploy', stage: 'deploy', status: 'mystery' },
        { id: 5, name: 'incomplete', stage: 'deploy' }
      ]
    };
    const call = cardCall(
      callBlock('mcp__forgejo__list_action_run_jobs', { owner: 'owner', repo: 'canterlot', run_id: 901 }),
      resultBlock(JSON.stringify(answer)),
      { root: true }
    );
    const { resolved } = card(call);
    expect(resolved.line).toBe('CI owner/canterlot · задания запуска 901: 8 · показаны 5');
    const target = render(call);

    expect(target.querySelector('[data-role="pipeline"]')).not.toBeNull();
    const stages = target.querySelectorAll('[data-role="pipeline-stage"]');
    expect(stages).toHaveLength(3);
    const jobs = target.querySelectorAll('[data-role="pipeline-job"]');
    expect(jobs).toHaveLength(5);
    expect(jobs[0]!.textContent).toContain('unit');
    expect(jobs[1]!.textContent).toContain('unit');
    expect(textOf(jobs[0]!, 'pipeline-job-status')).toContain('успех');
    expect(textOf(jobs[1]!, 'pipeline-job-status')).toContain('сбой');
    expect(textOf(jobs[0]!, 'pipeline-job-took')).toContain('30 с');
    expect(textOf(jobs[1]!, 'pipeline-job-took')).toContain('45 с');
    expect(target.textContent).toContain('пропущен');
    expect(target.textContent).toContain('mystery');
    const deploy = [...stages].find((stage) => stage.textContent?.includes('deploy'))!;
    expect(textOf(deploy, 'pipeline-stage-status')).not.toContain('успех');
    expect(textOf(target, 'forgejo-partial')).toContain('5');
    expect(textOf(target, 'forgejo-partial')).toContain('8');
  });
});

describe('forgejo completed status and ambiguous totals', () => {
  it('does_not_treat_completed_without_conclusion_as_success_and_marks_partial_runs', () => {
    const answer = {
      total_count: 6,
      workflow_runs: [
        { id: 1, index_in_repo: 10, workflow_id: 'ci.yml', status: 'completed', conclusion: null, prettyref: 'main' },
        { id: 2, index_in_repo: 11, workflow_id: 'ci.yml', status: 'completed', conclusion: 'success', prettyref: 'main' },
        { id: 3, index_in_repo: 12, workflow_id: 'ci.yml', status: 'mystery', prettyref: 'dev' },
        { id: 4, index_in_repo: 13, workflow_id: 'ci.yml', status: 'skipped', prettyref: 'docs' }
      ]
    };
    const call = cardCall(
      callBlock('mcp__forgejo__list_workflow_runs', { owner: 'owner', repo: 'canterlot' }),
      resultBlock(JSON.stringify(answer)),
      { root: true }
    );
    const { resolved } = card(call);
    expect(resolved.line).toBe('CI owner/canterlot · запуски: 6 · показаны 4');
    const target = render(call);

    const rows = target.querySelectorAll('[data-role="forgejo-rows"] li');
    expect(rows).toHaveLength(4);
    expect(rows[0]!.textContent ?? '').toContain('completed');
    expect(rows[0]!.textContent ?? '').not.toContain('успех');
    expect(rows[1]!.textContent ?? '').toContain('успех');
    expect(rows[2]!.textContent ?? '').toContain('mystery');
    expect(rows[2]!.textContent ?? '').not.toContain('успех');
    expect(rows[3]!.textContent ?? '').toContain('пропущен');
    expect(textOf(target, 'forgejo-partial')).toContain('4');
    expect(textOf(target, 'forgejo-partial')).toContain('6');
  });

  it('keeps_unknown_totals_truthful_for_paged_and_contradictory_envelopes', () => {
    const run = { id: 1, index_in_repo: 10, workflow_id: 'ci.yml', status: 'success', prettyref: 'main' };
    const paged = cardCall(
      callBlock('mcp__forgejo__list_workflow_runs', { owner: 'o', repo: 'r' }),
      resultBlock(JSON.stringify({ workflow_runs: [run, { ...run, id: 2, index_in_repo: 11 }], has_more: true })),
      { root: true }
    );
    const pagedCard = card(paged);
    expect(pagedCard.resolved.line).toContain('показаны 2');
    expect(pagedCard.resolved.line).not.toContain('запуски: 2');
    const pagedTarget = render(paged);
    expect(textOf(pagedTarget, 'forgejo-partial')).toContain('неизвестно');

    const contradictory = cardCall(
      callBlock('mcp__forgejo__list_workflow_runs', { owner: 'o', repo: 'r' }),
      resultBlock(JSON.stringify({ workflow_runs: [run], total_count: 0 })),
      { root: true }
    );
    const contradictoryCard = card(contradictory);
    expect(contradictoryCard.resolved.line).not.toContain(': 0');
    expect(contradictoryCard.resolved.line).toContain('показаны 1');
    const contradictoryTarget = render(contradictory);
    expect(textOf(contradictoryTarget, 'forgejo-partial')).toContain('неизвестно');
  });
});

describe('forgejo pull requests, files and diffs', () => {
  it('shows_pull_request_branches_state_draft_merge_status_changes_and_link', () => {
    const call = cardCall(
      callBlock('mcp__forgejo__get_pull_request_by_index', { owner: 'owner', repo: 'canterlot', index: 42 }),
      resultBlock(hub(PR_DETAIL)),
      { root: true }
    );
    const { resolved } = card(call);
    expect(resolved.line).toBe('Forgejo owner/canterlot · запрос #42: черновик');
    const target = render(call);

    expect(target.querySelector('[data-role="forgejo-pr"]')).not.toBeNull();
    expect(textOf(target, 'forgejo-pr-branches')).toContain('feature/cards → main');
    expect(textOf(target, 'forgejo-pr-state')).toContain('открыт');
    expect(textOf(target, 'forgejo-pr-draft')).toContain('черновик');
    expect(textOf(target, 'forgejo-pr-merge')).toContain('можно слить');
    const changes = textOf(target, 'forgejo-changes');
    expect(changes).toContain('+12');
    expect(changes).toContain('−4');
    expect(changes).toContain('файл');
    expect(changes).toContain('3');
    expect(target.querySelector('[data-role="forgejo-partial"]')).toBeNull();
    const link = el(target, '[data-role="forgejo-pr"] a, [data-role="forgejo-rows"] a');
    expect(link.getAttribute('href')).toBe('https://forgejo.example/owner/canterlot/pulls/42');
    expect(link.getAttribute('target')).toBe('_blank');
    expect(link.getAttribute('rel')).toContain('noopener');

    const plain = { number: 43, index: 43, title: 'Без статистики', state: 'open', head: { ref: 'x' }, base: { ref: 'main' } };
    const plainCall = cardCall(
      callBlock('mcp__forgejo__get_pull_request_by_index', { owner: 'owner', repo: 'canterlot', index: 43 }),
      resultBlock(JSON.stringify(plain)),
      { root: true }
    );
    expect(card(plainCall).resolved.line).toBe('Forgejo owner/canterlot · запрос #43: открыт');
    const plainTarget = render(plainCall);
    expect(plainTarget.querySelector('[data-role="forgejo-pr-merge"]')).toBeNull();
    expect(plainTarget.querySelector('[data-role="forgejo-changes"]')).toBeNull();
    expect(plainTarget.querySelector('[data-role="forgejo-pr-draft"]')).toBeNull();
    expect(plainTarget.textContent ?? '').not.toContain('+0');
    expect(plainTarget.textContent ?? '').not.toContain('−0');
  });

  it('lists_pulls_with_partial_total_and_shows_files_and_raw_diff_changes', () => {
    const pulls = {
      total_count: 7,
      pulls: [
        { number: 1, index: 1, title: 'Готово', state: 'closed', merged: true, head: { ref: 'done' }, base: { ref: 'main' }, html_url: 'https://forgejo.example/o/r/pulls/1' },
        { number: 2, index: 2, title: 'Черновик', state: 'open', draft: true, head: { ref: 'wip' }, base: { ref: 'main' } }
      ]
    };
    const listCall = made('mcp__forgejo__list_repo_pull_requests', { owner: 'owner', repo: 'canterlot' }, JSON.stringify(pulls));
    expect(card(listCall).resolved.line).toBe('Forgejo owner/canterlot · запросы: 7 · показаны 2');
    const listTarget = render(listCall);
    const rows = listTarget.querySelectorAll('[data-role="forgejo-rows"] li');
    expect(rows).toHaveLength(2);
    expect(rows[0]!.textContent ?? '').toContain('слит');
    expect(rows[0]!.textContent ?? '').toContain('done → main');
    expect(rows[1]!.textContent ?? '').toContain('черновик');
    expect(textOf(listTarget, 'forgejo-partial')).toContain('2');
    expect(textOf(listTarget, 'forgejo-partial')).toContain('7');

    const files = {
      total_count: 5,
      files: [
        { filename: 'a.ts', additions: 5, deletions: 2 },
        { filename: 'b.ts', additions: 1, deletions: 0 }
      ]
    };
    const filesCall = made('mcp__forgejo__list_pull_request_files', { owner: 'owner', repo: 'canterlot', index: 42 }, JSON.stringify(files));
    const filesCard = card(filesCall);
    expect(filesCard.resolved.line).toContain('#42');
    expect(filesCard.resolved.line).toContain('показаны 2');
    const filesTarget = render(filesCall);
    expect(textOf(filesTarget, 'forgejo-changes')).toContain('+6');
    expect(textOf(filesTarget, 'forgejo-changes')).toContain('−2');
    expect(textOf(filesTarget, 'forgejo-partial')).toContain('2');
    expect(textOf(filesTarget, 'forgejo-partial')).toContain('5');

    const partialStats = {
      files: [{ filename: 'a.ts', additions: 2, deletions: 1 }, { filename: 'b.ts' }]
    };
    const partialStatsTarget = render(
      made('mcp__forgejo__list_pull_request_files', { owner: 'owner', repo: 'canterlot', index: 42 }, JSON.stringify(partialStats))
    );
    expect(textOf(partialStatsTarget, 'forgejo-partial')).toContain('статистик');

    const diff = [
      'diff --git a/src/a.ts b/src/a.ts',
      '--- a/src/a.ts',
      '+++ b/src/a.ts',
      '@@ -1,2 +1,3 @@',
      ' context',
      '-old',
      '+new',
      '+added',
      'diff --git a/src/b.ts b/src/b.ts',
      '--- a/src/b.ts',
      '+++ b/src/b.ts',
      '@@ -1 +0,0 @@',
      '-removed'
    ].join('\n');
    const diffCall = cardCall(
      callBlock('mcp__forgejo__get_pull_request_diff', { owner: 'owner', repo: 'canterlot', index: 42 }),
      resultBlock(diff),
      { root: true }
    );
    const diffCard = card(diffCall);
    expect(diffCard.resolved.line).toContain('#42');
    expect(diffCard.resolved.line).toContain('+2');
    expect(diffCard.resolved.line).toContain('−2');
    const diffTarget = render(diffCall);
    expect(textOf(diffTarget, 'forgejo-changes')).toContain('+2');
    expect(textOf(diffTarget, 'forgejo-changes')).toContain('−2');
    expect(textOf(diffTarget, 'forgejo-changes')).toContain('2');
    const opened = render(diffCall, true);
    expect(el(opened, '[data-role="card-raw"]').textContent ?? '').toContain('diff --git a/src/a.ts');
  });

  it('bounds_big_titles_and_large_diffs_and_keeps_unsafe_links_as_text', () => {
    const longTitle = `Очень длинный заголовок ${'x'.repeat(5000)}TAIL_TITLE_MARKER`;
    const bigDiff = [
      'diff --git a/big.txt b/big.txt',
      '--- a/big.txt',
      '+++ b/big.txt',
      '@@ -0,0 +1,400 @@',
      ...Array.from({ length: 400 }, (_, index) => `+line ${index}`)
    ].join('\n');
    const pr = {
      number: 44,
      index: 44,
      title: longTitle,
      state: 'open',
      head: { ref: 'long' },
      base: { ref: 'main' },
      html_url: 'javascript:alert(1)'
    };
    const prCall = made('mcp__forgejo__get_pull_request_by_index', { owner: 'owner', repo: 'canterlot', index: 44 }, JSON.stringify(pr));
    const prCard = card(prCall);
    expect(prCard.resolved.line.length).toBeLessThan(160);
    expect(prCard.resolved.line).not.toContain('TAIL_TITLE_MARKER');
    const prTarget = render(prCall);
    expect(prTarget.textContent ?? '').not.toContain('TAIL_TITLE_MARKER');
    expect(prTarget.querySelector('a[href^="javascript"]')).toBeNull();
    expect(prTarget.querySelector('[data-role="forgejo-pr"] a')).toBeNull();

    const diffCall = made('mcp__forgejo__get_pull_request_diff', { owner: 'owner', repo: 'canterlot', index: 44 }, bigDiff);
    const diffCard = card(diffCall);
    expect(diffCard.resolved.line).toContain('+400');
    const diffTarget = render(diffCall);
    expect(textOf(diffTarget, 'forgejo-changes')).toContain('+400');
    expect((diffTarget.textContent ?? '').length).toBeLessThan(20000);
  });

  it('shows_errors_and_unreadable_pull_answers_without_fabricating_data', () => {
    const errorCall = failed('mcp__forgejo__get_pull_request_by_index', { owner: 'owner', repo: 'canterlot', index: 42 }, 'API error: 404');
    const errorCard = card(errorCall);
    expect(errorCard.resolved.line).toBe('Forgejo owner/canterlot · запрос #42');
    expect(errorCard.resolved.word).toMatchObject({ word: 'ошибка' });
    const errorTarget = render(errorCall);
    expect(textOf(errorTarget, 'forgejo-error')).toContain('API error');
    expect(errorTarget.querySelector('[data-role="forgejo-changes"]')).toBeNull();

    const garbageCall = made('mcp__forgejo__list_repo_pull_requests', { owner: 'owner', repo: 'canterlot' }, 'API call completed');
    const garbageCard = card(garbageCall);
    expect(garbageCard.resolved.line).toBe('Forgejo owner/canterlot · запросы');
    const garbageTarget = render(garbageCall);
    expect(garbageTarget.querySelector('[data-role="forgejo-rows"]')).toBeNull();
    expect(garbageTarget.textContent ?? '').not.toContain('файл');
  });
});
