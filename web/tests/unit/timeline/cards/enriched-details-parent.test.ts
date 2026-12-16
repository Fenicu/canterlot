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
    conversationId: 'conv-parent-cases',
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

describe('partial CI and public details', () => {
  for (const [tool, input] of [
    ['mcp__GitLab__get_pipeline_jobs', { project_id: 'group/demo', pipeline_id: 42 }],
    ['mcp__forgejo__list_action_run_jobs', { owner: 'demo', repo: 'sample', run_id: 42 }]
  ] as const) {
    const job = { id: 1, name: 'lint', stage: 'test', status: 'success' };
    it(`${tool} does not claim the entire stage succeeded after only one of three jobs`, () => {
      const target = render(made(tool, input, JSON.stringify({ total_count: 3, jobs: [job] })));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(textOf(target, 'pipeline-job-status')).toContain('успех');
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
    });
    it(`${tool} omits userinfo, query and fragment in job links`, () => {
      const link = 'https://demo:SYNTH_MARKER@code.example/ci/1?filter=SYNTH_MARKER#SYNTH_MARKER';
      const target = render(made(tool, input, JSON.stringify({ jobs: [{ ...job, web_url: link, html_url: link }] })));
      const row = el(target, '[data-role="pipeline-job"]');
      const anchors = [...row.querySelectorAll('a')];
      expect(anchors.length, tool).toBeGreaterThan(0);
      for (const a of anchors) expect(a.getAttribute('href'), tool).toBe('https://code.example/ci/1');
      expect(row.textContent).not.toContain('SYNTH_MARKER');
    });
  }

  it('does not expose URL metadata in a collapsed documentation example', () => {
    const call = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'routing' },
      ['## Example', '```ts', "const url = 'https://docs.example/x?q=SYNTH_MARKER';", '```'].join('\n')
    );
    const target = render(call);
    expect(target.textContent).not.toContain('SYNTH_MARKER');
    expect(target.querySelector('[data-role="context7-example-note"]')).not.toBeNull();
    const opened = render(call, true);
    expect(textOf(opened, 'card-raw')).toContain('SYNTH_MARKER');
  });

  it('does not attribute source from the next section to a prior example', () => {
    const call = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'routing' },
      ['## One', '```ts', 'first();', '```', '## Two', 'Source: https://docs.example/two', '```ts', 'second();', '```'].join('\n')
    );
    const examples = render(call).querySelectorAll('[data-role="context7-example"]');
    expect(examples).toHaveLength(2);
    expect(examples[0]!.textContent).not.toContain('docs.example/two');
    expect(examples[1]!.textContent).toContain('docs.example/two');
  });

  it('ignores metadata inside code blocks and keeps outside metadata separate', () => {
    const inside = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'routing' },
      ['## One', '```ts', 'Version: 9.9.9', 'Code Snippets: 99', 'Source: https://inside.example/x', '```'].join('\n')
    );
    const insideTarget = render(inside);
    expect(insideTarget.querySelector('[data-role="context7-version"]')).toBeNull();
    expect(insideTarget.querySelector('[data-role="context7-snippet-total"]')).toBeNull();
    expect(insideTarget.querySelector('[data-role="context7-example-source"]')).toBeNull();

    const outside = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', version: '2', query: 'routing' },
      ['Version: 2.4.0', '## One', '```ts', 'code();', '```'].join('\n')
    );
    const outsideTarget = render(outside);
    expect(textOf(outsideTarget, 'context7-version')).toContain('2.4.0');
    expect(outsideTarget.querySelector('[data-role="context7-snippet-total"]')).toBeNull();
  });

  it('keeps source within one section and marks partial receipts without inventing counts', () => {
    const sameSection = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'routing' },
      ['## One', '```ts', 'first();', '```', 'Source: https://docs.example/one', '## Two', '```ts', 'second();', '```', 'Source: https://docs.example/two'].join('\n')
    );
    const examples = render(sameSection).querySelectorAll('[data-role="context7-example"]');
    expect(examples).toHaveLength(2);
    expect(examples[0]!.textContent).toContain('docs.example/one');
    expect(examples[0]!.textContent).not.toContain('docs.example/two');
    expect(examples[1]!.textContent).toContain('docs.example/two');

    const partialCall = cardCall(
      callBlock('mcp__context7__query-docs', { libraryId: '/demo/sample', query: 'routing' }),
      resultBlock(['## One', '```ts', 'code();', '```'].join('\n'), { truncated: true }),
      { root: true }
    );
    const partialTarget = render(partialCall);
    expect(partialTarget.querySelector('[data-role="context7-example-count"]')).toBeNull();
  });

  it('does_not_aggregate_success_from_partial_nested_job_lists', () => {
    const gitlab = render(
      made(
        'mcp__GitLab__get_pipeline',
        { project_id: 'group/demo', pipeline_id: 42 },
        JSON.stringify({
          id: 42,
          status: 'running',
          total_count: 3,
          stages: [{ name: 'test', jobs: [{ id: 1, name: 'lint', stage: 'test', status: 'success' }] }]
        })
      )
    );
    expect(gitlab.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
    expect(textOf(gitlab, 'pipeline-job-status')).toContain('успех');
    expect(gitlab.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();

    const forgejo = render(
      made(
        'mcp__forgejo__get_workflow_run',
        { owner: 'demo', repo: 'sample', run_id: 42 },
        JSON.stringify({
          workflow_run: {
            id: 42,
            index_in_repo: 42,
            workflow_id: 'ci.yml',
            status: 'running',
            total_count: 3,
            stages: [{ name: 'test', jobs: [{ id: 1, name: 'lint', stage: 'test', status: 'success' }] }]
          }
        })
      )
    );
    expect(forgejo.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
    expect(textOf(forgejo, 'pipeline-job-status')).toContain('успех');
    expect(forgejo.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
  });

  it('does_not_aggregate_success_from_internally_capped_job_lists', () => {
    const jobs = Array.from({ length: 201 }, (_, index) => ({ id: index + 1, name: `job ${index + 1}`, stage: 'test', status: 'success' }));
    for (const [tool, input] of [
      ['mcp__GitLab__get_pipeline_jobs', { project_id: 'group/demo', pipeline_id: 42 }],
      ['mcp__forgejo__list_action_run_jobs', { owner: 'demo', repo: 'sample', run_id: 42 }]
    ] as const) {
      const target = render(made(tool, input, JSON.stringify({ jobs })));
      const rendered = target.querySelectorAll('[data-role="pipeline-job"]').length;
      expect(rendered, tool).toBeGreaterThan(0);
      expect(rendered, tool).toBeLessThanOrEqual(200);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]'), tool).toBeNull();
    }
  });
});


describe('stage identity and receipt completeness', () => {
  for (const [tool, single, input] of [
    ['mcp__GitLab__get_pipeline_jobs', 'mcp__GitLab__get_pipeline', { project_id: 'group/demo', pipeline_id: 42 }],
    ['mcp__forgejo__list_action_run_jobs', 'mcp__forgejo__get_workflow_run', { owner: 'demo', repo: 'sample', run_id: 42 }]
  ] as const) {
    const job = { id: 1, name: 'lint', stage: 'test', status: 'success' };
    it(`${tool} does not use a truncated native result to infer stage success`, () => {
      const target = render(cardCall(callBlock(tool, input), resultBlock(JSON.stringify({ jobs: [job] }), { truncated: true }), { root: true }));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
    it(`${single} respects stage-local pagination even without a top-level count`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', total_count: 3, has_more: true, jobs: [job] }] };
      const target = render(made(single, input, JSON.stringify(single.includes('forgejo') ? { workflow_run: main } : main)));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
    it(`${tool} does not group distinct stage identities by clipped display labels`, () => {
      const prefix = 'test'.repeat(60);
      const target = render(made(tool, input, JSON.stringify({ jobs: [{ ...job, stage: prefix + 'a' }, { ...job, id: 2, name: 'build', stage: prefix + 'b', status: 'failed' }] })));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(2);
      expect(target.querySelectorAll('[data-role="pipeline-stage"]')).toHaveLength(2);
    });
    it(`${tool} respects the stage cap for flat lists and signals incomplete display`, () => {
      const jobs = Array.from({ length: 65 }, (_, i) => ({ ...job, id: i + 1, stage: 'stage-' + i }));
      const target = render(made(tool, input, JSON.stringify({ jobs })));
      const stages = target.querySelectorAll('[data-role="pipeline-stage"]');
      expect(stages.length).toBeGreaterThan(0);
      expect(stages.length).toBeLessThanOrEqual(64);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
  }
  for (const snippet of ['const settings = {"token":"SYNTH_MARKER"};', 'const headers = {Authorization: "Bearer SYNTH_MARKER"};']) {
    it(`keeps quoted configuration values out of the documentation preview: ${snippet.slice(0, 14)}`, () => {
      const call = made('mcp__context7__query-docs', { libraryId: '/demo/sample', query: 'setup' }, ['## Example', '```ts', snippet, '```'].join('\n'));
      const target = render(call);
      expect(target.textContent).not.toContain('SYNTH_MARKER');
      expect(textOf(render(call, true), 'card-raw')).toContain('SYNTH_MARKER');
    });
  }
});

describe('additional positive and completeness controls', () => {
  for (const [tool, input] of [
    ['mcp__GitLab__get_pipeline_jobs', { project_id: 'group/demo', pipeline_id: 42 }],
    ['mcp__forgejo__list_action_run_jobs', { owner: 'demo', repo: 'sample', run_id: 4 }]
  ] as const) {
    const job = { id: 1, name: 'lint', stage: 'test', status: 'success' };
    it(`${tool} keeps a complete one-job stage successful`, () => {
      const target = render(made(tool, input, JSON.stringify({ total_count: 1, jobs: [job] })));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).not.toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).toBeNull();
    });
    it(`${tool} does not let a failed duplicate job id hide behind success`, () => {
      const target = render(
        made(tool, input, JSON.stringify({
          jobs: [
            { id: 1, name: 'lint', stage: 'test', status: 'success' },
            { id: 1, name: 'lint', stage: 'test', status: 'failed' }
          ]
        }))
      );
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(2);
      expect(target.textContent).toContain('сбой');
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
    });
    it(`${tool} separates the unnamed stage from a stage named задания`, () => {
      const target = render(
        made(tool, input, JSON.stringify({
          jobs: [
            { id: 1, name: 'named', stage: 'задания', status: 'success' },
            { id: 2, name: 'anonymous', status: 'success' }
          ]
        }))
      );
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(2);
      expect(target.querySelectorAll('[data-role="pipeline-stage"]')).toHaveLength(2);
    });
  }

  it('keeps multiline and unparseable-sensitive documentation snippets out of preview', () => {
    const multiline = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'setup' },
      ['## Example', '```ts', 'const settings = {', '  "token": "SYNTH_MARKER"', '};', '```'].join('\n')
    );
    const multilineTarget = render(multiline);
    expect(multilineTarget.textContent).not.toContain('SYNTH_MARKER');
    expect(multilineTarget.querySelector('[data-role="context7-example-note"]')).not.toBeNull();
    expect(textOf(render(multiline, true), 'card-raw')).toContain('SYNTH_MARKER');

    const badUrl = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'setup' },
      ['## Example', '```ts', "const url = 'https://[SYNTH_MARKER/';", '```'].join('\n')
    );
    const badTarget = render(badUrl);
    expect(badTarget.textContent).not.toContain('SYNTH_MARKER');
    expect(badTarget.querySelector('[data-role="context7-example-note"]')).not.toBeNull();
    expect(textOf(render(badUrl, true), 'card-raw')).toContain('SYNTH_MARKER');
  });

  it('hides documentation counts and marks the card when native result is incomplete', () => {
    const call = cardCall(
      callBlock('mcp__context7__query-docs', { libraryId: '/demo/sample', query: 'setup' }),
      resultBlock(['Version: 2.4.0', 'Code Snippets: 1234', '## Example', '```ts', 'code();', '```'].join('\n'), { sawGap: true }),
      { root: true }
    );
    const target = render(call);
    expect(target.querySelector('[data-role="context7-example-count"]')).toBeNull();
    expect(target.querySelector('[data-role="context7-snippet-total"]')).toBeNull();
    expect(target.querySelector('[data-role="context7-incomplete"]')).not.toBeNull();
    expect(textOf(target, 'context7-incomplete')).toContain('неполн');
  });

  it('marks changes as partial when the native result is incomplete', () => {
    const gitlab = cardCall(
      callBlock('mcp__GitLab__get_merge_request', { project_id: 'group/demo', merge_request_iid: 7 }),
      resultBlock(
        JSON.stringify({
          iid: 7,
          title: 'x',
          state: 'opened',
          source_branch: 'a',
          target_branch: 'main',
          changes_count: '1',
          changes: [{ old_path: 'a', new_path: 'a', diff: '@@ -1 +1 @@\n-a\n+b\n' }]
        }),
        { truncated: true }
      ),
      { root: true }
    );
    const gitlabTarget = render(gitlab);
    expect(gitlabTarget.querySelector('[data-role="gitlab-partial"]')).not.toBeNull();
    expect(textOf(gitlabTarget, 'gitlab-partial')).toContain('неполн');

    const forgejo = cardCall(
      callBlock('mcp__forgejo__get_pull_request_by_index', { owner: 'demo', repo: 'sample', index: 7 }),
      resultBlock(
        JSON.stringify({
          number: 7,
          index: 7,
          title: 'x',
          state: 'open',
          head: { ref: 'a' },
          base: { ref: 'main' },
          additions: 2,
          deletions: 1,
          changed_files: 1
        }),
        { sawGap: true }
      ),
      { root: true }
    );
    const forgejoTarget = render(forgejo);
    expect(forgejoTarget.querySelector('[data-role="forgejo-partial"]')).not.toBeNull();
    expect(textOf(forgejoTarget, 'forgejo-partial')).toContain('неполн');
  });
});


