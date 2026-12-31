import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { resolveCard, cardDef, cardIds, cardNoise, cardQuiet } from '../../../../src/lib/timeline/cards/registry';
import AcceptCard from '../../../../src/lib/timeline/cards/AcceptCard.svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { CANTERLOT_MCP_NAMES, toolId } from '../../../../src/lib/timeline/cards/toolId';
import { spawnWord, queueLine, placeLine, type SpawnData, acceptFacts, acceptWord, type AcceptData } from '../../../../src/lib/timeline/cards/defs/sessions';
import type { TodoData } from '../../../../src/lib/timeline/cards/defs/todo';
import { parseLimits, type LimitsData } from '../../../../src/lib/timeline/cards/defs/limits';
import type { AlarmListData } from '../../../../src/lib/timeline/cards/defs/alarms';
import type { SessionFacts } from '../../../../src/lib/timeline/cards/types';
import type { HubEvent } from '../../../../src/lib/timeline/hubEvent';
import { callBlock, hub, made, resultBlock } from './helpers';
import { cardCall } from '../../../../src/lib/timeline/cards/call';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const CHILD = '01a1b3b9-406e-7682-a3db-31c68b993844';
const rows: Record<string, SessionFacts> = {
  [CHILD]: { id: CHILD, title: 'Карточки ленты', state: 'working', accepted: false, harness: 'claude_code', model: 'opus[1m]' },
  t5: { id: 't5', title: 'T5', state: 'idle', accepted: false, harness: 'codex', model: 'gpt-6.1-sol' },
  t6: { id: 't6', title: 'T6', state: 'working', accepted: false, harness: 'codex', model: 'gpt-6.1-sol' }
};
const session = (id: string) => rows[id] ?? null;

function card<D>(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: D }) | null;
}

const BRIEF = 'Сделай карточки ленты\n\nПодробности: реестр, нормализатор, тесты.';

