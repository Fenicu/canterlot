import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { PlanModel, type PlanTask, type PlanTaskDetail } from '../../../../src/lib/stores/plan.svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { HubEvent } from '../../../../src/lib/timeline/hubEvent';
import type { CardCall, CardEnv, SessionFacts } from '../../../../src/lib/timeline/cards/types';
import { hub, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const ME = '01a1b3b9-0000-7000-8000-00000000aa01';
const OTHER_ORCH = '01a1b3b9-0000-7000-8000-00000000aa02';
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

function detail(base: PlanTask, patch: Partial<PlanTaskDetail> = {}): PlanTaskDetail {
  return {
    ...base,
    commits: [],
    commits_truncated: false,
    files_changed: 0,
    report_block_id: null,
    report_seq: null,
    ...patch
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

describe('profile association boundaries', () => {
  it('inspect_overview_identity_mismatch_or_malformed_fails_closed_while_matching_snapshot_and_raw_disclosure_work', () => {
    putRow(CHILD, { title: 'Дочерняя сессия' });
    const foreign = hub({
      session: { id: OTHER, title: 'Другая сессия', harness: 'opencode', model: 'OTHER_MODEL' },
      activity: { state: 'working' },
      worktree: { branch: 'OTHER_BRANCH' },
      last_run: { duration_ms: 540_000, git: { available: true, commits: 98, files: 67, truncated: false } },
      messages_omitted: 4
    });
    const call = made('mcp__canterlot__session_inspect', { session_id: CHILD }, foreign, { session, conversationId: ME });
    const { target, resolved } = mountCard(call);

    expect(flat(target)).not.toMatch(/OTHER_BRANCH|OTHER_MODEL|98 коммит|67 файл|Другая сессия/);
    expect(resolved.line).not.toContain('Другая сессия');
    expect(resolved.line).not.toContain('работает');
    expect(resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    expect(resolved.link).toEqual({ text: '«Дочерняя сессия»', href: `/c/${CHILD}` });
    const neutral = mountCard(
      made('mcp__canterlot__session_inspect', { session_id: CHILD }, foreign, { session, conversationId: ME, root: false })
    );
    expect(neutral.resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    expect(role(target, 'session-profile')).toBeNull();
    expect(role(target, 'inspect-truncated')).toBeNull();
    const warning = must(target, 'inspect-identity-error');
    expect(flat(warning).toLowerCase()).toContain('не совпал');
    expect(flat(warning)).not.toContain(OTHER);

    const raw = mountCard(call, { open: true });
    expect(flat(must(raw.target, 'card-raw'))).toContain('OTHER_MODEL');

    const missingIdentity = hub({
      session: { title: 'Другая сессия' },
      activity: { state: 'working' },
      worktree: { branch: 'BAD_BRANCH' },
      last_run: { duration_ms: 540_000, git: { available: true, commits: 98, files: 67 } }
    });
    const broken = mountCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, missingIdentity, { session, conversationId: ME }));
    expect(flat(broken.target)).not.toMatch(/BAD_BRANCH|98 коммит|67 файл|Другая сессия/);
    expect(role(broken.target, 'session-profile')).toBeNull();
    expect(must(broken.target, 'inspect-identity-error')).not.toBeNull();

    const conflictingFields = hub({
      session_id: OTHER,
      session: { id: CHILD, title: 'Дочерняя сессия' },
      activity: { state: 'working' },
      last_run: { git: { available: true, commits: 5, files: 2 } }
    });
    const clash = mountCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, conflictingFields, { session, conversationId: ME }));
    expect(role(clash.target, 'session-profile')).toBeNull();
    expect(role(clash.target, 'inspect-truncated')).toBeNull();
    expect(flat(clash.target)).not.toContain('5 коммит');

    const matching = hub({
      session: { id: CHILD, title: 'Дочерняя сессия', harness: 'opencode', model: 'MATCH_MODEL' },
      activity: { state: 'working', evidence: { phase: 'running_tool' } },
      worktree: { branch: 'MATCH_BRANCH' },
      last_run: { duration_ms: 540_000, git: { available: true, commits: 2, files: 3, truncated: false } },
      messages: [],
      messages_omitted: 0
    });
    const ok = mountCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, matching, { session, conversationId: ME }));
    const profile = must(ok.target, 'session-profile');
    expect(flat(must(profile, 'profile-executor'))).toContain('MATCH_MODEL');
    expect(flat(must(profile, 'profile-branch'))).toContain('MATCH_BRANCH');
    expect(flat(must(profile, 'profile-activity'))).toContain('работает');
    expect(flat(must(profile, 'profile-elapsed'))).toContain('9 мин');
    expect(flat(must(profile, 'profile-commits-summary'))).toContain('2 коммита');
    expect(flat(must(profile, 'profile-commits-summary'))).toContain('3 файла изменены');
    expect(role(ok.target, 'inspect-identity-error')).toBeNull();
  });

  it('inspect_page_identity_mismatch_fails_closed_while_matching_page_keeps_page_signs', () => {
    putRow(CHILD, { title: 'Дочерняя сессия' });
    const call = made(
      'mcp__canterlot__session_inspect',
      { session_id: CHILD, block_id: 'b1', offset: 0 },
      hub({ session_id: OTHER, block: { id: 'b1', block_kind: 'text', text: 'ЧУЖОЙ ТЕКСТ', offset: 0, next_offset: 32868, total_bytes: 70000, state: 'final' } }),
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);
    expect(resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    expect(resolved.line).toContain('не совпал');
    expect(role(target, 'inspect-page')).toBeNull();
    expect(must(target, 'inspect-identity-error')).not.toBeNull();
    expect(flat(target)).not.toContain('есть следующая страница');
    expect(flat(target)).not.toContain('ЧУЖОЙ ТЕКСТ');
    const neutral = mountCard(
      made(
        'mcp__canterlot__session_inspect',
        { session_id: CHILD, block_id: 'b1', offset: 0 },
        hub({ session_id: OTHER, block: { id: 'b1', block_kind: 'text', text: 'ЧУЖОЙ ТЕКСТ', offset: 0, next_offset: 32868, total_bytes: 70000, state: 'final' } }),
        { session, conversationId: ME, root: false }
      )
    );
    expect(neutral.resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    expect(neutral.resolved.line).toContain('не совпал');

    const raw = mountCard(call, { open: true });
    expect(flat(must(raw.target, 'card-raw'))).toContain('ЧУЖОЙ ТЕКСТ');

    const matching = made(
      'mcp__canterlot__session_inspect',
      { session_id: CHILD, block_id: 'b2', offset: 0 },
      hub({ session_id: CHILD, block: { id: 'b2', block_kind: 'text', text: 'СВОЙ ТЕКСТ', offset: 0, next_offset: 100, total_bytes: 200, state: 'final' } }),
      { session, conversationId: ME }
    );
    const ok = mountCard(matching);
    expect(flat(must(ok.target, 'inspect-page'))).toContain('есть следующая страница');
    expect(role(ok.target, 'inspect-identity-error')).toBeNull();
  });

  it('inspect_page_validates_requested_block_id_against_response_block_id', () => {
    putRow(CHILD, { title: 'Дочерняя сессия' });
    const foreignBlock = hub({
      session_id: CHILD,
      block: { id: 'b-other', block_kind: 'tool_result', text: 'ЧУЖОЙ БЛОК', offset: 0, next_offset: 4, total_bytes: 8, state: 'final' }
    });
    const call = made(
      'mcp__canterlot__session_inspect',
      { session_id: CHILD, block_id: 'b-requested', offset: 0 },
      foreignBlock,
      { session, conversationId: ME }
    );
    const { target, resolved } = mountCard(call);
    expect(role(target, 'inspect-page')).toBeNull();
    expect(must(target, 'inspect-identity-error')).not.toBeNull();
    expect(flat(target)).not.toMatch(/вывод инструмента|есть следующая страница|ЧУЖОЙ БЛОК/);
    expect(resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    const raw = mountCard(call, { open: true });
    expect(flat(must(raw.target, 'card-raw'))).toContain('ЧУЖОЙ БЛОК');

    const missingBlockId = hub({
      session_id: CHILD,
      block: { block_kind: 'text', text: 'БЕЗ ID', offset: 0, next_offset: null, total_bytes: 5, state: 'final' }
    });
    const broken = mountCard(
      made(
        'mcp__canterlot__session_inspect',
        { session_id: CHILD, block_id: 'b-requested', offset: 0 },
        missingBlockId,
        { session, conversationId: ME }
      )
    );
    expect(role(broken.target, 'inspect-page')).toBeNull();
    expect(role(broken.target, 'inspect-identity-error')).not.toBeNull();
  });

  it('spawn_plan_commits_require_exact_current_executor_and_orchestrator', () => {
    putRow(CHILD, { title: 'Расчёт' });
    plan.apply(
      detail(task(3, 'Проверка', 'in_progress', { executor_id: OTHER }), {
        commits: [{ sha: 'aaaaaaa', subject: 'OTHER_COMMIT' }],
        files_changed: 87
      })
    );
    const input = { title: 'Расчёт', brief: 'Проверить', plan_task: 3 };
    const answer = hub({ session_id: CHILD, status: 'started', subscribed: true, plan_task: { number: 3, linked: true } });
    const replaced = mountCard(
      made('mcp__canterlot__session_spawn', input, answer, { session, conversationId: ME, events: () => [] as HubEvent[] })
    );
    expect(role(replaced.target, 'profile-commits-summary')).toBeNull();
    expect(role(replaced.target, 'profile-commits-toggle')).toBeNull();
    expect(flat(replaced.target)).not.toContain('OTHER_COMMIT');
    expect(flat(replaced.target)).not.toContain('87 файл');
    const replacedRow = must(replaced.target, 'spawn-plan-task');
    const replacedPlan = flat(replacedRow);
    expect(replacedPlan).toContain('#3');
    expect(replacedPlan).not.toMatch(/не связана|закрыли|перенесли/);
    expect(replacedPlan).not.toContain('в работе');
    expect(replacedPlan).not.toContain('Проверка');
    expect(replacedRow.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);

    plan.clear();
    plan.apply(
      detail(task(4, 'Точная', 'in_progress', { executor_id: CHILD }), {
        commits: [{ sha: 'bbbbbbb', subject: 'MATCH_COMMIT' }],
        files_changed: 2
      })
    );
    const matched = mountCard(
      made(
        'mcp__canterlot__session_spawn',
        { title: 'Расчёт', brief: 'Проверить', plan_task: 4 },
        hub({ session_id: CHILD, status: 'started', subscribed: true, plan_task: { number: 4, linked: true } }),
        { session, conversationId: ME, events: () => [] as HubEvent[] }
      )
    );
    const summary = flat(must(matched.target, 'profile-commits-summary'));
    expect(summary).toContain('1 коммит');
    expect(summary).toContain('2 файла изменены');
    const toggle = must(matched.target, 'profile-commits-toggle');
    toggle.click();
    flushSync();
    expect(flat(must(matched.target, 'profile-commits'))).toContain('MATCH_COMMIT');
    const matchedPlan = must(matched.target, 'spawn-plan-task');
    expect(flat(matchedPlan)).toContain('#4 Точная');
    expect(flat(matchedPlan)).toContain('в работе');
    expect(matchedPlan.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);

    plan.clear();
    plan.apply(
      detail(task(5, 'Без исполнителя', 'in_progress', { executor_id: null }), {
        commits: [{ sha: 'ccccccc', subject: 'UNBOUND_COMMIT' }],
        files_changed: 1
      })
    );
    const unbound = mountCard(
      made(
        'mcp__canterlot__session_spawn',
        { title: 'Расчёт', brief: 'Проверить', plan_task: 5 },
        hub({ session_id: CHILD, status: 'started', subscribed: true, plan_task: { number: 5, linked: true } }),
        { session, conversationId: ME, events: () => [] as HubEvent[] }
      )
    );
    expect(role(unbound.target, 'profile-commits-summary')).toBeNull();
    expect(role(unbound.target, 'profile-commits-toggle')).toBeNull();
    expect(flat(unbound.target)).not.toContain('UNBOUND_COMMIT');

    plan.clear();
    plan.apply(
      detail(task(6, 'Чужой оркестратор', 'in_progress', { orchestrator_id: OTHER_ORCH, executor_id: CHILD }), {
        commits: [{ sha: 'ddddddd', subject: 'FOREIGN_ORCH_COMMIT' }],
        files_changed: 3
      })
    );
    const foreignOrch = mountCard(
      made(
        'mcp__canterlot__session_spawn',
        { title: 'Расчёт', brief: 'Проверить', plan_task: 6 },
        hub({ session_id: CHILD, status: 'started', subscribed: true, plan_task: { number: 6, linked: true } }),
        { session, conversationId: ME, events: () => [] as HubEvent[] }
      )
    );
    expect(role(foreignOrch.target, 'profile-commits-summary')).toBeNull();
    expect(flat(foreignOrch.target)).not.toContain('FOREIGN_ORCH_COMMIT');
    expect(flat(must(foreignOrch.target, 'spawn-plan-task'))).not.toContain('в работе');
  });

  it('exact_matched_loaded_plan_details_render_commits_but_bare_plan_tasks_do_not_invent_them', () => {
    putRow(CHILD, { title: 'Ревью' });
    plan.loaded(ME, [
      detail(task(7, 'Загруженная задача', 'in_progress', { executor_id: CHILD }), {
        commits: [
          { sha: 'eeeeeee', subject: 'LOADED_COMMIT' },
          { sha: 'fffffff', subject: 'SECOND_LOADED' }
        ],
        files_changed: 5
      })
    ]);
    const call = made(
      'mcp__canterlot__session_send',
      { session_id: CHILD, text: 'Проверь' },
      hub({ deduplicated: false, input_id: 'in-1', subscribed: true, target_paused: false, target_stopped: false }),
      { session, conversationId: ME }
    );
    const loaded = mountCard(call);
    const profile = must(loaded.target, 'session-profile');
    expect(flat(must(profile, 'profile-plan'))).toContain('#7 Загруженная задача');
    const summary = flat(must(profile, 'profile-commits-summary'));
    expect(summary).toContain('2 коммита');
    expect(summary).toContain('5 файлов изменено');
    must(profile, 'profile-commits-toggle').click();
    flushSync();
    expect(flat(must(profile, 'profile-commits'))).toContain('LOADED_COMMIT');
    expect(flat(must(profile, 'profile-commits'))).toContain('SECOND_LOADED');

    plan.clear();
    plan.apply(task(8, 'Обычная задача', 'in_progress', { executor_id: CHILD }));
    const bare = mountCard(
      made(
        'mcp__canterlot__session_send',
        { session_id: CHILD, text: 'Проверь' },
        hub({ deduplicated: false, input_id: 'in-2', subscribed: true, target_paused: false, target_stopped: false }),
        { session, conversationId: ME }
      )
    );
    const bareProfile = must(bare.target, 'session-profile');
    expect(flat(must(bareProfile, 'profile-plan'))).toContain('#8 Обычная задача');
    expect(role(bareProfile, 'profile-commits-summary')).toBeNull();
    expect(role(bareProfile, 'profile-commits-toggle')).toBeNull();
  });

  it('git_truncated_reports_observed_counts_in_russian_with_separate_incomplete_indication', () => {
    putRow(CHILD, { title: 'Ревью' });
    const response = (commits: number, files: number, truncated: boolean) =>
      hub({
        session: { id: CHILD, title: 'Ревью', harness: 'claude_code', model: 'opus[1m]' },
        activity: { state: 'idle', evidence: {}, since: '2026-11-07T10:01:00Z' },
        worktree: null,
        messages: [],
        messages_omitted: 0,
        last_run: { duration_ms: 60_000, git: { available: true, commits, files, truncated, dirty: false } }
      });
    const inspect = (commits: number, files: number, truncated: boolean) =>
      mountCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, response(commits, files, truncated), { session, conversationId: ME }));

    const truncated = inspect(3, 4, true);
    const profile = must(truncated.target, 'session-profile');
    const summary = flat(must(profile, 'profile-commits-summary'));
    expect(summary).toContain('3 коммита');
    expect(summary).toContain('4 файла изменены');
    expect(summary).not.toContain('более');
    const incomplete = flat(must(profile, 'profile-git-incomplete'));
    expect(incomplete.toLowerCase()).toContain('git');
    expect(incomplete.toLowerCase()).toContain('неполн');
    expect(flat(truncated.target)).not.toContain('более 3');
    expect(role(profile, 'profile-commits-toggle')).toBeNull();

    const zero = inspect(0, 0, true);
    const zeroProfile = must(zero.target, 'session-profile');
    const zeroSummary = flat(must(zeroProfile, 'profile-commits-summary'));
    expect(zeroSummary).toContain('0 коммитов');
    expect(zeroSummary).toContain('0 файлов изменено');
    expect(must(zeroProfile, 'profile-git-incomplete')).not.toBeNull();

    const complete = inspect(2, 1, false);
    const completeProfile = must(complete.target, 'session-profile');
    const completeSummary = flat(must(completeProfile, 'profile-commits-summary'));
    expect(completeSummary).toContain('2 коммита');
    expect(completeSummary).toContain('1 файл изменён');
    expect(role(completeProfile, 'profile-git-incomplete')).toBeNull();
  });

  it('sessions_list_disclosures_are_scoped_by_session_id_and_do_not_expand_another_row', () => {
    for (const [index, id] of [CHILD, OTHER].entries()) {
      putRow(id, { title: `Сессия ${index}` });
      plan.apply(
        detail(task(index + 1, 'Проверка', 'in_progress', { executor_id: id }), {
          commits: [{ sha: `sha000${index}`, subject: index ? 'OTHER_COMMIT' : 'FIRST_COMMIT' }],
          files_changed: 2
        })
      );
    }
    const sessions = [CHILD, OTHER].map((id, index) => ({
      id,
      title: `Сессия ${index}`,
      harness: 'claude_code',
      model: 'opus[1m]',
      is_self: false,
      activity: { state: 'working' }
    }));
    const call = made('mcp__canterlot__sessions_list', {}, hub({ sessions }), { session, conversationId: ME });
    const { target } = mountCard(call);
    const first = target.querySelector<HTMLElement>(`[data-session-id="${CHILD}"]`);
    const other = target.querySelector<HTMLElement>(`[data-session-id="${OTHER}"]`);
    expect(first).not.toBeNull();
    expect(other).not.toBeNull();
    must(first!, 'profile-commits-toggle').click();
    flushSync();
    expect(flat(first!)).toContain('FIRST_COMMIT');
    expect(flat(other!)).not.toContain('OTHER_COMMIT');
    expect(flat(other!)).not.toContain('FIRST_COMMIT');
    expect(must(other!, 'profile-commits-toggle').getAttribute('aria-expanded')).toBe('false');
    expect(flat(must(first!, 'profile-commits'))).not.toContain('OTHER_COMMIT');

    must(other!, 'profile-commits-toggle').click();
    flushSync();
    expect(flat(other!)).toContain('OTHER_COMMIT');
    expect(flat(must(first!, 'profile-commits'))).toContain('FIRST_COMMIT');
    expect(flat(must(first!, 'profile-commits'))).not.toContain('OTHER_COMMIT');
  });

  it('ui_clipping_marks_ellipsis_and_more_items_without_claiming_incomplete_git_data', () => {
    putRow(CHILD, { title: 'Ревью' });
    const long = 'Очень длинный заголовок коммита '.repeat(8);
    const commits = Array.from({ length: 25 }, (_, index) => ({
      sha: `abc${String(index).padStart(4, '0')}`,
      subject: index === 0 ? long : `Коммит ${index + 1}`
    }));
    plan.loaded(ME, [
      detail(task(9, 'Много коммитов', 'in_progress', { executor_id: CHILD }), {
        commits,
        files_changed: 0,
        commits_truncated: false
      })
    ]);
    const call = made(
      'mcp__canterlot__session_send',
      { session_id: CHILD, text: 'Проверь' },
      hub({ deduplicated: false, input_id: 'in-clip', subscribed: true, target_paused: false, target_stopped: false }),
      { session, conversationId: ME }
    );
    const { target } = mountCard(call);
    const profile = must(target, 'session-profile');
    const summary = flat(must(profile, 'profile-commits-summary'));
    expect(summary).toContain('25 коммитов');
    expect(summary).not.toContain('более');
    expect(role(profile, 'profile-git-incomplete')).toBeNull();
    must(profile, 'profile-commits-toggle').click();
    flushSync();
    const list = must(profile, 'profile-commits');
    expect(list.querySelectorAll('li')).toHaveLength(20);
    expect(flat(list)).toContain('…');
    expect(flat(profile)).toContain('ещё 5');
    expect(role(profile, 'profile-git-incomplete')).toBeNull();
  });
});

