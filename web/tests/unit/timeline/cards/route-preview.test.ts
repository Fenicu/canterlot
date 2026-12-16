import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { PlanModel } from '../../../../src/lib/stores/plan.svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import type { CardCall, CardEnv, SessionFacts } from '../../../../src/lib/timeline/cards/types';
import { callBlock, hub, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const ME = '01a1b3b9-0000-7000-8000-00000000aa01';
const CHILD = '01a1b3b9-406e-7682-a3db-31c68b993844';

const plan = new PlanModel();
const items = new SvelteMap<string, Record<string, unknown>>();
const machines = new Map<string, unknown>();
const runtime = { list: { items, plan, deleted: new Set<string>(), routingRevision: 0 }, machines: { items: machines } };

vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => runtime }));
vi.mock('#lib/routing/titles.svelte.js', () => ({ routingTitles: { ensure: () => undefined, title: (key: string) => key } }));

const { resolveCard } = await import('../../../../src/lib/timeline/cards/registry');

const mounts: ReturnType<typeof mount>[] = [];

afterEach(() => {
  for (const instance of mounts) void unmount(instance);
  mounts.length = 0;
  document.body.textContent = '';
  items.clear();
  machines.clear();
  plan.clear();
});

function flat(target: ParentNode): string {
  return (target.textContent ?? '').replace(/\s+/g, ' ').trim();
}

function role(target: ParentNode, name: string): HTMLElement | null {
  return target.querySelector<HTMLElement>(`[data-role="${name}"]`);
}

function must(target: ParentNode, name: string): HTMLElement {
  const found = role(target, name);
  expect(found, `data-role="${name}"`).not.toBeNull();
  return found!;
}

function mountCard(call: CardCall, opts: { open?: boolean } = {}) {
  const resolved = resolveCard(call, NOW);
  expect(resolved, `${call.id} resolves`).not.toBeNull();
  const target = document.createElement('div');
  document.body.appendChild(target);
  const folds = new FeedFolds();
  const env = {
    open: opts.open ?? false,
    onToggle: () => {},
    load: async () => {
      throw new Error('unused');
    },
    now: NOW,
    working: call.state === 'running',
    links: {} as never,
    background: null,
    conversationId: call.conversationId,
    folds,
    icon: null,
    requested: false
  } as unknown as CardEnv;
  const instance = mount(resolved!.view.render as Parameters<typeof mount>[0], {
    target,
    props: {
      call,
      data: resolved!.data,
      line: resolved!.line,
      link: resolved!.link,
      word: resolved!.word,
      grows: false,
      quiet: resolved!.def.quiet,
      env
    }
  });
  flushSync();
  mounts.push(instance);
  return { target, resolved: resolved!, folds };
}

function failed(input: unknown, output: string): CardCall {
  return cardCall(callBlock('mcp__canterlot__route_preview', input), resultBlock(output, { summary: 'error' }), { root: true });
}

function session(id: string): SessionFacts | null {
  const row = items.get(id);
  if (!row) return null;
  const activity = row.activity as { state?: string } | null | undefined;
  const harness = row.harness as { id?: string } | null | undefined;
  return {
    id,
    title: String(row.title ?? ''),
    state: activity?.state ?? '',
    accepted: Boolean(row.accepted),
    harness: harness?.id ?? '',
    model: String(row.model ?? '')
  };
}

