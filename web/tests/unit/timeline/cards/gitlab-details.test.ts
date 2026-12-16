import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import type { GitlabData } from '../../../../src/lib/timeline/cards/defs/gitlab';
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
    conversationId: 'conv-gitlab',
    requested: false
  };
}

function card(call: CardCall): { resolved: NonNullable<ReturnType<typeof resolveCard>>; data: GitlabData } {
  const resolved = resolveCard(call, NOW);
  expect(resolved, call.id).not.toBeNull();
  if (!resolved) throw new Error('card did not resolve');
  return { resolved, data: resolved.data as GitlabData };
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

const PIPELINE_DETAIL = {
  id: 501,
  status: 'failed',
  ref: 'main',
  duration: 240,
  web_url: 'https://gitlab.example/group/proj/-/pipelines/501',
  jobs: [
    { id: 7001, name: 'compile', stage: 'build', status: 'success', duration: 30, web_url: 'https://gitlab.example/group/proj/-/jobs/7001' },
    { id: 7002, name: 'unit', stage: 'test', status: 'failed', duration: 90, web_url: 'https://gitlab.example/group/proj/-/jobs/7002' },
    { id: 7003, name: 'lint', stage: 'test', status: 'skipped', duration: 5, web_url: 'https://gitlab.example/group/proj/-/jobs/7003' }
  ]
};

describe('gitlab enriched pipeline detail', () => {
  it('shows_labeled_stages_jobs_outcomes_durations_and_relevant_links', () => {
    const call = made('mcp__GitLab__get_pipeline', { project_id: 'group/proj', pipeline_id: 501 }, JSON.stringify(PIPELINE_DETAIL));
    expect(card(call).resolved.line).toBe('GitLab group/proj · запуск #501: сбой');
    const target = render(call);

    expect(target.querySelector('[data-role="pipeline"]')).not.toBeNull();
    const stages = target.querySelectorAll('[data-role="pipeline-stage"]');
    expect(stages).toHaveLength(2);
    expect(textOf(target, 'gitlab-took')).toBe('4 мин');
    const pipelineLink = el(target, '[data-role="gitlab-rows"] a');
    expect(pipelineLink.getAttribute('href')).toBe('https://gitlab.example/group/proj/-/pipelines/501');
    expect(pipelineLink.getAttribute('target')).toBe('_blank');
    expect(pipelineLink.getAttribute('rel')).toContain('noopener');

    const build = stages[0]!;
    expect(build.textContent).toContain('build');
    expect(textOf(build, 'pipeline-stage-status')).toContain('успех');
    const compile = build.querySelector('[data-role="pipeline-job"]')!;
    expect(compile.textContent).toContain('compile');
    expect(textOf(compile, 'pipeline-job-status')).toContain('успех');
    expect(textOf(compile, 'pipeline-job-took')).toContain('30 с');
    expect(el(compile, 'a').getAttribute('href')).toBe('https://gitlab.example/group/proj/-/jobs/7001');

    const test = stages[1]!;
    expect(test.textContent).toContain('test');
    expect(textOf(test, 'pipeline-stage-status')).toContain('сбой');
    const jobs = test.querySelectorAll('[data-role="pipeline-job"]');
    expect(jobs).toHaveLength(2);
    expect(jobs[0]!.textContent).toContain('unit');
    expect(textOf(jobs[0]!, 'pipeline-job-status')).toContain('сбой');
    expect(textOf(jobs[0]!, 'pipeline-job-took')).toContain('1 мин');
    expect(jobs[1]!.textContent).toContain('lint');
    expect(textOf(jobs[1]!, 'pipeline-job-status')).toContain('пропущен');
  });

  it('does_not_claim_stage_success_with_unknown_or_incomplete_jobs', () => {
    const detail = {
      id: 502,
      status: 'success',
      ref: 'main',
      jobs: [
        { id: 1, name: 'unit', stage: 'test', status: 'success', duration: 10 },
        { id: 2, name: 'smoke', stage: 'test', status: 'mystery', duration: 5 },
        { id: 3, name: 'deploy', stage: 'deploy' }
      ]
    };
    const target = render(made('mcp__GitLab__get_pipeline', { project_id: 'group/proj', pipeline_id: 502 }, JSON.stringify(detail)));
    const stages = target.querySelectorAll('[data-role="pipeline-stage"]');
    expect(stages).toHaveLength(2);
    const test = stages[0]!;
    expect(test.textContent).toContain('mystery');
    expect(textOf(test, 'pipeline-stage-status')).not.toContain('успех');
    expect(textOf(stages[1]!, 'pipeline-stage-status')).not.toContain('успех');
  });

  it('keeps_retried_jobs_separate_in_their_stage', () => {
    const detail = {
      id: 503,
      status: 'failed',
      ref: 'main',
      jobs: [
        { id: 11, name: 'unit', stage: 'test', status: 'failed', duration: 40 },
        { id: 12, name: 'unit', stage: 'test', status: 'success', duration: 35 }
      ]
    };
    const target = render(made('mcp__GitLab__get_pipeline', { project_id: 'group/proj', pipeline_id: 503 }, JSON.stringify(detail)));
    const jobs = target.querySelectorAll('[data-role="pipeline-job"]');
    expect(jobs).toHaveLength(2);
    const statuses = [...jobs].map((job) => textOf(job, 'pipeline-job-status'));
    expect(statuses.some((word) => word.includes('сбой'))).toBe(true);
    expect(statuses.some((word) => word.includes('успех'))).toBe(true);
    expect(jobs[0]!.textContent).toContain('unit');
    expect(jobs[1]!.textContent).toContain('unit');
  });

  it('groups_jobs_of_one_pipeline_but_not_independent_list_jobs', () => {
    const getJobs = made('mcp__GitLab__get_pipeline_jobs', { project_id: 'group/proj', pipeline_id: 501 }, JSON.stringify(PIPELINE_DETAIL.jobs));
    const grouped = render(getJobs);
    expect(grouped.querySelector('[data-role="pipeline"]')).not.toBeNull();
    expect(grouped.querySelectorAll('[data-role="pipeline-stage"]')).toHaveLength(2);

    const listJobs = [
      { id: 1, name: 'unit', stage: 'test', status: 'success', pipeline: { id: 501 } },
      { id: 2, name: 'unit', stage: 'test', status: 'failed', pipeline: { id: 502 } }
    ];
    const independent = render(made('mcp__GitLab__list_jobs', { project_id: 'group/proj' }, JSON.stringify(listJobs)));
    expect(independent.querySelector('[data-role="pipeline"]')).toBeNull();
    expect(independent.querySelectorAll('[data-role="gitlab-rows"] li')).toHaveLength(2);
  });

  it('reads_wrapped_pipeline_envelopes_and_refuses_unsafe_job_links', () => {
    const detail = {
      data: {
        id: 504,
        status: 'failed',
        ref: 'main',
        jobs: [
          { id: 21, name: 'unsafe', stage: 'check', status: 'failed', web_url: 'javascript:alert(1)' },
          { id: 22, name: 'safe', stage: 'check', status: 'success', web_url: 'https://code.example/group/proj/-/jobs/22' }
        ]
      }
    };
    const call = cardCall(
      callBlock('mcp__GitLab__get_pipeline', { project_id: 'group/proj', pipeline_id: 504 }),
      resultBlock(hub(detail)),
      { root: true }
    );
    const target = render(call);
    expect(target.querySelector('[data-role="pipeline"]')).not.toBeNull();
    const jobs = target.querySelectorAll('[data-role="pipeline-job"]');
    expect(jobs).toHaveLength(2);
    const anchors = [...target.querySelectorAll('[data-role="pipeline-job"] a')];
    expect(anchors.some((link) => link.getAttribute('href') === 'https://code.example/group/proj/-/jobs/22')).toBe(true);
    expect(anchors.every((link) => !(link.getAttribute('href') ?? '').startsWith('javascript:'))).toBe(true);
  });
});

describe('gitlab partial lists and merges', () => {
  it('does_not_present_independent_pipelines_as_stages_and_marks_partial_or_ambiguous_totals', () => {
    const two = [
      { id: 501, status: 'failed', ref: 'main' },
      { id: 502, status: 'running', ref: 'cards' }
    ];
    const paged = cardCall(
      callBlock('mcp__GitLab__list_pipelines', { project_id: 'group/proj' }),
      resultBlock(JSON.stringify({ pipelines: two, total: 7, has_more: true })),
      { root: true }
    );
    const pagedCard = card(paged);
    expect(pagedCard.resolved.line).toContain('7');
    expect(pagedCard.resolved.line).toContain('показаны 2');
    const pagedTarget = render(paged);
    expect(pagedTarget.querySelector('[data-role="pipeline"]')).toBeNull();
    expect(pagedTarget.querySelectorAll('[data-role="gitlab-rows"] li')).toHaveLength(2);
    expect(textOf(pagedTarget, 'gitlab-partial')).toContain('2');
    expect(textOf(pagedTarget, 'gitlab-partial')).toContain('7');

    const ambiguous = cardCall(
      callBlock('mcp__GitLab__list_pipelines', { project_id: 'group/proj' }),
      resultBlock(JSON.stringify({ pipelines: two, total: 0 })),
      { root: true }
    );
    const ambiguousResolved = card(ambiguous).resolved;
    expect(ambiguousResolved.line).not.toContain(': 0');
    expect(ambiguousResolved.line).toContain('показаны 2');
    const ambiguousTarget = render(ambiguous);
    expect(textOf(ambiguousTarget, 'gitlab-partial')).toContain('показаны 2');
    expect(textOf(ambiguousTarget, 'gitlab-partial')).toContain('неизвестно');
  });

  it('shows_rich_merge_request_detail_with_draft_state_merge_status_and_complete_changes', () => {
    const merge = {
      iid: 7,
      title: 'Карточки ленты',
      state: 'opened',
      draft: true,
      source_branch: 'cards',
      target_branch: 'main',
      merge_status: 'can_be_merged',
      changes_count: '2',
      web_url: 'https://code.example/group/proj/-/merge_requests/7',
      changes: [
        { old_path: 'a.ts', new_path: 'a.ts', diff: '@@ -1,2 +1,3 @@\n context\n-old\n+new\n+added\n' },
        { old_path: 'b.ts', new_path: 'b.ts', diff: '@@ -1 +1 @@\n context\n' }
      ]
    };
    const call = made('mcp__GitLab__get_merge_request', { project_id: 'group/proj', merge_request_iid: 7 }, JSON.stringify(merge));
    const { resolved } = card(call);
    expect(resolved.line).toBe('GitLab group/proj · запрос !7: черновик');
    const target = render(call);

    expect(target.querySelector('[data-role="gitlab-mr"]')).not.toBeNull();
    expect(textOf(target, 'gitlab-mr-branches')).toContain('cards → main');
    expect(textOf(target, 'gitlab-mr-state')).toContain('открыт');
    expect(textOf(target, 'gitlab-mr-draft')).toContain('черновик');
    expect(textOf(target, 'gitlab-mr-merge')).toContain('можно слить');
    const changes = textOf(target, 'gitlab-changes');
    expect(changes).toContain('+2');
    expect(changes).toContain('−1');
    expect(changes).toContain('файл');
    expect(changes).toContain('2');
    expect(target.querySelector('[data-role="gitlab-partial"]')).toBeNull();
    const link = el(target, '[data-role="gitlab-rows"] a');
    expect(link.getAttribute('href')).toBe('https://code.example/group/proj/-/merge_requests/7');
    expect(link.getAttribute('target')).toBe('_blank');

    const plain = {
      iid: 8,
      title: 'Без статистики',
      state: 'opened',
      source_branch: 'plain',
      target_branch: 'main'
    };
    const plainCall = made('mcp__GitLab__get_merge_request', { project_id: 'group/proj', merge_request_iid: 8 }, JSON.stringify(plain));
    expect(card(plainCall).resolved.line).toBe('GitLab group/proj · запрос !8: открыт');
    const plainTarget = render(plainCall);
    expect(plainTarget.querySelector('[data-role="gitlab-mr-merge"]')).toBeNull();
    expect(plainTarget.querySelector('[data-role="gitlab-changes"]')).toBeNull();
    expect(plainTarget.querySelector('[data-role="gitlab-mr-draft"]')).toBeNull();
    const plainText = plainTarget.textContent ?? '';
    expect(plainText).not.toContain('можно слить');
    expect(plainText).not.toContain('+0');
    expect(plainText).not.toContain('−0');
  });

  it('handles_partial_changes_missing_stats_and_unknown_merge_status_without_fabricating', () => {
    const partial = {
      iid: 9,
      title: 'Частичный список',
      state: 'opened',
      source_branch: 'part',
      target_branch: 'main',
      merge_status: 'some_future_state',
      changes_count: '5+',
      changes: [{ old_path: 'a.ts', new_path: 'a.ts', diff: '@@ -1 +1,2 @@\n-old\n+new\n+extra\n' }]
    };
    const partialCall = made('mcp__GitLab__get_merge_request', { project_id: 'group/proj', merge_request_iid: 9 }, JSON.stringify(partial));
    const partialTarget = render(partialCall);
    expect(textOf(partialTarget, 'gitlab-changes')).toContain('+2');
    expect(textOf(partialTarget, 'gitlab-changes')).toContain('−1');
    expect(textOf(partialTarget, 'gitlab-changes')).toContain('5+');
    expect(textOf(partialTarget, 'gitlab-partial')).toContain('5+');
    expect(textOf(partialTarget, 'gitlab-mr-merge')).toContain('some_future_state');
    expect(textOf(partialTarget, 'gitlab-mr-merge')).not.toContain('можно слить');

    const noStats = {
      iid: 10,
      title: 'Без строк',
      state: 'opened',
      source_branch: 'nostats',
      target_branch: 'main',
      changes: [{ old_path: 'a.ts', new_path: 'a.ts' }]
    };
    const noStatsTarget = render(made('mcp__GitLab__get_merge_request', { project_id: 'group/proj', merge_request_iid: 10 }, JSON.stringify(noStats)));
    const changes = textOf(noStatsTarget, 'gitlab-changes');
    expect(changes).toContain('файл');
    expect(changes).not.toContain('+0');
    expect(changes).not.toContain('−0');
  });
});
