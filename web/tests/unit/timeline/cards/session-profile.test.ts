import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { PlanModel, type PlanTask } from '../../../../src/lib/stores/plan.svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { HubEvent } from '../../../../src/lib/timeline/hubEvent';
import type { CardCall, CardEnv, SessionFacts } from '../../../../src/lib/timeline/cards/types';
import { hub, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const ME = '01a1b3b9-0000-7000-8000-00000000aa01';
const CHILD = '01a1b3b9-406e-7682-a3db-31c68b993844';
const OTHER = '01a1b3b9-406e-7682-a3db-31c68b993845';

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

function task(number: number, title: string, state: PlanTask['state'], extra: Partial<PlanTask> = {}): PlanTask {
  return {
    id: `task-${number}`,
    orchestrator_id: ME,
    number,
    title,
    note: null,
    blocker: null,
    findings: [],
    state,
    executor_id: null,
    attempts: 0,
    created_at: '2026-11-07T09:00:00Z',
    updated_at: '2026-11-07T10:00:00Z',
    revision: 1,
    archived: false,
    ...extra
  };
}

function putRow(id: string, patch: Record<string, unknown> = {}): Record<string, unknown> {
  const row: Record<string, unknown> = {
    id,
    title: 'Карточки ленты',
    model: 'opus[1m]',
    effort: 'high',
    harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
    machine: { id: 'm1', name: 'workstation' },
    parent_id: null,
    accepted: false,
    archived: false,
    created_at: '2026-11-07T10:00:00Z',
    activity: { state: 'working', evidence: { phase: 'running_tool' }, since: '2026-11-07T10:02:00Z' },
    working_ms: 12 * 60_000,
    worktree: null,
    routing: null,
    ...patch
  };
  items.set(id, row);
  return row;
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

describe('delegate profile on session cards', () => {
  it('spawn_profile_shows_live_executor_plan_milestone_elapsed_and_branch_without_private_tool_data', () => {
    putRow(CHILD, {
      title: 'Фикс скролла',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      activity: {
        state: 'working',
        evidence: { phase: 'running_tool', tool_name: 'bash', summary: 'cat /srv/private-file' },
        since: '2026-11-07T10:02:00Z'
      },
      working_ms: 12 * 60_000,
      worktree: { branch: 'canterlot/8b993844', path: '/srv/private-worktree', state: 'active' }
    });
    plan.apply(task(3, 'Гейт карточек', 'in_progress', { executor_id: CHILD }));
    const input = {
      title: 'Старое имя',
      brief: 'Сделай ленту',
      harness: 'opencode',
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      isolated: true,
      plan_task: 3
    };
    const answer = hub(
      {
        permission_mode: 'bypass',
        session_id: CHILD,
        status: 'started',
        subscribed: true,
        plan_task: { number: 3, linked: true },
        worktree: { branch: 'canterlot/8b993844', path: '/srv/private-worktree' }
      },
      'Session created.'
    );
    const call = made('mcp__canterlot__session_spawn', input, answer, { session, conversationId: ME, events: () => [] });
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Запустила «Фикс скролла»');
    const profile = must(target, 'session-profile');
    const executor = must(profile, 'profile-executor');
    expect(flat(executor)).toContain('OpenCode');
    expect(flat(executor)).toContain('deepseek-v4.1-flash');
    expect(flat(executor)).toContain('высокое');

    const planRow = must(target, 'spawn-plan-task');
    expect(flat(planRow)).toContain('#3 Гейт карточек');
    expect(flat(planRow)).toContain('в работе');
    expect(planRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);

    const activity = must(profile, 'profile-activity');
    expect(flat(activity)).toContain('работает');
    expect(flat(activity)).toContain('выполняет инструмент');
    expect(must(profile, 'profile-elapsed').textContent).toContain('12 мин');
    expect(flat(target)).not.toContain('%');

    const meta = must(target, 'spawn-meta');
    expect(flat(meta)).toContain('canterlot/8b993844');
    expect(flat(target)).not.toContain('/srv/private-worktree');
    expect(flat(target)).not.toContain('cat /srv/private-file');
  });

  it('spawn_without_working_ms_shows_no_invented_elapsed_time_and_keeps_pending_denial_queued_and_error_distinct', () => {
    putRow(CHILD, { title: 'Фикс скролла', working_ms: undefined });
    plan.apply(task(3, 'Гейт карточек', 'in_progress', { executor_id: CHILD }));
    const started = made(
      'mcp__canterlot__session_spawn',
      { title: 'Старое имя', brief: 'x', harness: 'claude_code', model: 'opus[1m]', effort: 'high' },
      hub({ permission_mode: 'bypass', session_id: CHILD, status: 'started', subscribed: true }, 'Session created.'),
      { session, conversationId: ME, events: () => [] }
    );
    const live = mountCard(started);
    const profile = must(live.target, 'session-profile');
    expect(role(profile, 'profile-elapsed')).toBeNull();
    expect(flat(live.target)).not.toContain('работала');
    expect(flat(live.target)).not.toContain('%');

    const deniedEvents = (): HubEvent[] => [
      { kind: 'approval', decision: 'denied', request_id: 'req-1' } as unknown as HubEvent
    ];
    const pending = made(
      'mcp__canterlot__session_spawn',
      { title: 'Гейт', brief: 'x', harness: 'claude_code', model: 'opus[1m]', effort: 'high' },
      hub({ request_id: 'req-1', status: 'pending_approval' }, 'Waiting for the owner.'),
      { session, events: deniedEvents }
    );
    const denied = resolveCard(pending, NOW)!;
    expect(denied.line).toBe('Попросила разрешения на запуск «Гейт»');
    const pendingMounted = mountCard(pending);
    expect(flat(must(pendingMounted.target, 'card-state'))).toBe('отклонён');
    const pendingProfile = must(pendingMounted.target, 'session-profile');
    expect(flat(must(pendingProfile, 'profile-executor'))).toContain('Claude');
    expect(flat(pendingMounted.target)).not.toContain('работает');
    expect(flat(pendingMounted.target)).not.toContain('Запустила');

    const queued = made(
      'mcp__canterlot__session_spawn',
      { title: 'Очередь', brief: 'x', harness: 'codex', model: 'gpt-6.1-sol' },
      hub(
        {
          status: 'queued',
          queue_id: 'q1',
          position: 1,
          reason: 'rate',
          detail: '10 spawns in the last hour; the next slot opens at 14:32 UTC',
          not_before: '2026-11-07T10:32:00Z'
        },
        'The spawn is queued.'
      ),
      { session }
    );
    const queuedMounted = mountCard(queued);
    expect(queuedMounted.resolved.line).toBe('Поставила в очередь «Очередь»');
    expect(flat(must(queuedMounted.target, 'session-profile'))).toContain('Codex');
    expect(flat(must(queuedMounted.target, 'spawn-queued-line'))).toContain('частота запусков');
    expect(flat(queuedMounted.target)).not.toContain('Запустила');

    const errored = made(
      'mcp__canterlot__session_spawn',
      { title: 'Сломанный', brief: 'x', harness: 'codex', model: 'gpt-6.1-sol' },
      null,
      { session }
    );
    errored.state = 'error';
    errored.output = 'spawn_depth_exceeded: Spawn depth limit reached';
    const errorMounted = mountCard(errored);
    expect(errorMounted.resolved.line).toBe('Не запустила «Сломанный»');
    expect(flat(must(errorMounted.target, 'session-profile'))).toContain('Codex');
    expect(flat(must(errorMounted.target, 'spawn-error'))).toContain('Spawn depth limit reached');
    expect(flat(errorMounted.target)).not.toContain('Запустила');
  });

  it('accept_profile_matches_exact_plan_and_shows_acceptance_cleanup_and_commit_disclosure', () => {
    putRow(CHILD, {
      title: 'Миграция лимитов',
      accepted: true,
      archived: true,
      effort: 'high',
      harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
      model: 'opus[1m]',
      activity: { state: 'stopped', evidence: {}, since: '2026-11-07T10:00:00Z' },
      working_ms: undefined,
      worktree: { branch: 'canterlot/5e1f0a2b', path: '/srv/private-wt', state: 'removed' }
    });
    plan.apply(task(5, 'Закрыть долг по лимитам', 'done', { executor_id: CHILD }));
    const events: HubEvent[] = [
      {
        kind: 'session_result',
        session_id: CHILD,
        state: 'idle',
        commits: [
          { sha: '1a2b3c4d', title: 'Перенести лимиты' },
          { sha: '5d6e7f8a', title: 'Поправить тесты' }
        ],
        changed_files: 3,
        working_ms: 15 * 60_000,
        duration_ms: 20 * 60_000
      } as unknown as HubEvent,
      { kind: 'accepted', session_id: CHILD, worktree: 'removed', branch: 'canterlot/5e1f0a2b', branch_kept: true } as HubEvent
    ];
    const call = made(
      'mcp__canterlot__session_accept',
      { session_id: CHILD },
      hub({ status: 'stopping' }, 'The session is being stopped.'),
      { session, conversationId: ME, events: () => events }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Приняла «Миграция лимитов»');
    const profile = must(target, 'session-profile');
    const executor = must(profile, 'profile-executor');
    expect(flat(executor)).toContain('Claude');
    expect(flat(executor)).toContain('Opus 1M');
    expect(flat(executor)).toContain('высокое');
    const planRow = must(profile, 'profile-plan');
    expect(planRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(flat(planRow)).toContain('#5 Закрыть долг по лимитам');
    expect(flat(planRow)).toContain('готова');

    const activity = must(profile, 'profile-activity');
    expect(flat(activity)).toContain('принята');
    expect(flat(activity)).not.toContain('успешно');
    expect(must(profile, 'profile-elapsed').textContent).toContain('15 мин');

    const facts = must(target, 'accept-facts');
    expect(flat(facts)).toContain('рабочая копия убрана');
    expect(flat(facts)).toContain('ветка canterlot/5e1f0a2b оставлена');
    expect(flat(target)).not.toContain('/srv/private-wt');

    const summary = must(profile, 'profile-commits-summary');
    expect(flat(summary)).toContain('2 коммита');
    expect(flat(summary)).toContain('3 файла изменены');
    expect(flat(target)).not.toContain('Перенести лимиты');

    const toggle = must(profile, 'profile-commits-toggle');
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    toggle.click();
    flushSync();
    expect(must(profile, 'profile-commits-toggle').getAttribute('aria-expanded')).toBe('true');
    const list = must(profile, 'profile-commits');
    expect(flat(list)).toContain('1a2b3c4');
    expect(flat(list)).toContain('Перенести лимиты');
    expect(flat(list)).toContain('5d6e7f8');
    expect(flat(list)).toContain('Поправить тесты');
    must(profile, 'profile-commits-toggle').click();
    flushSync();
    expect(role(profile, 'profile-commits')).toBeNull();
  });

  it('accept_without_result_or_with_foreign_event_ignores_foreign_commits_and_title_lookalike_plans', () => {
    putRow(CHILD, {
      title: 'Миграция лимитов',
      accepted: true,
      activity: { state: 'stopped', evidence: {}, since: '2026-11-07T10:00:00Z' },
      working_ms: undefined
    });
    plan.apply(task(9, 'Миграция лимитов', 'in_progress', { executor_id: OTHER }));
    const events: HubEvent[] = [
      {
        kind: 'session_result',
        session_id: OTHER,
        state: 'idle',
        commits: [{ sha: 'deadbeef', title: 'Чужой коммит' }],
        changed_files: 9
      } as unknown as HubEvent,
      { kind: 'accepted', session_id: CHILD, worktree: 'removed', branch: 'canterlot/x', branch_kept: false } as HubEvent
    ];
    const call = made(
      'mcp__canterlot__session_accept',
      { session_id: CHILD },
      hub({ status: 'stopping' }, 'The session is being stopped.'),
      { session, conversationId: ME, events: () => events }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Приняла «Миграция лимитов»');
    const profile = must(target, 'session-profile');
    expect(flat(must(target, 'accept-facts'))).toContain('ветка canterlot/x удалена');
    expect(flat(profile)).toContain('принята');
    expect(role(profile, 'profile-plan')).toBeNull();
    expect(role(profile, 'profile-commits-summary')).toBeNull();
    expect(role(profile, 'profile-commits-toggle')).toBeNull();
    expect(flat(target)).not.toContain('Чужой коммит');
    expect(flat(target)).not.toContain('1 коммит');
    expect(flat(target)).not.toContain('9 файлов');
    expect(flat(target)).not.toContain('#9');
  });

  it('send_profile_uses_live_target_and_exact_plan_assignment_without_matching_titles_or_private_text', () => {
    putRow(CHILD, {
      title: 'Ревью вёрстки',
      harness: { id: 'codex', title: 'Codex', provider: 'codex' },
      model: 'gpt-6.1-sol',
      effort: 'high',
      activity: { state: 'waiting_for_user', evidence: { phase: 'awaiting_answer', question: 'секретный вопрос?' }, since: '2026-11-07T10:02:00Z' },
      working_ms: 4 * 60_000,
      worktree: { branch: 'canterlot/review', path: '/srv/private-review', state: 'active' }
    });
    plan.apply(task(7, 'Совпадающее название', 'in_progress', { executor_id: OTHER }));
    plan.apply(task(8, 'Точная задача', 'in_progress', { executor_id: CHILD }));
    const call = made(
      'mcp__canterlot__session_send',
      { session_id: CHILD, text: 'Проверь вёрстку' },
      hub({ deduplicated: false, input_id: 'in-1', subscribed: true, target_paused: false, target_stopped: false }, 'Queued.'),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Написала «Ревью вёрстки»');
    expect(must(target, 'send-text').textContent).toBe('Проверь вёрстку');
    const profile = must(target, 'session-profile');
    const executor = must(profile, 'profile-executor');
    expect(flat(executor)).toContain('Codex');
    expect(flat(executor)).toContain('GPT-6.1 Sol');
    expect(flat(executor)).toContain('высокое');
    const planRow = must(profile, 'profile-plan');
    expect(planRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(flat(planRow)).toContain('#8 Точная задача');
    expect(flat(planRow)).toContain('в работе');
    expect(flat(planRow)).not.toContain('#7');
    expect(flat(target)).not.toContain('Совпадающее название');
    const activity = must(profile, 'profile-activity');
    expect(flat(activity)).toContain('задала вопрос');
    expect(flat(activity)).not.toContain('секретный вопрос?');
    expect(must(profile, 'profile-elapsed').textContent).toContain('4 мин');
    expect(flat(must(profile, 'profile-branch'))).toContain('canterlot/review');
    expect(flat(target)).not.toContain('/srv/private-review');
    expect(flat(target)).not.toContain('секретный вопрос?');
    const hit = target.querySelector<HTMLButtonElement>('button.hit');
    expect(hit?.getAttribute('aria-label')).not.toContain('Проверь вёрстку');
  });

  it('send_without_exact_plan_match_does_not_guess_or_invent_elapsed_and_keeps_pause_warning', () => {
    putRow(CHILD, {
      title: 'Ревью вёрстки',
      activity: { state: 'idle', evidence: { last_turn_at: '2026-11-07T10:01:00Z' }, since: '2026-11-07T10:01:00Z' },
      working_ms: undefined,
      worktree: null
    });
    plan.apply(task(7, 'Точное название', 'in_progress', { executor_id: null }));
    const call = made(
      'mcp__canterlot__session_send',
      { session_id: CHILD, text: 'Проверь' },
      hub({ deduplicated: false, input_id: 'in-2', subscribed: true, target_paused: true, target_stopped: false }, 'Queued.'),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Написала «Ревью вёрстки»');
    const profile = must(target, 'session-profile');
    expect(flat(must(profile, 'profile-executor'))).toContain('Claude');
    expect(role(profile, 'profile-plan')).toBeNull();
    expect(flat(target)).not.toContain('#7');
    expect(flat(target)).not.toContain('Точное название');
    const activity = flat(must(profile, 'profile-activity'));
    expect(activity).toContain('завершена');
    expect(activity).not.toContain('успешно');
    expect(flat(target)).toContain('Очередь получателя на паузе у владельца');
    expect(role(profile, 'profile-branch')).toBeNull();
    expect(role(profile, 'profile-elapsed')).toBeNull();
  });

  it('sessions_list_rows_show_compact_delegate_profile_and_keep_self_filter_and_more_count', () => {
    putRow(CHILD, {
      title: 'Фикс скролла',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      activity: { state: 'working', evidence: { phase: 'running_tool', tool_name: 'bash', summary: 'cat /srv/secret' }, since: '2026-11-07T10:02:00Z' },
      working_ms: 12 * 60_000,
      worktree: { branch: 'canterlot/8b993844', path: '/srv/private-worktree', state: 'active' }
    });
    putRow(OTHER, {
      title: 'Готово к ревью',
      harness: { id: 'codex', title: 'Codex', provider: 'codex' },
      model: 'gpt-6.1-sol',
      effort: 'low',
      activity: { state: 'idle', evidence: { last_turn_at: '2026-11-07T10:01:00Z' }, since: '2026-11-07T10:01:00Z' },
      working_ms: 60_000,
      worktree: null
    });
    plan.apply(task(2, 'Делегированная задача', 'in_progress', { executor_id: CHILD }));
    plan.apply(task(6, 'Фикс скролла', 'in_progress', { executor_id: null }));
    const sessions = [
      { id: ME, is_self: true, title: 'Оркестратор', activity: { state: 'working' } },
      {
        id: CHILD,
        title: 'Фикс скролла',
        harness: 'opencode',
        model: 'opencode-go/deepseek-v4.1-flash',
        workdir: '/srv/app',
        machine_name: 'workstation',
        is_self: false,
        parent_id: ME,
        activity: { state: 'working', evidence: { phase: 'running_tool', tool_name: 'bash', summary: 'cat /srv/secret' }, since: '2026-11-07T10:02:00Z' },
        queued: 0,
        worktree: { branch: 'canterlot/8b993844', path: '/srv/private-worktree', state: 'active' }
      },
      {
        id: OTHER,
        title: 'Готово к ревью',
        harness: 'codex',
        model: 'gpt-6.1-sol',
        workdir: '/srv/app',
        machine_name: 'workstation',
        is_self: false,
        parent_id: ME,
        activity: { state: 'idle', evidence: { last_turn_at: '2026-11-07T10:01:00Z' }, since: '2026-11-07T10:01:00Z' },
        queued: 0,
        worktree: null
      },
      { id: '00000000-0000-4000-8000-000000000101', title: 'Остановленная 1', harness: 'claude_code', model: 'opus', is_self: false, activity: { state: 'stopped' }, queued: 0 },
      { id: '00000000-0000-4000-8000-000000000102', title: 'Остановленная 2', harness: 'claude_code', model: 'opus', is_self: false, activity: { state: 'stopped' }, queued: 0 },
      { id: '00000000-0000-4000-8000-000000000103', title: 'Остановленная 3', harness: 'claude_code', model: 'opus', is_self: false, activity: { state: 'stopped' }, queued: 0 }
    ];
    const call = made(
      'mcp__canterlot__sessions_list',
      {},
      hub({ queued_spawns: { count: 0, nearest: null }, sessions }),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toContain('Сессии: 1 работает');
    expect(flat(target)).not.toContain('Оркестратор');
    expect(flat(target)).toContain('ещё 1');
    expect(flat(target)).not.toContain('%');

    const childRow = target.querySelector(`a[href="/c/${CHILD}"]`)?.closest('li');
    expect(childRow).not.toBeNull();
    const childProfile = must(childRow!, 'session-profile');
    const childExecutor = flat(must(childProfile, 'profile-executor'));
    expect(childExecutor).toContain('OpenCode');
    expect(childExecutor).toContain('deepseek-v4.1-flash');
    expect(childExecutor).toContain('высокое');
    const childPlan = must(childProfile, 'profile-plan');
    expect(childPlan.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(flat(childPlan)).toContain('#2 Делегированная задача');
    expect(flat(childPlan)).toContain('в работе');
    expect(flat(childPlan)).not.toContain('#6');
    const childActivity = flat(must(childProfile, 'profile-activity'));
    expect(childActivity).toContain('работает');
    expect(childActivity).toContain('выполняет инструмент');
    expect(childActivity).not.toContain('cat /srv/secret');
    expect(flat(must(childProfile, 'profile-elapsed'))).toContain('12 мин');
    expect(flat(must(childProfile, 'profile-branch'))).toContain('canterlot/8b993844');
    expect(flat(childRow!)).not.toContain('/srv/private-worktree');

    const otherRow = target.querySelector(`a[href="/c/${OTHER}"]`)?.closest('li');
    expect(otherRow).not.toBeNull();
    const otherProfile = must(otherRow!, 'session-profile');
    const otherExecutor = flat(must(otherProfile, 'profile-executor'));
    expect(otherExecutor).toContain('Codex');
    expect(otherExecutor).toContain('GPT-6.1 Sol');
    expect(otherExecutor).toContain('низкое');
    const otherActivity = flat(must(otherProfile, 'profile-activity'));
    expect(otherActivity).toContain('завершена');
    expect(otherActivity).not.toContain('успешно');
    expect(flat(must(otherProfile, 'profile-elapsed'))).toContain('1 мин');
    expect(role(otherProfile, 'profile-plan')).toBeNull();
    expect(role(otherProfile, 'profile-branch')).toBeNull();
  });

  it('inspect_overview_shows_response_snapshot_profile_counts_and_truncation_without_private_text', () => {
    putRow(CHILD, {
      title: 'Фикс скролла',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      activity: { state: 'idle', evidence: {}, since: '2026-11-07T10:04:00Z' },
      working_ms: 99 * 60_000,
      worktree: { branch: 'canterlot/live', path: '/srv/live', state: 'active' }
    });
    plan.apply(task(4, 'Проверить прокрутку', 'in_review', { executor_id: CHILD }));
    const answer = hub({
      session: { id: CHILD, title: 'Фикс скролла', harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', workdir: '/srv/app', is_self: false, parent_id: ME },
      activity: { state: 'working', evidence: { phase: 'running_tool', tool_name: 'bash', summary: 'cat /srv/private-file' }, since: '2026-11-07T10:02:00Z' },
      queued: 0,
      worktree: { branch: 'canterlot/1234abcd', path: '/srv/private-wt', state: 'active' },
      messages: [
        { id: 'm1', kind: 'block', block_kind: 'text', text: 'секретный текст сообщения', truncated: true, total_bytes: 5000, state: 'final' },
        { id: 'm2', kind: 'input', text: 'секретный ввод', truncated: false, total_bytes: 5, state: 'accepted' }
      ],
      messages_omitted: 2,
      processes: [{ execution_id: 'e1', alive: true, cpu_permille: 10, rss_bytes: 1024, observed_at: '2026-11-07T10:02:00Z' }],
      last_run: {
        started_at: '2026-11-07T09:50:00Z',
        finished_at: '2026-11-07T10:02:00Z',
        duration_ms: 12 * 60_000,
        input_tokens: 100,
        output_tokens: 20,
        git: { available: true, head_before: 'aaaaaaa', head_after: 'bbbbbbb', dirty: true, truncated: true, commits: 3, files: 4 },
        tests: []
      },
      open_requests: [{ id: 'r1', kind: 'question', summary: 'секретный вопрос?' }],
      nudge: null,
      nudge_events: []
    });
    const call = made('mcp__canterlot__session_inspect', { session_id: CHILD }, answer, { session, conversationId: ME });
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Посмотрела «Фикс скролла» · работает');
    const profile = must(target, 'session-profile');
    const executor = flat(must(profile, 'profile-executor'));
    expect(executor).toContain('OpenCode');
    expect(executor).toContain('deepseek-v4.1-flash');
    expect(executor).toContain('высокое');
    const planRow = must(profile, 'profile-plan');
    expect(planRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(flat(planRow)).toContain('#4 Проверить прокрутку');
    expect(flat(planRow)).toContain('на проверке');
    const activity = flat(must(profile, 'profile-activity'));
    expect(activity).toContain('работает');
    expect(activity).toContain('выполняет инструмент');
    expect(activity).not.toContain('завершена');
    const elapsed = flat(must(profile, 'profile-elapsed'));
    expect(elapsed).toContain('12 мин');
    expect(elapsed).not.toContain('99');
    const branch = flat(must(profile, 'profile-branch'));
    expect(branch).toContain('canterlot/1234abcd');
    expect(branch).not.toContain('canterlot/live');
    const commits = flat(must(profile, 'profile-commits-summary'));
    expect(commits).toContain('3 коммита');
    expect(commits).toContain('4 файла изменены');
    expect(commits).not.toContain('более');
    expect(flat(must(profile, 'profile-git-incomplete')).toLowerCase()).toContain('неполн');
    expect(role(profile, 'profile-commits-toggle')).toBeNull();
    const truncated = flat(must(target, 'inspect-truncated')).toLowerCase();
    expect(truncated).toContain('пропущено 2');
    expect(truncated).toContain('обрезано');

    expect(flat(target)).not.toContain('секретный текст сообщения');
    expect(flat(target)).not.toContain('секретный ввод');
    expect(flat(target)).not.toContain('секретный вопрос?');
    expect(flat(target)).not.toContain('cat /srv/private-file');
    expect(flat(target)).not.toContain('/srv/private-wt');
    expect(flat(target)).not.toContain('/srv/live');
    expect(flat(target)).not.toContain('aaaaaaa');
    expect(flat(target)).not.toContain('bbbbbbb');
    const hit = target.querySelector<HTMLButtonElement>('button.hit');
    expect(hit?.getAttribute('aria-label')).not.toContain('секретный');
  });

  it('inspect_overview_omits_counts_elapsed_and_branch_when_response_does_not_provide_them_and_survives_malformed_fields', () => {
    putRow(CHILD, {
      title: 'Фикс скролла',
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      model: 'opencode-go/deepseek-v4.1-flash',
      effort: 'high',
      activity: { state: 'working', evidence: {}, since: '2026-11-07T10:02:00Z' },
      working_ms: 50 * 60_000,
      worktree: { branch: 'canterlot/live', path: '/srv/live', state: 'active' }
    });
    const answer = hub({
      session: { id: CHILD, title: 'Фикс скролла', harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash' },
      activity: { state: 'idle', evidence: { last_turn_at: '2026-11-07T10:01:00Z' }, since: '2026-11-07T10:01:00Z' },
      queued: 0,
      worktree: null,
      messages: [],
      messages_omitted: 0,
      processes: [],
      last_run: {
        started_at: '2026-11-07T09:50:00Z',
        finished_at: '2026-11-07T10:01:00Z',
        duration_ms: null,
        input_tokens: 0,
        output_tokens: 0,
        git: { available: false, head_before: '', head_after: '', dirty: false, truncated: false, commits: 0, files: 0 },
        tests: []
      },
      open_requests: [],
      nudge: null,
      nudge_events: []
    });
    const call = made('mcp__canterlot__session_inspect', { session_id: CHILD }, answer, { session, conversationId: ME });
    const { target } = mountCard(call);
    const profile = must(target, 'session-profile');
    const activity = flat(must(profile, 'profile-activity'));
    expect(activity).toContain('завершена');
    expect(activity).not.toContain('успешно');
    expect(role(profile, 'profile-elapsed')).toBeNull();
    expect(role(profile, 'profile-branch')).toBeNull();
    expect(role(profile, 'profile-commits-summary')).toBeNull();
    expect(role(target, 'inspect-truncated')).toBeNull();
    expect(flat(target)).not.toContain('%');

    const malformed = hub({
      session: { id: CHILD, title: 'Фикс скролла' },
      activity: null,
      queued: 'bad',
      worktree: 'bad',
      messages: 'bad',
      messages_omitted: 'bad',
      processes: 'bad',
      last_run: { duration_ms: 'NaN', git: { available: true, commits: 'x', files: 'y', truncated: 'z' } },
      open_requests: 'bad',
      nudge: null,
      nudge_events: []
    });
    const broken = made('mcp__canterlot__session_inspect', { session_id: CHILD }, malformed, { session, conversationId: ME });
    const brokenMounted = mountCard(broken);
    const brokenProfile = must(brokenMounted.target, 'session-profile');
    expect(flat(must(brokenProfile, 'profile-executor'))).toContain('OpenCode');
    expect(role(brokenProfile, 'profile-commits-summary')).toBeNull();
    expect(role(brokenProfile, 'profile-elapsed')).toBeNull();
    expect(role(brokenProfile, 'profile-branch')).toBeNull();
    expect(role(brokenMounted.target, 'inspect-truncated')).toBeNull();
  });

  it('inspect_page_only_shows_page_and_truncation_signs_without_replacing_with_overview_profile', () => {
    putRow(CHILD, {
      title: 'Фикс скролла',
      activity: { state: 'working', evidence: { phase: 'running_tool' }, since: '2026-11-07T10:02:00Z' },
      working_ms: 12 * 60_000,
      worktree: { branch: 'canterlot/live', path: '/srv/live', state: 'active' }
    });
    plan.apply(task(4, 'Проверить прокрутку', 'in_progress', { executor_id: CHILD }));
    const call = made(
      'mcp__canterlot__session_inspect',
      { session_id: CHILD, block_id: 'b1', offset: 200 },
      hub({ session_id: CHILD, block: { id: 'b1', block_kind: 'text', text: 'секретный длинный текст ответа', offset: 200, next_offset: 32868, total_bytes: 70000, state: 'final' } }),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);

    expect(resolved.line).toBe('Прочитала ответ «Фикс скролла»');
    const page = must(target, 'inspect-page');
    expect(flat(page).toLowerCase()).toContain('текст');
    expect(flat(page)).toContain('есть следующая страница');
    expect(role(target, 'session-profile')).toBeNull();
    expect(role(target, 'profile-commits-summary')).toBeNull();
    expect(flat(target)).not.toContain('секретный длинный текст ответа');
    const hit = target.querySelector<HTMLButtonElement>('button.hit');
    expect(hit?.getAttribute('aria-label')).not.toContain('секретный');

    const complete = made(
      'mcp__canterlot__session_inspect',
      { session_id: CHILD, block_id: 'b2', offset: 0 },
      hub({ session_id: CHILD, block: { id: 'b2', block_kind: 'text', text: 'короткий ответ', offset: 0, next_offset: null, total_bytes: 200, state: 'final' } }),
      { session, conversationId: ME }
    );
    const completeMounted = mountCard(complete);
    const completePage = must(completeMounted.target, 'inspect-page');
    expect(flat(completePage).toLowerCase()).toContain('текст');
    expect(flat(completePage)).not.toContain('есть следующая страница');
    expect(role(completeMounted.target, 'session-profile')).toBeNull();
  });

  it('wait_settled_and_timed_out_cards_show_result_state_profile_and_hide_private_summary', () => {
    putRow(CHILD, {
      title: 'Ревью вёрстки',
      harness: { id: 'codex', title: 'Codex', provider: 'codex' },
      model: 'gpt-6.1-sol',
      effort: 'high',
      activity: { state: 'working', evidence: { phase: 'running_tool' }, since: '2026-11-07T10:02:00Z' },
      working_ms: undefined,
      worktree: { branch: 'canterlot/wait', path: '/srv/private-wait', state: 'active' }
    });
    plan.apply(task(2, 'Проверить вёрстку', 'in_progress', { executor_id: CHILD }));
    const settled = made(
      'mcp__canterlot__session_wait',
      { session_id: CHILD },
      hub({ event_suppressed: true, state: 'idle', summary: '[canterlot] секретный итог хода', timed_out: false }),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(settled);

    expect(resolved.line).toBe('Дождалась «Ревью вёрстки» · завершена');
    const profile = must(target, 'session-profile');
    const executor = flat(must(profile, 'profile-executor'));
    expect(executor).toContain('Codex');
    expect(executor).toContain('GPT-6.1 Sol');
    expect(executor).toContain('высокое');
    const planRow = must(profile, 'profile-plan');
    expect(planRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(flat(planRow)).toContain('#2 Проверить вёрстку');
    const activity = flat(must(profile, 'profile-activity'));
    expect(activity).toContain('завершена');
    expect(activity).not.toContain('работает');
    expect(activity).not.toContain('успешно');
    expect(activity).not.toContain('готова');
    expect(activity).not.toContain('принята');
    expect(flat(must(profile, 'profile-branch'))).toContain('canterlot/wait');
    expect(flat(target)).not.toContain('/srv/private-wait');
    expect(flat(target)).not.toContain('секретный итог хода');
    expect(resolved.line).not.toContain('секретный');

    const timedOut = made(
      'mcp__canterlot__session_wait',
      { session_id: CHILD, timeout_seconds: 30 },
      hub({ event_suppressed: false, state: 'working', summary: null, timed_out: true, hint: 'You stay subscribed; end your turn.' }),
      { session, conversationId: ME }
    );
    const timeoutMounted = mountCard(timedOut);
    expect(timeoutMounted.resolved.line).toBe('Не дождалась «Ревью вёрстки»');
    const timeoutProfile = must(timeoutMounted.target, 'session-profile');
    const timeoutActivity = flat(must(timeoutProfile, 'profile-activity'));
    expect(timeoutActivity).toContain('работает');
    expect(timeoutActivity).not.toContain('завершена');
    expect(timeoutActivity).not.toContain('успешно');
    expect(flat(timeoutMounted.target)).not.toContain('%');
    expect(role(timeoutProfile, 'profile-elapsed')).toBeNull();

    const neutralTimeout = made(
      'mcp__canterlot__session_wait',
      { session_id: CHILD, timeout_seconds: 30 },
      hub({ event_suppressed: false, state: 'working', summary: null, timed_out: true, hint: 'You stay subscribed; end your turn.' }),
      { session, conversationId: ME, root: false }
    );
    expect(resolveCard(neutralTimeout, NOW)!.line).toBe('Ожидание «Ревью вёрстки»: срок вышел');
  });
});