describe('stage result and documentation preview consistency', () => {
  for (const [tool, input] of [
    ['mcp__GitLab__get_pipeline', { project_id: 'group/demo', pipeline_id: 42 }],
    ['mcp__forgejo__get_workflow_run', { owner: 'demo', repo: 'sample', run_id: 42 }]
  ] as const) {
    for (const [label, meta] of [['explicit failure', { status: 'failed' }], ['partial receipt', { partial: true }]] as const) {
      it(`${tool} does not promote a single successful job over ${label} on the containing stage`, () => {
        const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', ...meta, jobs: [{ id: 1, name: 'lint', stage: 'test', status: 'success' }] }] };
        const target = render(made(tool, input, JSON.stringify(tool.includes('forgejo') ? { workflow_run: main } : main)));
        expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
        expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
        if (label === 'explicit failure') expect(textOf(target, 'pipeline-stage-status')).toContain('сбой');
        else expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
      });
    }
  }
  for (const field of ['access_token', 'clientSecret', 'API_TOKEN']) {
    it(`omits the value of ${field} in a convenience snippet`, () => {
      const output = ['## Configuration', '```json', `{"${field}":"SYNTH_MARKER"}`, '```'].join('\n');
      const call = made('mcp__context7__query-docs', { libraryId: '/demo/sample', query: 'setup' }, output);
      const target = render(call);
      expect(target.textContent).not.toContain('SYNTH_MARKER');
      expect(textOf(render(call, true), 'card-raw')).toContain('SYNTH_MARKER');
    });
  }
});