describe('route_preview visual comparison', () => {
  it('shows_task_level_chosen_alternative_verdicts_and_reasons_in_russian_as_a_forecast_only', () => {
    const answer = hub({
      decision: {
        policy_revision: 51,
        task_type: 'bugfix',
        level: 'high',
        harness: 'opencode',
        model: 'opencode-go/deepseek-v4.1-flash',
        effort: 'high',
        preset: 'Исполнитель',
        nudge: { max_nudges: 2 },
        watchdog_minutes: 90,
        expected_minutes: 90,
        considered: [
          { harness: 'claude_code', model: 'opus[1m]', verdict: 'limits_over', reason: 'claude weekly 83% > 80%' },
          { harness: 'codex', model: 'gpt-6.1-sol', verdict: 'skipped', reason: 'not available on this machine' },
          { harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', verdict: 'chosen', reason: '' }
        ]
      },
      machine: { free_disk_gb: 72, load_per_core: 0.6, mem_available_gb: 41, observed_at: '2026-11-07T10:00:00Z', stale: false },
      guard: { stale: false, blocked: false, detail: null, violations: [] },
      hint: 'Read-only preview; to start the session, call session_spawn with route.'
    });
    const call = made('mcp__canterlot__route_preview', { task_type: 'bugfix', level: 'high' }, answer);
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Маршрут «bugfix»: deepseek-v4.1-flash · высокое');
    const preview = must(target, 'route-preview');
    const task = flat(must(preview, 'route-task'));
    expect(task).toContain('bugfix');
    expect(task).toContain('высокое');
    const chosen = flat(must(preview, 'route-chosen'));
    expect(chosen).toContain('OpenCode');
    expect(chosen).toContain('deepseek-v4.1-flash');
    expect(chosen).toContain('высокое');
    const note = flat(must(preview, 'route-note'));
    expect(note).toContain('Только прогноз');
    expect(note).toContain('не запускается');

    const alternatives = must(preview, 'route-alternatives');
    const candidates = [...alternatives.querySelectorAll<HTMLElement>('[data-role="route-candidate"]')];
    expect(candidates).toHaveLength(2);
    expect(flat(candidates[0]!)).toContain('Claude');
    expect(flat(candidates[0]!)).toContain('Opus 1M');
    expect(flat(candidates[0]!)).toContain('выше порога');
    expect(flat(candidates[0]!)).toContain('неделя 83 % при пороге 80 %');
    expect(flat(candidates[1]!)).toContain('Codex');
    expect(flat(candidates[1]!)).toContain('GPT-6.1 Sol');
    expect(flat(candidates[1]!)).toContain('пропущен');
    expect(flat(candidates[1]!)).toContain('нет на этой машине');
    expect(flat(alternatives)).not.toContain('deepseek-v4.1-flash');

    expect(role(preview, 'route-guard')).toBeNull();
    expect(role(preview, 'route-machine-stale')).toBeNull();
    expect(flat(target)).not.toContain('устарел');
    expect(flat(target)).not.toContain('Запустила');
    expect(flat(target)).not.toContain('Запуск разрешён');
    expect(target.querySelectorAll('button')).toHaveLength(1);
  });

  it('shows_stale_machine_and_stale_guard_observations_without_inventing_block_or_limits', () => {
    const answer = hub({
      decision: {
        policy_revision: 51,
        task_type: 'review',
        level: 'medium',
        harness: 'codex',
        model: 'gpt-6.1-sol',
        effort: 'high',
        considered: []
      },
      machine: { free_disk_gb: null, load_per_core: null, mem_available_gb: null, observed_at: null, stale: true },
      guard: { stale: true, blocked: false, detail: null, violations: [] }
    });
    const call = made('mcp__canterlot__route_preview', { task_type: 'review', level: 'medium' }, answer);
    const { target } = mountCard(call);

    const preview = must(target, 'route-preview');
    expect(flat(must(preview, 'route-task'))).toContain('review');
    expect(flat(must(preview, 'route-task'))).toContain('обычное');
    expect(flat(must(preview, 'route-chosen'))).toContain('Codex');
    expect(flat(must(preview, 'route-chosen'))).toContain('GPT-6.1 Sol');
    expect(flat(must(preview, 'route-chosen'))).toContain('высокое');
    expect(role(preview, 'route-alternatives')).toBeNull();

    expect(flat(must(preview, 'route-machine-stale'))).toContain('Метрики машины устарели');
    const guard = flat(must(preview, 'route-guard'));
    expect(guard).toContain('Страж');
    expect(guard).toContain('устарели');
    expect(guard).not.toContain('диск');
    const all = flat(target).toLowerCase();
    expect(all).not.toContain('лимит');
    expect(all).not.toContain('отклон');
    expect(all).not.toContain('не запустится');
    expect(all).not.toContain('запустила');

    // Противоречивое сочетание stale+blocked+violations не должно включать свежие пороги: устаревание старше.
    const malformed = hub({
      decision: { policy_revision: 51, task_type: 'review', level: 'medium', harness: 'codex', model: 'gpt-6.1-sol', effort: 'high', considered: [] },
      machine: { free_disk_gb: null, load_per_core: null, mem_available_gb: null, observed_at: null, stale: true },
      guard: { stale: true, blocked: true, detail: 'disk 12 GB free < 30 GB', violations: ['disk 12 GB free < 30 GB'] }
    });
    const broken = mountCard(made('mcp__canterlot__route_preview', { task_type: 'review', level: 'medium' }, malformed));
    const brokenPreview = must(broken.target, 'route-preview');
    const brokenGuard = flat(must(brokenPreview, 'route-guard'));
    expect(brokenGuard).toContain('устарели');
    expect(brokenGuard).not.toContain('диск');
    expect(flat(broken.target)).not.toContain('disk 12 GB free');
  });

  it('shows_fresh_guard_violations_in_russian_without_stale_or_invented_limits_and_rejection', () => {
    const answer = hub({
      decision: {
        policy_revision: 51,
        task_type: 'review',
        level: 'medium',
        harness: 'codex',
        model: 'gpt-6.1-sol',
        effort: 'high',
        considered: []
      },
      machine: { free_disk_gb: 72, load_per_core: 0.6, mem_available_gb: 41, observed_at: '2026-11-07T10:00:00Z', stale: false },
      guard: {
        stale: false,
        blocked: true,
        detail: 'disk 12 GB free < 30 GB; memory 2 GB available < 4 GB',
        violations: ['disk 12 GB free < 30 GB', 'memory 2 GB available < 4 GB']
      }
    });
    const call = made('mcp__canterlot__route_preview', { task_type: 'review', level: 'medium' }, answer);
    const { target } = mountCard(call);

    const preview = must(target, 'route-preview');
    expect(flat(must(preview, 'route-chosen'))).toContain('Codex');
    expect(role(preview, 'route-alternatives')).toBeNull();
    expect(role(preview, 'route-machine-stale')).toBeNull();
    const guard = flat(must(preview, 'route-guard'));
    expect(guard).toContain('диск: свободно 12 ГБ при минимуме 30 ГБ');
    expect(guard).toContain('память: доступно 2 ГБ при минимуме 4 ГБ');
    expect(guard).not.toContain('disk 12 GB free');
    expect(guard).not.toContain('memory 2 GB available');
    expect(guard).not.toContain('устарел');
    const all = flat(target).toLowerCase();
    expect(all).not.toContain('лимит');
    expect(all).not.toContain('отклон');
    expect(all).not.toContain('не запустится');
    expect(all).not.toContain('запустила');
  });

  it('preserves_unknown_type_and_no_executor_errors_without_a_fake_comparison', () => {
    const noExecutor = failed(
      { task_type: 'review' },
      'no_executor_available: No executor available for this task type: codex: codex weekly 83% > 80%;'
    );
    const first = mountCard(noExecutor);
    expect(first.resolved.line).toContain('Маршрут: No executor available for this task type');
    expect(first.resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    const noExecError = flat(must(first.target, 'route-error'));
    expect(noExecError).toContain('Нет доступного исполнителя');
    expect(role(first.target, 'route-chosen')).toBeNull();
    expect(role(first.target, 'route-alternatives')).toBeNull();
    expect(flat(first.target)).not.toContain('Запустила');

    const unknown = failed(
      { task_type: 'mystery' },
      'task_type_unknown: Unknown task type "mystery". Available: bugfix, review'
    );
    const second = mountCard(unknown);
    expect(second.resolved.line).toContain('Маршрут: Unknown task type "mystery"');
    expect(second.resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    const unknownError = flat(must(second.target, 'route-error'));
    expect(unknownError).toContain('Неизвестный тип задачи');
    expect(unknownError).toContain('mystery');
    expect(role(second.target, 'route-chosen')).toBeNull();
    expect(role(second.target, 'route-alternatives')).toBeNull();
  });

  it('types_only_list_shows_the_returned_types_without_forecast_and_handles_malformed_list', () => {
    const answer = hub({
      task_types: [
        { key: 'bugfix', title: 'Исправление по ясному брифу' },
        { key: 'review', title: 'Взгляд со стороны' }
      ],
      policy_revision: 51
    });
    const call = made('mcp__canterlot__route_preview', {}, answer);
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Маршруты: 2 типа задач');
    const types = must(target, 'route-types');
    expect(flat(types)).toContain('Исправление по ясному брифу');
    expect(flat(types)).toContain('Взгляд со стороны');
    expect(role(target, 'route-task')).toBeNull();
    expect(role(target, 'route-chosen')).toBeNull();
    expect(role(target, 'route-alternatives')).toBeNull();
    expect(role(target, 'route-note')).toBeNull();

    const malformed = made('mcp__canterlot__route_preview', {}, hub({ task_types: 'bad', policy_revision: 51 }));
    const broken = mountCard(malformed);
    expect(broken.resolved.line).toBe('Маршруты');
    expect(role(broken.target, 'route-types')).toBeNull();
    expect(flat(broken.target)).not.toContain('bad');
  });

  it('spawn_route_line_uses_full_routed_considered_entries_and_does_not_invent_alternatives_from_summary_only', () => {
    const decision = {
      policy_revision: 51,
      task_type: 'bugfix',
      level: 'high',
      harness: 'opencode',
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      considered: [
        { harness: 'claude_code', model: 'opus[1m]', verdict: 'limits_over', reason: 'claude weekly 83% > 80%' },
        { harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', verdict: 'chosen', reason: '' }
      ]
    };
    items.set(CHILD, {
      id: CHILD,
      title: 'Фикс скролла',
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      activity: { state: 'working', evidence: { phase: 'running_tool' }, since: '2026-11-07T10:02:00Z' },
      working_ms: 12 * 60_000,
      routing: decision
    });
    const routing = { task_type: 'bugfix', harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', effort: 'high', policy_revision: 51 };
    const input = { title: 'Фикс скролла', brief: 'x', route: { task_type: 'bugfix' } };
    const answer = hub({ permission_mode: 'bypass', routing, session_id: CHILD, status: 'started', subscribed: true });
    const call = made('mcp__canterlot__session_spawn', input, answer, { session, conversationId: ME, events: () => [] });
    const first = mountCard(call);

    expect(flat(must(first.target, 'spawn-route-line'))).toContain('Пропущен: Claude — неделя 83 % при пороге 80 %');
    expect(flat(must(first.target, 'session-profile'))).toContain('OpenCode');

    items.clear();
    const secondCall = made('mcp__canterlot__session_spawn', input, answer, { session: () => null, conversationId: ME, events: () => [] });
    const second = mountCard(secondCall);
    const routeLine = flat(must(second.target, 'spawn-route-line'));
    expect(routeLine).toContain('deepseek-v4.1-flash · высокое');
    expect(routeLine).not.toContain('Пропущен');
    expect(routeLine).not.toContain('неделя 83');
    expect(flat(must(second.target, 'session-profile'))).toContain('OpenCode');
  });
});