describe('profile evidence when the snapshot is incomplete', () => {
  it('does_not_contradict_an_explicit_linked_result_when_no_plan_snapshot_is_loaded', () => {
    putRow(CHILD);
    const result = hub({ session_id: CHILD, status: 'started', subscribed: true, plan_task: { number: 3, linked: true } });
    const { target } = mountCard(
      made('mcp__canterlot__session_spawn', { title: 'Расчёт', brief: 'Проверить', plan_task: 3 }, result, { session, conversationId: ME })
    );
    const row = must(target, 'spawn-plan-task');
    expect(flat(row)).toContain('#3');
    expect(flat(row)).not.toMatch(/не связана|закрыли|перенесли/);
    expect(row.querySelector('a')?.getAttribute('href')).toBe(`/plan/${ME}`);
    expect(role(target, 'profile-commits-summary')).toBeNull();
  });

  it('does_not_claim_the_task_was_closed_or_moved_while_awaiting_approval', () => {
    const result = hub({ status: 'pending_approval', request_id: 'demo-request', model: 'sample' });
    const { target } = mountCard(
      made('mcp__canterlot__session_spawn', { title: 'Расчёт', brief: 'Проверить', plan_task: 3 }, result, { session, conversationId: ME })
    );
    expect(flat(target)).not.toMatch(/не связана|закрыли|перенесли/);
    expect(role(target, 'profile-commits-summary')).toBeNull();
    expect(role(target, 'spawn-plan-task')).toBeNull();
  });

  it('queued_plan_task_stays_unknown_without_false_link_claims', () => {
    putRow(CHILD, { title: 'Расчёт' });
    plan.apply(task(3, 'Проверка', 'in_progress', { executor_id: CHILD }));
    const result = hub({
      status: 'queued',
      queue_id: 'demo-q',
      position: 1,
      reason: 'rate',
      detail: '10 spawns in the last hour; the next slot opens at 14:32 UTC',
      not_before: '2026-11-07T10:32:00Z'
    });
    const { target } = mountCard(
      made('mcp__canterlot__session_spawn', { title: 'Расчёт', brief: 'Проверить', plan_task: 3 }, result, { session, conversationId: ME })
    );
    expect(flat(target)).not.toMatch(/не связана|закрыли|перенесли/);
    expect(role(target, 'spawn-plan-task')).toBeNull();
    expect(role(target, 'profile-commits-summary')).toBeNull();
    expect(role(target, 'profile-commits-toggle')).toBeNull();
  });

  it('explicit_linked_false_refusal_keeps_its_own_message_without_commits', () => {
    putRow(CHILD, { title: 'Расчёт' });
    const result = hub({
      session_id: CHILD,
      status: 'started',
      subscribed: true,
      plan_task: { number: 3, linked: false }
    });
    const { target } = mountCard(
      made('mcp__canterlot__session_spawn', { title: 'Расчёт', brief: 'Проверить', plan_task: 3 }, result, { session, conversationId: ME })
    );
    const row = must(target, 'spawn-plan-task');
    expect(flat(row)).toContain('#3');
    expect(flat(row)).toContain('не связана');
    expect(role(target, 'profile-commits-summary')).toBeNull();
    expect(role(target, 'profile-commits-toggle')).toBeNull();
  });

  it('does_not_claim_a_mismatched_inspection_was_successful', () => {
    putRow(CHILD);
    const result = hub({ session: { id: OTHER, title: 'Другая сессия' } });
    const call = made('mcp__canterlot__session_inspect', { session_id: CHILD }, result, { session, conversationId: ME });
    const { target, resolved } = mountCard(call);
    expect(role(target, 'inspect-identity-error')).not.toBeNull();
    expect(resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
    const neutral = mountCard(
      made('mcp__canterlot__session_inspect', { session_id: CHILD }, result, { session, conversationId: ME, root: false })
    );
    expect(role(neutral.target, 'inspect-identity-error')).not.toBeNull();
    expect(neutral.resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
  });

  it('does_not_attach_page_evidence_from_another_block_of_the_same_session', () => {
    putRow(CHILD);
    const result = hub({
      session_id: CHILD,
      block: { id: 'b-other', block_kind: 'tool_result', text: 'demo', offset: 0, next_offset: 4, total_bytes: 8, state: 'final' }
    });
    const { target, resolved } = mountCard(
      made('mcp__canterlot__session_inspect', { session_id: CHILD, block_id: 'b-requested' }, result, { session, conversationId: ME })
    );
    expect(role(target, 'inspect-page')).toBeNull();
    expect(role(target, 'inspect-identity-error')).not.toBeNull();
    expect(flat(target)).not.toMatch(/вывод инструмента|есть следующая страница/);
    expect(resolved.line).not.toMatch(/^Посмотрела|^Прочитала/);
  });
});