describe('delegate start', () => {
  const input = { title: 'Карточки ленты', brief: BRIEF, harness: 'claude_code', model: 'opus[1m]', effort: 'high', isolated: true };

  it('started_reads_in_her_voice_with_executor_branch_and_live_child_state', () => {
    const answer = hub({ permission_mode: 'bypass', session_id: CHILD, status: 'started', subscribed: true, worktree: { branch: 'canterlot/8b993844', path: '/w' } }, 'Session created.');
    const resolved = card<SpawnData>(made('mcp__canterlot__session_spawn', input, answer, { session }))!;
    expect(resolved.line).toBe('Запустила «Карточки ленты»');
    expect(resolved.data.executor).toBe('Opus 1M · высокое');
    expect(placeLine(resolved.data)).toBe('отдельная копия, ветка canterlot/8b993844');
    expect(resolved.link).toEqual({ text: '«Карточки ленты»', href: `/c/${CHILD}` });
    expect(spawnWord(made('canterlot_session_spawn', input, answer, { session }), resolved.data, NOW)).toEqual({ word: 'работает', tone: 'accent', live: true });
  });

  it('a_start_on_another_machine_names_that_machine_and_a_local_one_stays_silent', () => {
    const remote = hub({ machine_name: 'machine-b', permission_mode: 'ask', session_id: CHILD, status: 'started', subscribed: true }, 'Session created.');
    const resolved = card<SpawnData>(made('mcp__canterlot__session_spawn', { ...input, isolated: false, machine: 'machine-b', workdir: '/h/u/proj' }, remote, { session }))!;
    expect(resolved.data.machine).toBe('machine-b');
    expect(placeLine(resolved.data)).toBe('машина machine-b');
    const isolated = hub({ machine_name: 'machine-b', session_id: CHILD, status: 'started', worktree: { branch: 'canterlot/x', path: '/w' } });
    const withCopy = card<SpawnData>(made('mcp__canterlot__session_spawn', { ...input, machine: 'machine-b', workdir: '/h/u/proj' }, isolated, { session }))!;
    expect(placeLine(withCopy.data)).toBe('машина machine-b · отдельная копия, ветка canterlot/x');
    const local = card<SpawnData>(made('mcp__canterlot__session_spawn', input, hub({ session_id: CHILD, status: 'started' }), { session }))!;
    expect(local.data.machine).toBe('');
    expect(placeLine(local.data)).toBe('отдельная копия');
  });

  it('a_delegate_speaks_neutrally', () => {
    const answer = hub({ session_id: CHILD, status: 'started' });
    const call = made('canterlot.session_spawn', input, answer, { session, root: false });
    expect(resolveCard(call, NOW)!.line).toBe('Запуск делегата «Карточки ленты»');
  });

  it('routed_start_takes_the_executor_from_the_hub_choice', () => {
    const answer = hub({ routing: { effort: 'high', harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', policy_revision: 0, task_type: 'bugfix' }, session_id: CHILD, status: 'started' });
    const resolved = card<SpawnData>(made('mcp__canterlot__session_spawn', { brief: 'x', route: { task_type: 'bugfix' } }, answer))!;
    expect(resolved.data.route).toBe('bugfix');
    expect(resolved.data.executor).toBe('deepseek-v4.1-flash · высокое');
    expect(resolved.data.routing).not.toBeNull();
  });

  it('pending_approval_waits_for_the_owner_and_turns_live_after_the_hub_event', () => {
    const answer = hub({ request_id: 'req-1', status: 'pending_approval' }, "This harness or model is outside the owner's list.");
    const call = made('mcp__canterlot__session_spawn', input, answer, { session });
    const resolved = card<SpawnData>(call)!;
    expect(resolved.line).toBe('Попросила разрешения на запуск «Карточки ленты»');
    expect(spawnWord(call, resolved.data, NOW)).toMatchObject({ word: 'ждёт владельца', tone: 'warning' });
    const allowed: HubEvent = { kind: 'approval', decision: 'allowed', request_id: 'req-1', session_id: CHILD } as HubEvent;
    const later = made('mcp__canterlot__session_spawn', input, answer, { session, events: () => [allowed] });
    const after = card<SpawnData>(later)!;
    expect(after.data.status).toBe('started');
    expect(spawnWord(later, after.data, NOW).word).toBe('работает');
  });

  it('queued_shows_the_reason_and_the_next_slot', () => {
    const answer = hub({ detail: '10 spawns in the last hour; the next slot opens at 14:32 UTC', expires_at: '2026-11-08T10:00:00Z', not_before: '2026-11-07T10:32:00Z', position: 1, queue_id: 'q', reason: 'rate' });
    const call = made('mcp__canterlot__session_spawn', input, answer.replace('"position"', '"status": "queued",\n  "position"'));
    const resolved = card<SpawnData>(call)!;
    expect(resolved.line).toBe('Поставила в очередь «Карточки ленты»');
    expect(queueLine(resolved.data, NOW)).toMatch(/^Запуск в очереди: частота запусков/);
    expect(spawnWord(call, resolved.data, NOW).word).toMatch(/^следующий в \d{2}:\d{2}$/);
  });

  it('error_names_the_hub_message', () => {
    const call = cardCall(callBlock('mcp__canterlot__session_spawn', input), resultBlock('spawn_depth_exceeded: Spawn depth limit reached', { summary: 'error' }), { root: true });
    const resolved = card<SpawnData>(call)!;
    expect(resolved.line).toBe('Не запустила «Карточки ленты»');
    expect(resolved.data.error).toBe('Spawn depth limit reached');
  });

  it('a_brief_cut_by_the_history_page_still_shows_its_first_line', () => {
    const text = JSON.stringify({ ...input, brief: `${BRIEF}\n${'x'.repeat(5000)}` }).slice(0, 4096);
    const call = cardCall(callBlock('mcp__canterlot__session_spawn', text, { truncated: true }), resultBlock(hub({ session_id: CHILD, status: 'started' })), { root: true });
    const resolved = card<SpawnData>(call)!;
    expect(resolved.data.briefCut).toBe(true);
    expect(resolved.data.brief.startsWith('Сделай карточки ленты')).toBe(true);
  });

  it('running_start_has_no_answer_yet', () => {
    const block = callBlock('mcp__canterlot__session_spawn', input);
    const call = cardCall(block, null, { root: true, working: true });
    const resolved = card<SpawnData>(call)!;
    expect(resolved.data.status).toBe('running');
    expect(resolved.line).toBe('Запускает «Карточки ленты»');
  });
});

describe('accept', () => {
  it('reads_the_outcome_from_the_hub_events_of_the_feed', () => {
    const events: HubEvent[] = [
      { kind: 'session_result', session_id: CHILD, commits: [{ sha: 'a', subject: 'x' }, { sha: 'b', subject: 'y' }, { sha: 'c', subject: 'z' }] } as unknown as HubEvent,
      { kind: 'accepted', session_id: CHILD, worktree: 'removed', branch: 'canterlot/8b993844', branch_kept: true } as HubEvent
    ];
    const call = made('mcp__canterlot__session_accept', { session_id: CHILD }, hub({ status: 'stopping' }, 'The session is being stopped.'), { session, events: () => events });
    const resolved = card<AcceptData>(call)!;
    expect(resolved.line).toBe('Приняла «Карточки ленты»');
    expect(acceptFacts(resolved.data)).toEqual(['3 коммита', 'рабочая копия убрана', 'ветка canterlot/8b993844 оставлена']);
    expect(acceptWord(call, resolved.data).word).toBe('остановлена');
  });

  it('stopping_turns_into_stopped_when_the_child_row_stops', () => {
    const live = { ...rows[CHILD]!, state: 'working' };
    const call = made('canterlot_session_accept', { session_id: CHILD }, hub({ status: 'stopping' }), { session: () => live, root: false });
    const resolved = card<AcceptData>(call)!;
    expect(resolved.line).toBe('Приёмка «Карточки ленты»');
    expect(acceptWord(call, resolved.data).word).toBe('останавливается');
    live.state = 'stopped';
    expect(acceptWord(call, resolved.data).word).toBe('остановлена');
  });

  it('stopping_with_a_live_child_is_already_accepted_in_her_voice', () => {
    const live = { ...rows[CHILD]!, state: 'working' };
    const call = made('canterlot_session_accept', { session_id: CHILD }, hub({ status: 'stopping' }), { session: () => live });
    const resolved = card<AcceptData>(call)!;
    expect(resolved.line).toBe('Приняла «Карточки ленты»');
    expect(acceptWord(call, resolved.data)).toEqual({ word: 'останавливается', tone: 'accent', live: true });
  });

  it('a_running_accept_without_an_answer_does_not_claim_completion', () => {
    const call = cardCall(callBlock('canterlot_session_accept', { session_id: CHILD }), null, { root: true, working: true, session });
    const resolved = card<AcceptData>(call)!;
    expect(resolved.line).toBe('Принимает «Карточки ленты»');
    expect(resolved.word).toMatchObject({ word: 'идёт', live: true });
    expect(acceptWord(call, resolved.data)).toEqual({ word: 'принимается', tone: 'accent', live: true });

    const neutral = cardCall(callBlock('canterlot_session_accept', { session_id: CHILD }), null, { root: false, working: true, session });
    expect(resolveCard(neutral, NOW)!.line).toBe('Приёмка «Карточки ленты»');
  });

  it('an_interrupted_accept_says_so_and_an_error_keeps_its_word', () => {
    const cutCall = cardCall(callBlock('canterlot_session_accept', { session_id: CHILD }, { state: 'incomplete' }), null, { root: true, session });
    const cut = card<AcceptData>(cutCall)!;
    expect(cut.line).toBe('Не успела принять «Карточки ленты»');
    expect(cut.word).toMatchObject({ word: 'прервано', tone: 'warning' });
    expect(acceptWord(cutCall, cut.data)).toEqual({ word: 'прервано', tone: 'warning', live: false });

    const failedCall = cardCall(
      callBlock('canterlot_session_accept', { session_id: CHILD }),
      resultBlock('internal: accept is unavailable', { summary: 'error' }),
      { root: true, session }
    );
    const failed = card<AcceptData>(failedCall)!;
    expect(failed.line).toBe('Не приняла «Карточки ленты»');
    expect(failed.word).toMatchObject({ word: 'ошибка', tone: 'danger' });
    expect(acceptWord(failedCall, failed.data)).toEqual({ word: 'ошибка', tone: 'danger', live: false });
  });
});

describe('accept card mounted', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it('mounts_a_running_accept_title_that_agrees_with_its_status', () => {
    const call = cardCall(callBlock('canterlot_session_accept', { session_id: CHILD }), null, { root: true, working: true, session });
    const resolved = resolveCard(call, NOW)!;
    const env = { open: false, onToggle: () => undefined, load: async () => ({ text: '', offset: 0, total: 0 }), now: NOW, working: false, links: new Map(), background: null, conversationId: 'conv-1', folds: new FeedFolds(), icon: null, requested: false } as unknown as CardEnv;
    instance = mount(AcceptCard, { target: document.body, props: { call, data: resolved.data as AcceptData, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: false, env } });
    flushSync();
    expect(document.body.textContent).toContain('Принимает «Карточки ленты»');
    expect(document.body.textContent).toContain('принимается');
    expect(document.body.textContent).not.toContain('Приняла «');
  });
});

describe('send and look-ups', () => {
  it('send_names_the_target_and_subscription', () => {
    const call = made('mcp__canterlot__session_send', { session_id: CHILD, text: 'Продолжай со следующего пункта' }, hub({ deduplicated: false, input_id: 'i', subscribed: true, target_paused: false, target_stopped: false }), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Написала «Карточки ленты»');
    expect((resolved.data as { subscribed: boolean }).subscribed).toBe(true);
  });

  it('inspect_reads_the_state_word', () => {
    const answer = hub({ activity: { state: 'waiting_for_user', evidence: {} }, session: { id: CHILD, title: 'Карточки ленты' }, messages: [] });
    expect(resolveCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, answer), NOW)!.line).toBe('Посмотрела «Карточки ленты» · задала вопрос');
  });

  it('sessions_list_counts_states_without_itself', () => {
    const sessions = [
      { id: 'me', is_self: true, title: 'Я', activity: { state: 'working' } },
      { id: 'a', title: 'A', activity: { state: 'working' } },
      { id: 'b', title: 'B', activity: { state: 'working' } },
      { id: 'c', title: 'C', activity: { state: 'working' } },
      { id: 'd', title: 'D', activity: { state: 'idle' } },
      { id: 'e', title: 'E', activity: { state: 'idle' } }
    ];
    const line = resolveCard(made('canterlot_sessions_list', {}, hub({ queued_spawns: { count: 0, nearest: null }, sessions })), NOW)!.line;
    expect(line).toBe('Сессии: 3 работают, 2 ждут сообщения');
  });

  it('wait_reports_what_it_waited_for', () => {
    const line = resolveCard(made('mcp__canterlot__session_wait', { session_id: CHILD }, hub({ event_suppressed: false, state: 'idle', summary: '…', timed_out: false }), { session }), NOW)!.line;
    expect(line).toBe('Дождалась «Карточки ленты» · завершена');
  });

  it('control_tools_say_one_fact', () => {
    expect(resolveCard(made('mcp__canterlot__session_stop', { session_id: CHILD }, hub({ session_id: CHILD, status: 'stopping', worktree_kept: true }), { session }), NOW)!.line).toBe('Попросила остановить «Карточки ленты» · копия сохранена');
    expect(resolveCard(made('mcp__canterlot__session_interrupt', { session_id: CHILD }, hub({ status: 'interrupted' }), { session, root: false }), NOW)!.line).toBe('Прерывание хода «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__nudge_set', { session_id: CHILD, max_nudges: 2, idle_minutes: 5 }, hub({ rule: {}, state: 'watching' }), { session }), NOW)!.line).toBe('Подталкивание «Карточки ленты» · до 2 раз подряд, после 5 мин тишины');
    expect(resolveCard(made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', status: 'cancelled' })), NOW)!.line).toBe('Отменила запуск из очереди');
    expect(resolveCard(made('mcp__canterlot__route_preview', { task_type: 'bugfix' }, hub({ decision: { harness: 'codex', model: 'gpt-6.1-sol', effort: 'high' } })), NOW)!.line).toBe('Маршрут «bugfix»: GPT-6.1 Sol · высокое');
    expect(resolveCard(made('mcp__canterlot__canterlot_preset_apply', { id: 'clean' }, hub({ applies: 'next_turn', id: 'clean', revision: null })), NOW)!.line).toBe('Применила пресет «Без инструкций»');
    expect(resolveCard(made('mcp__canterlot__session_subscribe', { session_id: CHILD }, hub({ current_state: 'working', subscribed: true }), { session }), NOW)!.line).toBe('Подписалась на «Карточки ленты»');
  });
});

describe('todo', () => {
  const before = { todos: [{ content: 'Нормализатор', status: 'in_progress', activeForm: 'Пишу' }, { content: 'Реестр', status: 'pending', activeForm: 'Пишу' }, { content: 'Тесты', status: 'pending', activeForm: 'Пишу' }] };
  const after = { todos: [{ content: 'Нормализатор', status: 'completed', activeForm: 'Пишу' }, { content: 'Реестр', status: 'in_progress', activeForm: 'Пишу' }, { content: 'Тесты', status: 'pending', activeForm: 'Пишу' }, { content: 'Видео', status: 'pending', activeForm: 'Пишу' }] };

  it('diffs_against_the_previous_call_of_the_same_lane', () => {
    const previous = callBlock('TodoWrite', before);
    const call = made('TodoWrite', after, 'Todos have been modified successfully.', { previous: () => previous });
    const resolved = card<TodoData>(call)!;
    expect(resolved.data.done).toBe(1);
    expect(resolved.data.total).toBe(4);
    expect(resolved.data.closed.map((item) => item.text)).toEqual(['Нормализатор']);
    expect(resolved.data.added.map((item) => item.text)).toEqual(['Видео']);
    expect(resolved.data.current?.text).toBe('Реестр');
    expect(resolved.line).toBe('Задачи · 1 из 4 · готово «Нормализатор» · новых 1');
  });

  it('pi_todo_write_with_the_content_shape_diffs_like_the_others', () => {
    const previous = callBlock('todo_write', { todos: [{ content: 'Прочитать вход', status: 'in_progress' }, { content: 'Написать тест', status: 'pending' }] });
    const call = made(
      'todo_write',
      {
        todos: [
          { content: 'Прочитать вход', status: 'completed' },
          { content: 'Написать тест', status: 'in_progress' },
          { content: 'Отправить отчёт', status: 'pending' },
          { content: 'Отменить лишнее', status: 'cancelled' }
        ]
      },
      'Task list updated: 4 items.',
      { previous: () => previous }
    );
    const resolved = card<TodoData>(call)!;
    expect(resolved.data.done).toBe(1);
    expect(resolved.data.total).toBe(3);
    expect(resolved.data.closed.map((item) => item.text)).toEqual(['Прочитать вход']);
    expect(resolved.data.added.map((item) => item.text)).toEqual(['Отправить отчёт', 'Отменить лишнее']);
    expect(resolved.line).toBe('Задачи · 1 из 3 · готово «Прочитать вход» · новых 2');
  });

  it('opencode_list_without_a_previous_call_has_no_diff_and_counts_cancelled_out', () => {
    const call = made('todowrite', { todos: [{ content: 'a', status: 'completed', priority: 'high', id: '1' }, { content: 'b', status: 'cancelled', priority: 'low', id: '2' }, { content: 'c', status: 'pending', priority: 'low', id: '3' }] }, '[]');
    const resolved = card<TodoData>(call)!;
    expect(resolved.data.compared).toBe(false);
    expect(resolved.line).toBe('Задачи · 1 из 2');
  });
});

describe('alarms', () => {
  it('session_alarm_uses_titles_and_plural_verbs', () => {
    const answer = hub({ alarm_id: 'a1', condition: 'sessions t5, t6 settle in idle; deadline', deadline_at: '2026-11-07T18:00:00.000Z', replaced: null, state: 'armed' }, 'Alarm armed.');
    const call = made('mcp__canterlot__alarm_set', { when: { kind: 'session_state', session_ids: ['t5', 't6'], states: ['idle'], all: true } }, answer, { session });
    const line = resolveCard(call, NOW)!.line;
    expect(line).toMatch(/^Будильник · когда «T5» и «T6» закончат · до \d{2}:\d{2}$/);
  });

  it('file_alarm_reuses_the_alarm_strip_wording', () => {
    const answer = hub({ alarm_id: 'a2', condition: 'file /tmp/gate.rc appears', deadline_at: '2026-11-07T18:00:00.000Z', fired_at: null, replaced: null, state: 'armed' });
    const line = resolveCard(made('mcp__canterlot__alarm_set', { when: { kind: 'file', path: '/tmp/gate.rc' } }, answer), NOW)!.line;
    expect(line).toMatch(/^Будильник · когда появится \/tmp\/gate\.rc · до \d{2}:\d{2}$/);
  });

  it('cancel_and_list', () => {
    expect(resolveCard(made('mcp__canterlot__alarm_cancel', { key: 'gate' }, hub({ alarm: null, result: 'cancelled' })), NOW)!.line).toBe('Будильник «gate» отменён');
    const alarms = [{ alarm_id: 'x', kind: 'at', state: 'armed', fires_at: '2026-11-07T15:00:00.000Z', session_ids: [], states: [], only_on_timeout: false, batch: false, condition: 'at', note_bytes: 0, conversation_id: 'c', created_at: '2026-11-07T10:00:00Z' }];
    expect(resolveCard(made('mcp__canterlot__alarm_list', {}, hub({ alarms })), NOW)!.line).toMatch(/^Будильники: 1 взведён · ближайший в \d{2}:\d{2}$/);
  });

  it('a_running_call_does_not_claim_there_are_no_alarms_or_that_one_was_cancelled', () => {
    const list = resolveCard(made('mcp__canterlot__alarm_list', {}, null, { working: true }), NOW)!;
    expect(list.line).toBe('Чтение будильников');
    expect(list.word).toMatchObject({ word: 'идёт', live: true });
    const cancel = resolveCard(made('mcp__canterlot__alarm_cancel', { key: 'gate' }, null, { working: true }), NOW)!;
    expect(cancel.line).toBe('Отмена будильника «gate»');
    expect(cancel.word).toMatchObject({ word: 'идёт', live: true });
  });

  it('a_hub_error_is_a_card_with_the_reason_and_not_an_empty_list', () => {
    const call = cardCall(callBlock('mcp__canterlot__alarm_list', {}), resultBlock('internal: alarms are unavailable', { summary: 'error' }), { root: true });
    const resolved = card<AlarmListData>(call)!;
    expect(resolved.line).toBe('Будильники не прочитаны: alarms are unavailable');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(resolved.data.alarms).toEqual([]);
  });

  it('an_already_fired_file_alarm_is_not_a_future_wait', () => {
    const answer = hub({ state: 'fired', alarm_id: 'a1', deadline_at: '2026-11-08T10:00:00Z', fired_at: '2026-11-07T10:00:00Z', condition: 'file /tmp/x appears', replaced: null });
    const fired = resolveCard(made('mcp__canterlot__alarm_set', { when: { kind: 'file', path: '/tmp/x' } }, answer), NOW)!;
    expect(fired.line).toBe('Будильник: появился /tmp/x');
    expect(fired.word).toEqual({ word: 'уже сработал', tone: 'success' });
    const satisfied = resolveCard(made('mcp__canterlot__alarm_set', { when: { kind: 'file', path: '/tmp/x' }, only_on_timeout: true }, hub({ state: 'satisfied', alarm_id: 'a2', deadline_at: '2026-11-08T10:00:00Z', condition: 'file /tmp/x appears' })), NOW)!;
    expect(satisfied.line).toBe('Будильник: условие уже выполнено');
    expect(satisfied.word).toEqual({ word: 'уже выполнено', tone: 'success' });
  });

  it('a_running_alarm_without_a_deadline_has_no_dangling_until', () => {
    const file = resolveCard(made('mcp__canterlot__alarm_set', { when: { kind: 'file', path: '/tmp/x' } }, null, { working: true }), NOW)!;
    expect(file.line).toBe('Будильник · когда появится /tmp/x');
    const watch = resolveCard(made('mcp__canterlot__alarm_set', { when: { kind: 'file', path: '/tmp/x' }, only_on_timeout: true }, null, { working: true }), NOW)!;
    expect(watch.line).toBe('Сторож · когда появится /tmp/x');
    expect(watch.line).not.toContain('до');
  });
});

describe('share, limits, web, tools', () => {
  it('share_file_takes_title_and_files_of_the_block', () => {
    const block = callBlock('mcp__canterlot__share_file', { path: '/tmp/feed-cards/video.mp4', title: 'Видео карточек', note: 'Телефон, тёмная тема' });
    block.files = [{ attachment_id: 'att', name: 'video.mp4', mime: 'video/mp4', size: 4_000_000, title: 'Видео карточек', note: 'Телефон, тёмная тема' }];
    const call = cardCall(block, resultBlock(hub({ attachment_id: 'att', kind: 'video', mime: 'video/mp4', name: 'video.mp4', note: '', size: 4_000_000, status: 'shared', title: '' })), { root: true });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Передала файл «Видео карточек»');
    expect((resolved.data as { note: string }).note).toBe('Телефон, тёмная тема');
  });

  it('limits_parse_the_report_text', () => {
    const text = 'Claude API budget: five-hour window 15% used, resets 2026-10-31 11:20 UTC; weekly window 39% used, resets 2026-11-03 01:00 UTC; Fable weekly window 5% used, resets 2026-11-03 01:00 UTC.\nCodex API budget: five-hour window 4.1% used; weekly window 83% used, resets 2026-11-10 08:00 UTC.\nOpenCode API budget: no limit data yet.\nObserved: claude just now, codex 29 min ago.';
    const resolved = card<LimitsData>(made('mcp__canterlot__canterlot_limits', {}, text))!;
    expect(resolved.data.rows.map((row) => row.label)).toEqual(['Claude', 'Codex', 'OpenCode']);
    expect(resolved.data.rows[1]!.meters[1]).toMatchObject({ window: 'week', text: '17%', tone: 'warning' });
    expect(resolved.data.rows[0]!.meters[2]).toMatchObject({ window: 'fable', text: '95%' });
    expect(resolved.line).toBe('Лимиты · Claude 5ч 85%, нед 61%, Fable 95% · Codex 5ч 96%, нед 17% · OpenCode нет данных');
  });

  it('limits_parse_any_header_of_the_report_without_a_list_of_names', () => {
    const text = 'Kimi API budget: five-hour window 28% used; monthly window 3% used.\nOpenCode API budget (b-opencode): weekly window 70% used.\nOpenCode API budget (owner): weekly window 12% used.\npi API budget: no limit data yet.\nOpenCode status: minor outage; https://status.example.com\nObserved: kimi just now.';
    const resolved = card<LimitsData>(made('mcp__canterlot__canterlot_limits', {}, text))!;
    expect(resolved.data.rows.map((row) => [row.provider, row.label])).toEqual([['kimi', 'Kimi'], ['opencode', 'OpenCode (b-opencode)'], ['opencode', 'OpenCode (owner)'], ['pi', 'pi']]);
    expect(resolved.data.rows[0]!.meters.map((meter) => meter.window)).toEqual(['five', 'month']);
    expect(resolved.data.rows[3]!.empty).toBe(true);
  });

  it('limits_parse_the_plan_after_the_provider_label', () => {
    const text =
      'Claude API budget, plan Claude Max 20x: five-hour window 15% used, resets 2026-10-31 11:20 UTC; weekly window 39% used, resets 2026-11-03 01:00 UTC.\n' +
      'Codex API budget (work), plan ChatGPT Plus: five-hour window 4.1% used; weekly window 83% used, resets 2026-11-10 08:00 UTC.\n' +
      'Kimi API budget: five-hour window 28% used; monthly window 3% used.';
    const resolved = card<LimitsData>(made('mcp__canterlot__canterlot_limits', {}, text))!;
    expect(resolved.data.rows.map((row) => [row.label, row.plan])).toEqual([
      ['Claude', 'Claude Max 20x'],
      ['Codex (work)', 'ChatGPT Plus'],
      ['Kimi', undefined]
    ]);
    expect(resolved.data.rows.map((row) => row.meters.map((meter) => meter.window))).toEqual([
      ['five', 'week'],
      ['five', 'week'],
      ['five', 'month']
    ]);
    expect(resolved.line).toBe('Лимиты · Claude 5ч 85%, нед 61% · Codex (work) 5ч 96%, нед 17% · Kimi 5ч 72%, мес 97%');
  });

  it('limits_parse_every_report_header_asserted_by_the_hub', () => {
    // Зеркало assert! из crates/canterlot-hub/tests/it/limits_plan.rs
    // (the_plan_label_reaches_the_limits_view_events_snapshot_and_report).
    const samples = [
      'Claude API budget, plan Claude Max 20x: weekly window',
      'Codex API budget, plan ChatGPT Plus: weekly window',
      'OpenCode API budget: weekly window'
    ];
    const parsed = parseLimits(samples.join('\n'));
    expect(parsed.map((row) => [row.label, row.plan])).toEqual([
      ['Claude', 'Claude Max 20x'],
      ['Codex', 'ChatGPT Plus'],
      ['OpenCode', undefined]
    ]);
  });

  it('limits_a_hub_error_is_a_card_with_the_reason', () => {
    const call = cardCall(callBlock('mcp__canterlot__canterlot_limits', {}), resultBlock('provider_error: the provider is down', { summary: 'error' }), { root: true });
    const resolved = card<LimitsData>(call)!;
    expect(resolved.line).toBe('Лимиты не прочитаны: the provider is down');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(resolved.data).toMatchObject({ rows: [], error: 'the provider is down' });
  });

  it('web_search_counts_links_and_fetch_names_the_domain', () => {
    const result = 'Web search results for query: "svelte boundary"\n\nLinks: [{"title":"Boundary","url":"https://svelte.dev/docs/svelte/svelte-boundary"},{"title":"x","url":"https://github.com/x"}]\n\nSummary';
    expect(resolveCard(made('WebSearch', { query: 'svelte boundary' }, result), NOW)!.line).toBe('Искала: svelte boundary · 2 ссылки');
    const page = resolveCard(made('WebFetch', { url: 'https://www.svelte.dev/docs/svelte/svelte-boundary', prompt: 'x' }, '# <svelte:boundary>\n\nText'), NOW)!;
    expect(page.line).toBe('Открыла svelte.dev · <svelte:boundary>');
    expect(page.link).toEqual({ text: 'svelte.dev', href: 'https://www.svelte.dev/docs/svelte/svelte-boundary', external: true });
  });

  it('codex_web_search_counts_links_in_the_call_text_not_the_input', () => {
    const results = 'Boundary — https://svelte.dev/docs/svelte/svelte-boundary\n';
    const codex = cardCall(callBlock('web_search', results, { summary: 'svelte boundary' }), null, { root: true });
    expect(resolveCard(codex, NOW)!.line).toBe('Искала: svelte boundary · 1 ссылка');
    const codexUrlQuery = cardCall(callBlock('web_search', results, { summary: 'https://svelte.dev/docs' }), null, { root: true });
    expect(resolveCard(codexUrlQuery, NOW)!.line).toBe('Искала: https://svelte.dev/docs · 1 ссылка');
    const claudeUrlOnly = made('WebSearch', { query: 'https://svelte.dev/docs' }, 'No links here');
    expect(resolveCard(claudeUrlOnly, NOW)!.line).toBe('Искала: https://svelte.dev/docs');
    const both = cardCall(callBlock('web_search', 'A — https://a.example/1\nB — https://b.example/2\n', { summary: 'q' }), resultBlock('A — https://a.example/1\n'), { root: true });
    expect(resolveCard(both, NOW)!.line).toBe('Искала: q · 1 ссылка');
    const malformed = cardCall(callBlock('web_search', 'Links: [{"title":}', { summary: 'q' }), null, { root: true });
    expect(resolveCard(malformed, NOW)!.line).toBe('Искала: q');
    const opencode = made('websearch', { query: 'svelte boundary' }, 'Found 2 results:\nhttps://svelte.dev/docs\nhttps://github.com/x');
    expect(resolveCard(opencode, NOW)!.line).toBe('Искала: svelte boundary · 2 ссылки');
  });

  it('external_card_links_are_http_only_other_schemes_stay_text', () => {
    // Адрес приходит из аргументов вызова: схема приложения по касанию открыла бы чужую программу.
    for (const url of ['intent://scan.example/#Intent;scheme=zxing;package=com.example;end', 'myapp://open.example/path', 'ftp://files.example/a']) {
      const page = resolveCard(made('WebFetch', { url, prompt: 'x' }, 'Text'), NOW)!;
      expect(page.line, url).toContain(new URL(url).hostname);
      expect(page.link, url).toBeNull();
    }
    const story = resolveCard(made('mcp__plugin_taiga_taiga__taiga_userstory_update', { ref: 123, subject: 'Карточки ленты' }, hub({ ref: 123, subject: 'Карточки ленты', permalink: 'intent://taiga.example/project/x/us/123#Intent;end' })), NOW)!;
    expect(story.line).toBe('Taiga · обновила историю #123 «Карточки ленты»');
    expect(story.link).toBeNull();
  });

  it('skill_taiga_context7', () => {
    expect(resolveCard(made('Skill', { skill: 'superpowers:brainstorming' }, 'Launching skill'), NOW)!.line).toBe('Навык: brainstorming');
    expect(resolveCard(made('skill', { name: 'brainstorming' }, ''), NOW)!.line).toBe('Навык: brainstorming');
    const story = resolveCard(made('mcp__plugin_taiga_taiga__taiga_userstory_update', { ref: 123, subject: 'Карточки ленты' }, hub({ ref: 123, subject: 'Карточки ленты', permalink: 'https://taiga.example/project/x/us/123' })), NOW)!;
    expect(story.line).toBe('Taiga · обновила историю #123 «Карточки ленты»');
    expect(story.link).toEqual({ text: '#123', href: 'https://taiga.example/project/x/us/123', external: true });
    expect(resolveCard(made('mcp__plugin_taiga_taiga__taiga_comment_add', { object_type: 'task', ref: 45, text: 'ok' }, '{}'), NOW)!.line).toBe('Taiga · комментарий к задаче #45');
    expect(resolveCard(made('taiga_taiga_userstory_update', { ref: 7 }, '{}', { root: false }), NOW)!.line).toBe('Taiga · обновление истории #7');
    expect(resolveCard(made('mcp__plugin_context7_context7__query-docs', { libraryId: '/vercel/next.js', query: 'routing' }, 'docs'), NOW)!.line).toBe('Документация: next.js — routing');
    expect(resolveCard(made('mcp__plugin_context7_context7__resolve-library-id', { libraryName: 'svelte' }, 'ids'), NOW)!.line).toBe('Документация: поиск библиотеки svelte');
  });

  it('question_without_input_reads_the_answer_from_the_cli_text', () => {
    const resolved = resolveCard(made('AskUserQuestion', '', 'Your questions have been answered: "Продолжать проверку интерфейса?"="Продолжить". You can now continue.'), NOW)!;
    expect(resolved.line).toBe('Спросила: Продолжать проверку интерфейса?');
  });

  it('quiet_meta_calls_are_quiet', () => {
    const resolved = resolveCard(made('ToolSearch', { query: 'select:TodoWrite', max_results: 1 }, 'ok'), NOW)!;
    expect(resolved.line).toBe('Поиск инструментов: TodoWrite');
    expect(resolved.def.quiet).toBe(true);
    for (const name of ['ToolSearch', 'Monitor', 'TaskStop', 'ListAgents', 'SendMessage', 'PushNotification']) expect(cardQuiet({ kind: 'tool_call', toolName: name })).toBe(true);
    expect(cardNoise({ kind: 'tool_call', toolName: 'mcp__canterlot__session_spawn' })).toBe(false);
  });

  it('opencode_subagent_is_the_subagent_card_with_its_description', () => {
    expect(toolId('subagent')).toBe('agent.task');
    const resolved = resolveCard(made('subagent', { agent: 'general', description: 'Проверить ленту', prompt: 'Прочитай карточки и скажи, что сломано' }, 'Готово'), NOW)!;
    expect(resolved.line).toBe('Субагент: Проверить ленту');
    const failed = made('subagent', { agent: 'general', description: 'Проверить ленту', prompt: '…' }, 'boom');
    failed.state = 'error';
    expect(resolveCard(failed, NOW)!.word).toMatchObject({ word: 'ошибка' });
  });

  it('pi_ask_user_reads_the_header_and_the_numbered_answer', () => {
    expect(toolId('ask_user')).toBe('question.ask');
    const resolved = resolveCard(made('ask_user', { questions: [{ header: 'Продолжать?', question: 'Продолжать проверку?', options: [{ label: 'Да', description: '' }] }] }, 'The owner answered:\n1. Продолжать проверку?\nДа'), NOW)!;
    expect(resolved.line).toBe('Спросила: Продолжать проверку?');
    expect(resolved.data).toMatchObject({ questions: [{ question: 'Продолжать проверку?', answer: 'Да' }] });
    const headerOnly = resolveCard(made('ask_user', { questions: [{ header: 'Какой браузер?', options: [] }] }, ''), NOW)!;
    expect(headerOnly.line).toBe('Спросила: Какой браузер?');
    expect(resolveCard(made('ask_user', { questions: 'не список' }, 'text'), NOW)).toBeNull();
  });
});

describe('fallback', () => {
  it('unknown_tools_and_generic_tools_have_no_card', () => {
    for (const name of ['mcp__github__create_issue', 'SomethingNew']) expect(resolveCard(made(name, { command: 'ls' }, 'out'), NOW)).toBeNull();
  });

  it('malformed_input_falls_back_to_the_generic_block', () => {
    // Вход не тот по форме: у списка задач нет списка, у сообщения нет ни сессии, ни текста.
    expect(resolveCard(made('TodoWrite', { todos: 'не список' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('mcp__canterlot__session_send', { nothing: true }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('mcp__canterlot__session_spawn', 'not json at all', 'still not json'), NOW)).toBeNull();
    expect(resolveCard(made('mcp__canterlot__canterlot_limits', {}, 'garbage'), NOW)).toBeNull();
    expect(resolveCard(made('WebFetch', { url: 'not a url' }, ''), NOW)).toBeNull();
    expect(resolveCard(made('mcp__canterlot__session_inspect', [1, 2], ''), NOW)).toBeNull();
  });

  it('a_card_whose_logic_throws_is_a_fallback_not_a_crash', () => {
    const call = made('mcp__canterlot__session_wait', { session_id: CHILD }, hub({ state: 'idle' }), {
      session: () => {
        throw new Error('boom');
      }
    });
    expect(resolveCard(call, NOW)).toBeNull();
  });

  it.each([
    ['machine_diagnostics', { machine: 'raw-machine', cursor: 'raw-cursor' }, 'Диагностика машины'],
    ['machine_config_preflight', { machine: 'raw-machine' }, 'Проверка конфигурации машины']
  ] as const)('%s_shows_only_the_read_only_action', (tool, input, line) => {
    const answer = hub({ config: 'raw-config', output: 'raw-output' });
    const resolved = resolveCard(made(`mcp__canterlot__${tool}`, input, answer), NOW);
    expect(resolved).toMatchObject({ line, link: null, word: null });
    expect(JSON.stringify(resolved?.data)).not.toContain('raw-');
  });

  it('every_registered_card_survives_an_empty_call', () => {
    for (const id of cardIds()) {
      const name = id.startsWith('canterlot.') ? `mcp__canterlot__${id.slice(10) === 'limits' ? 'canterlot_limits' : id.slice(10)}` : id;
      expect(() => resolveCard(made(name, '', ''), NOW)).not.toThrow();
    }
  });

  it('every_canterlot_tool_has_a_card_or_is_an_explicit_generic_tool', () => {
    // Инструменты, которые нарочно остаются обычным блоком: разрешение владельца рисует своя карточка запроса.
    const generic = new Set(['approve']);
    const missing = CANTERLOT_MCP_NAMES.filter((name) => !generic.has(name) && cardDef(toolId(name)) === null);
    expect(missing).toEqual([]);
  });
});