describe('stage result positive controls', () => {
  const job = { id: 1, name: 'lint', stage: 'test', status: 'success' };
  const providers = [
    ['mcp__GitLab__get_pipeline', { project_id: 'group/demo', pipeline_id: 42 }],
    ['mcp__forgejo__get_workflow_run', { owner: 'demo', repo: 'sample', run_id: 42 }]
  ] as const;
  const outputFor = (tool: string, main: unknown): string => JSON.stringify(tool.includes('forgejo') ? { workflow_run: main } : main);

  for (const [tool, input] of providers) {
    it(`${tool} keeps an explicitly successful complete stage successful`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'success', stages: [{ name: 'test', status: 'success', jobs: [job] }] };
      const target = render(made(tool, input, outputFor(tool, main)));
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).not.toBeNull();
      expect(textOf(target, 'pipeline-stage-status')).toContain('успех');
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).toBeNull();
    });
    it(`${tool} does not promote explicit success over a failing child`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', status: 'success', jobs: [{ ...job, status: 'failed' }] }] };
      const target = render(made(tool, input, outputFor(tool, main)));
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(textOf(target, 'pipeline-stage-status')).toContain('сбой');
      expect(textOf(target, 'pipeline-job-status')).toContain('сбой');
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
    it(`${tool} respects explicit conclusion failure over status success`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', status: 'success', conclusion: 'failure', jobs: [job] }] };
      const target = render(made(tool, input, outputFor(tool, main)));
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(textOf(target, 'pipeline-stage-status')).toContain('сбой');
    });
    it(`${tool} does not promote explicit success when stage is partial`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', status: 'success', partial: true, jobs: [job] }] };
      const target = render(made(tool, input, outputFor(tool, main)));
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
    it(`${tool} does not share success across empty or absent nested jobs with flat jobs`, () => {
      const main = { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test' }], jobs: [job] };
      const target = render(made(tool, input, outputFor(tool, main)));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
      expect(target.querySelector('[data-role="pipeline-stage-partial"]')).not.toBeNull();
    });
  }

  it('keeps Forgejo completed without conclusion unknown but accepts an explicit successful conclusion', () => {
    const input = { owner: 'demo', repo: 'sample', run_id: 42 };
    const main = (extra: Record<string, unknown>): unknown => ({
      workflow_run: { id: 42, index_in_repo: 42, workflow_id: 'ci.yml', status: 'running', stages: [{ name: 'test', status: 'completed', ...extra, jobs: [job] }] }
    });
    const unknownTarget = render(made('mcp__forgejo__get_workflow_run', input, JSON.stringify(main({}))));
    expect(unknownTarget.querySelector('[data-role="pipeline-stage"][data-status="success"]')).toBeNull();
    const successTarget = render(made('mcp__forgejo__get_workflow_run', input, JSON.stringify(main({ conclusion: 'success' }))));
    expect(successTarget.querySelector('[data-role="pipeline-stage"][data-status="success"]')).not.toBeNull();
  });

  it('keeps an outer partial list flag from promoting a stage to success', () => {
    for (const [tool, input] of [
      ['mcp__GitLab__get_pipeline_jobs', { project_id: 'group/demo', pipeline_id: 42 }],
      ['mcp__forgejo__list_action_run_jobs', { owner: 'demo', repo: 'sample', run_id: 42 }]
    ] as const) {
      const target = render(made(tool, input, JSON.stringify({ partial: true, jobs: [job] })));
      expect(target.querySelectorAll('[data-role="pipeline-job"]')).toHaveLength(1);
      expect(target.querySelector('[data-role="pipeline-stage"][data-status="success"]'), tool).toBeNull();
    }
  });

  it('keeps normal useful documentation code snippets visible', () => {
    const call = made(
      'mcp__context7__query-docs',
      { libraryId: '/demo/sample', query: 'routing' },
      ['## Routing', '```ts', "const route = makeRoute('/home');", '```'].join('\n')
    );
    const target = render(call);
    expect(textOf(target, 'context7-example-code')).toContain("makeRoute('/home')");
    expect(target.querySelector('[data-role="context7-example-note"]')).toBeNull();
  });
});
