import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { Component } from 'svelte';
import type { CardCall, CardEnv, CardProps, SessionFacts } from '../../../../src/lib/timeline/cards/types';
import type { CallFacts } from '../../../../src/lib/timeline/cards/call';
import type { ListData, SendData } from '../../../../src/lib/timeline/cards/defs/sessions';
import type { ShareData } from '../../../../src/lib/timeline/cards/defs/share';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { callBlock, hub, made, resultBlock } from './helpers';

const { cardCall } = await import('../../../../src/lib/timeline/cards/call');
const { resolveCard } = await import('../../../../src/lib/timeline/cards/registry');
const { default: SendCard } = await import('../../../../src/lib/timeline/cards/SendCard.svelte');
const { default: SessionsCard } = await import('../../../../src/lib/timeline/cards/SessionsCard.svelte');
const { default: ShareCard } = await import('../../../../src/lib/timeline/cards/ShareCard.svelte');
const { default: LineCard } = await import('../../../../src/lib/timeline/cards/LineCard.svelte');

const NOW = Date.parse('2026-11-07T10:05:00Z');
const CHILD = '01a1b3b9-406e-7682-a3db-31c68b993844';
const rows: Record<string, SessionFacts> = {
  [CHILD]: { id: CHILD, title: 'Карточки ленты', state: 'working', accepted: false, harness: 'claude_code', model: 'opus[1m]' }
};
const session = (id: string) => rows[id] ?? null;

function card<D>(call: CardCall) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: D }) | null;
}

/** Отказ провайдера: результат с меткой ошибки, как его пишет воркер. */
function failed(tool: string, input: unknown, output: string, facts: CallFacts = {}): CardCall {
  return cardCall(callBlock(tool, input), resultBlock(output, { summary: 'error' }), { root: true, session, ...facts });
}

let instance: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

/** Настоящая разметка карточки: строка, слово состояния и всё, что она показывает телом. */
function mounted<D>(component: Component<CardProps<D>>, call: CardCall) {
  const resolved = card<D>(call)!;
  const target = document.createElement('div');
  document.body.appendChild(target);
  const env = {
    open: false,
    onToggle: () => {},
    load: async () => {
      throw new Error('unused');
    },
    now: NOW,
    working: call.state === 'running',
    links: {},
    background: null,
    conversationId: '',
    folds: new FeedFolds(),
    icon: null,
    requested: false
  } as unknown as CardEnv;
  instance = mount(component, {
    target,
    props: { call, data: resolved.data, line: resolved.line, word: resolved.word, link: resolved.link, grows: false, quiet: false, env }
  });
  flushSync();
  return { target, resolved };
}

describe('session_send: no success claim while running or on a refusal', () => {
  it('a_running_send_says_it_is_writing', () => {
    const call = made('mcp__canterlot__session_send', { session_id: CHILD, text: 'Продолжай со следующего пункта' }, null, { session, working: true });
    const { target, resolved } = mounted<SendData>(SendCard, call);
    expect(resolved.line).toBe('Пишет «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'идёт', tone: 'accent', live: true });
    expect(target.querySelector('[data-role="send-text"]')?.textContent).toBe('Продолжай со следующего пункта');
    expect(target.textContent).not.toContain('Написала');
  });

  it('a_refused_send_does_not_say_she_wrote_it_and_shows_the_hub_error', () => {
    const call = failed('mcp__canterlot__session_send', { session_id: CHILD, text: 'Продолжай' }, 'not_parent: Only the session that started this one may do this');
    const { target, resolved } = mounted<SendData>(SendCard, call);
    expect(resolved.line).toBe('Не написала «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(target.textContent).not.toContain('Написала');
    expect(target.querySelector('.danger')?.textContent).toBe('Only the session that started this one may do this');
  });

  it('a_delegate_speaks_neutrally_when_running_and_when_refused', () => {
    const running = made('canterlot.session_send', { session_id: CHILD, text: 'x' }, null, { session, working: true, root: false });
    expect(resolveCard(running, NOW)!.line).toBe('Сообщение «Карточки ленты»');
    const refused = failed('canterlot.session_send', { session_id: CHILD, text: 'x' }, 'session_not_found: No such session', { root: false });
    expect(resolveCard(refused, NOW)!.line).toBe('Сообщение «Карточки ленты» не отправлено');
  });
});

describe('session_inspect and session_wait: refusal is not a past-tense success', () => {
  it('a_running_inspect_says_it_is_looking', () => {
    const call = made('mcp__canterlot__session_inspect', { session_id: CHILD }, null, { session, working: true });
    expect(card(call)!.line).toBe('Смотрит «Карточки ленты»');
    expect(card(call)!.word).toEqual({ word: 'идёт', tone: 'accent', live: true });
  });

  it('a_refused_inspect_names_the_hub_error_instead_of_the_look', () => {
    const call = failed('mcp__canterlot__session_inspect', { session_id: CHILD }, 'session_not_found: No such session');
    expect(card(call)!.line).toBe('Не посмотрела «Карточки ленты»: No such session');
    expect(card(call)!.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });

  it('a_refused_page_read_does_not_claim_it_was_read', () => {
    const call = failed('mcp__canterlot__session_inspect', { session_id: CHILD, block_id: 'b1' }, 'block_not_found: No such block', { root: false });
    expect(card(call)!.line).toBe('Ответ «Карточки ленты» не прочитан: No such block');
  });

  it('a_refused_wait_does_not_claim_she_waited', () => {
    const call = failed('mcp__canterlot__session_wait', { session_id: CHILD }, 'read_only: A read-only session cannot do this');
    expect(card(call)!.line).toBe('Не дождалась «Карточки ленты»: A read-only session cannot do this');
    expect(card(call)!.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });
});

describe('sessions_list: an error is an error and a running read is not empty', () => {
  it('a_hub_error_is_shown_as_an_error_card', () => {
    const call = failed('mcp__canterlot__sessions_list', {}, 'internal_error: The hub could not complete the call, try later');
    const { resolved } = mounted<ListData>(SessionsCard, call);
    expect(resolved.line).toBe('Сессии: The hub could not complete the call, try later');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });

  it('a_running_read_does_not_say_there_are_no_other_sessions', () => {
    const call = made('mcp__canterlot__sessions_list', {}, null, { working: true });
    const { target, resolved } = mounted<ListData>(SessionsCard, call);
    expect(resolved.line).toBe('Сессии: список');
    expect(resolved.line).not.toContain('других нет');
    expect(target.querySelectorAll('li')).toHaveLength(0);
  });

  it('an_empty_finished_read_still_says_there_are_no_other_sessions', () => {
    const call = made('mcp__canterlot__sessions_list', {}, hub({ queued_spawns: { count: 0, nearest: null }, sessions: [] }));
    expect(resolveCard(call, NOW)!.line).toBe('Сессии: других нет');
  });
});

describe('control cards: running is present tense', () => {
  const running = (tool: string, input: unknown) => made(`mcp__canterlot__${tool}`, input, null, { session, working: true });
  const line = (call: CardCall) => resolveCard(call, NOW)!.line;

  it('stop_interrupt_and_subscriptions', () => {
    expect(line(running('session_stop', { session_id: CHILD }))).toBe('Останавливает «Карточки ленты»');
    expect(line(running('session_interrupt', { session_id: CHILD }))).toBe('Прерывает ход «Карточки ленты»');
    expect(line(running('session_subscribe', { session_id: CHILD }))).toBe('Подписывается на «Карточки ленты»');
    expect(line(running('session_unsubscribe', { session_id: CHILD }))).toBe('Отписывается от «Карточки ленты»');
  });

  it('preset_save_and_preset_apply', () => {
    expect(line(running('preset_save', { title: 'Мой пресет', text: 'x' }))).toBe('Сохраняет пресет «Мой пресет»');
    expect(line(running('preset_apply', { id: 'clean' }))).toBe('Применяет пресет «Без инструкций»');
  });

  it('the_running_control_line_carries_the_live_word_and_the_session_link', () => {
    const resolved = resolveCard(running('session_stop', { session_id: CHILD }), NOW)!;
    expect(resolved.word).toEqual({ word: 'идёт', tone: 'accent', live: true });
    expect(resolved.link).toEqual({ text: '«Карточки ленты»', href: `/c/${CHILD}` });
  });

  it('a_delegate_speaks_neutrally_while_running', () => {
    const call = made('canterlot.session_subscribe', { session_id: CHILD }, null, { session, working: true, root: false });
    expect(resolveCard(call, NOW)!.line).toBe('Подписка на «Карточки ленты»');
  });
});

describe('session_stop and session_interrupt: nothing running is not a stop', () => {
  it('a_stop_with_nothing_running_says_so', () => {
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, hub({ status: 'nothing_running' }), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Останавливать было нечего: «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'не работала', tone: 'muted' });
  });

  it('a_lost_owner_is_not_a_successful_stop', () => {
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, hub({ status: 'owner_lost', session_id: CHILD, worktree_kept: true }), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Не остановила «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'не удалась', tone: 'danger' });
  });

  it('an_interrupt_with_nothing_running_says_the_turn_was_not_going', () => {
    const call = made('mcp__canterlot__session_interrupt', { session_id: CHILD }, hub({ status: 'nothing_running' }), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Прерывать было нечего: «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'ход не шёл', tone: 'muted' });
  });
});

describe('session_stop: the hub acknowledges a request, not a finished stop', () => {
  const answer = (status: string, kept = true) => hub({ session_id: CHILD, status, ...(kept ? { worktree_kept: true } : {}) });

  it('stopping_says_she_asked_and_the_copy_is_kept', () => {
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, answer('stopping'), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Попросила остановить «Карточки ленты» · копия сохранена');
    expect(resolved.line).not.toContain('Остановила');
    expect(resolved.word).toEqual({ word: 'останавливается', tone: 'accent' });
  });

  it('already_stopping_names_the_running_request', () => {
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, answer('already_stopping'), { session });
    expect(resolveCard(call, NOW)!.word).toEqual({ word: 'уже останавливается', tone: 'accent' });
  });

  it('the_word_turns_to_stopped_when_the_child_row_stops', () => {
    const live = { ...rows[CHILD]!, state: 'working' };
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, answer('stopping'), { session: () => live });
    expect(resolveCard(call, NOW)!.word).toEqual({ word: 'останавливается', tone: 'accent' });
    live.state = 'stopped';
    expect(resolveCard(call, NOW)!.word).toEqual({ word: 'остановлена', tone: 'muted' });
    expect(resolveCard(call, NOW)!.line).toBe('Попросила остановить «Карточки ленты» · копия сохранена');
  });

  it('a_missing_worktree_answer_does_not_add_the_copy_fact', () => {
    const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, answer('stopping', false), { session });
    expect(resolveCard(call, NOW)!.line).toBe('Попросила остановить «Карточки ленты»');
  });

  it('an_absent_or_unknown_status_claims_nothing', () => {
    for (const text of [hub({ session_id: CHILD }), hub({ session_id: CHILD, status: 'surprising' }), '']) {
      const call = made('mcp__canterlot__session_stop', { session_id: CHILD }, text, { session });
      const resolved = resolveCard(call, NOW)!;
      expect(resolved.line, text).toBe('Попросила остановить «Карточки ленты»');
      expect(resolved.word, text).toBeNull();
    }
  });

  it('an_interrupt_request_also_stops_short_of_a_claim', () => {
    const call = made('mcp__canterlot__session_interrupt', { session_id: CHILD }, hub({ status: 'interrupted' }), { session });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Попросила прервать ход «Карточки ленты»');
    expect(resolved.word).toEqual({ word: 'прерывается', tone: 'accent' });
    const done = { ...rows[CHILD]!, state: 'stopped' };
    const finished = made('mcp__canterlot__session_interrupt', { session_id: CHILD }, hub({ status: 'interrupted' }), { session: () => done });
    expect(resolveCard(finished, NOW)!.word).toEqual({ word: 'остановлена', tone: 'muted' });
  });
});

describe('an interrupted tool call cannot look successful', () => {
  function interrupted(tool: string, input: unknown): CardCall {
    return cardCall(callBlock(tool, input), resultBlock('', { summary: 'interrupted' }), { root: true, session });
  }

  it('send_inspect_and_wait_say_the_turn_was_cut', () => {
    expect(card(interrupted('mcp__canterlot__session_send', { session_id: CHILD, text: 'Продолжай' }))).toMatchObject({
      line: 'Не успела написать «Карточки ленты»',
      word: { word: 'прервано', tone: 'warning' }
    });
    expect(card(interrupted('mcp__canterlot__session_inspect', { session_id: CHILD }))!.line).toBe('Не успела посмотреть «Карточки ленты»');
    expect(card(interrupted('mcp__canterlot__session_inspect', { session_id: CHILD, block_id: 'b1' }))!.line).toBe('Не успела прочитать ответ «Карточки ленты»');
    expect(card(interrupted('mcp__canterlot__session_wait', { session_id: CHILD }))).toMatchObject({
      line: 'Не дождалась «Карточки ленты»',
      word: { word: 'прервано', tone: 'warning' }
    });
  });

  it('a_cut_share_is_not_a_delivered_file', () => {
    const call = interrupted('mcp__canterlot__share_file', { path: '/srv/report.pdf', title: 'Отчёт' });
    const { target, resolved } = mounted<ShareData>(ShareCard, call);
    expect(resolved.line).toBe('Не успела передать файл «Отчёт»');
    expect(resolved.word).toEqual({ word: 'прервано', tone: 'warning' });
    expect(target.textContent).not.toContain('Передала');
  });

  it('a_cut_control_call_names_the_interruption', () => {
    const call = interrupted('mcp__canterlot__session_stop', { session_id: CHILD });
    const resolved = resolveCard(call, NOW)!;
    expect(resolved.line).toBe('Остановка: прервано');
    expect(resolved.word).toEqual({ word: 'прервано', tone: 'warning' });
    expect(resolveCard(interrupted('mcp__canterlot__preset_save', { title: 'Мой пресет', text: 'x' }), NOW)!.line).toBe('Пресет: прервано');
  });

  it('a_send_cut_before_its_answer_shows_no_success_word_in_the_card', () => {
    const { target } = mounted<SendData>(SendCard, interrupted('mcp__canterlot__session_send', { session_id: CHILD, text: 'Продолжай' }));
    expect(target.textContent).not.toContain('Написала');
  });
});

describe('a finished call without a hub answer claims nothing', () => {
  it('send_inspect_wait_and_share_name_only_their_subject', () => {
    expect(resolveCard(made('mcp__canterlot__session_send', { session_id: CHILD, text: 'x' }, '', { session }), NOW)!.line).toBe('Сообщение «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__session_inspect', { session_id: CHILD }, '', { session }), NOW)!.line).toBe('Просмотр «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__session_wait', { session_id: CHILD }, '', { session }), NOW)!.line).toBe('Ожидание «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__share_file', { path: '/srv/report.pdf', title: 'Отчёт' }, ''), NOW)!.line).toBe('Файл для владельца «Отчёт»');
  });

  it('subscriptions_presets_and_spawn_cancel_keep_to_the_action_name', () => {
    const subscribe = resolveCard(made('mcp__canterlot__session_subscribe', { session_id: CHILD }, '', { session }), NOW)!;
    expect(subscribe.line).toBe('Подписка на «Карточки ленты»');
    expect(subscribe.word).toBeNull();
    expect(resolveCard(made('mcp__canterlot__session_unsubscribe', { session_id: CHILD }, '', { session }), NOW)!.line).toBe('Отписка от «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__preset_save', { title: 'Мой пресет', text: 'x' }, ''), NOW)!.line).toBe('Пресет «Мой пресет»');
    expect(resolveCard(made('mcp__canterlot__preset_apply', { id: 'clean' }, ''), NOW)!.line).toBe('Пресет «Без инструкций»');
    expect(resolveCard(made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, ''), NOW)!.line).toBe('Отмена запуска из очереди');
  });

  it('a_confirmed_subscription_or_preset_still_reads_as_done', () => {
    expect(resolveCard(made('mcp__canterlot__session_subscribe', { session_id: CHILD }, hub({ current_state: 'working', subscribed: true }), { session }), NOW)!.line).toBe('Подписалась на «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__session_unsubscribe', { session_id: CHILD }, hub({ subscribed: false }), { session }), NOW)!.line).toBe('Отписалась от «Карточки ленты»');
    expect(resolveCard(made('mcp__canterlot__preset_save', { title: 'Мой пресет', text: 'x' }, hub({ id: 'p1', revision: 2 })), NOW)!.word).toEqual({ word: 'версия 2', tone: 'muted' });
  });
});

describe('spawn_cancel: the answer decides the word and the line', () => {
  it('a_running_cancel_is_present_tense', () => {
    const call = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, null, { working: true });
    expect(resolveCard(call, NOW)!.line).toBe('Отменяет запуск из очереди');
    expect(resolveCard(call, NOW)!.word).toEqual({ word: 'идёт', tone: 'accent', live: true });
  });

  it('already_started_does_not_say_the_start_was_cancelled_and_links_the_child', () => {
    const call = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', session_id: CHILD, status: 'already_started' }), { session });
    const { target, resolved } = mounted<unknown>(LineCard as Component<CardProps<unknown>>, call);
    expect(resolved.line).toBe('Запуск уже стартовал: «Карточки ленты»');
    expect(resolved.line).not.toContain('Отменила');
    expect(resolved.word).toEqual({ word: 'уже запущен', tone: 'muted' });
    expect(resolved.link).toEqual({ text: '«Карточки ленты»', href: `/c/${CHILD}` });
    expect(target.querySelector('a')?.getAttribute('href')).toBe(`/c/${CHILD}`);
  });

  it('already_cancelled_and_expired_say_their_own_state', () => {
    const done = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', status: 'already_cancelled' }));
    expect(resolveCard(done, NOW)!.line).toBe('Запуск уже отменён');
    expect(resolveCard(done, NOW)!.word).toEqual({ word: 'уже отменён', tone: 'muted' });
    const expired = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', reason: { code: 'expired' }, status: 'expired' }));
    expect(resolveCard(expired, NOW)!.line).toBe('Запуск уже истёк');
    expect(resolveCard(expired, NOW)!.word).toEqual({ word: 'истёк', tone: 'muted' });
    const failed = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', reason: { code: 'failed' }, status: 'failed' }));
    expect(resolveCard(failed, NOW)!.line).toBe('Запуск сорвался');
    expect(resolveCard(failed, NOW)!.word).toEqual({ word: 'сорвался', tone: 'danger' });
  });

  it('a_cancelled_start_keeps_the_past_tense', () => {
    const call = made('mcp__canterlot__spawn_cancel', { queue_id: 'q' }, hub({ queue_id: 'q', status: 'cancelled' }));
    expect(resolveCard(call, NOW)!.line).toBe('Отменила запуск из очереди');
    expect(resolveCard(call, NOW)!.word).toBeNull();
  });
});

describe('share_file: a running share is not delivered yet', () => {
  it('a_running_share_says_it_is_sending_the_file', () => {
    const call = made('mcp__canterlot__share_file', { path: '/srv/report.pdf', title: 'Отчёт' }, null, { working: true });
    const { target, resolved } = mounted<ShareData>(ShareCard, call);
    expect(resolved.line).toBe('Передаёт файл «Отчёт»');
    expect(resolved.word).toEqual({ word: 'идёт', tone: 'accent', live: true });
    expect(target.textContent).toContain('Передаётся /srv/report.pdf');
    expect(target.textContent).not.toContain('Передала');
  });

  it('a_delivered_file_keeps_the_past_tense', () => {
    const call = made('mcp__canterlot__share_file', { path: '/srv/report.pdf', title: 'Отчёт' }, hub({ attachment_id: 'a1', kind: 'file', mime: 'application/pdf', name: 'report.pdf', size: 10, status: 'shared', title: 'Отчёт' }));
    expect(resolveCard(call, NOW)!.line).toBe('Передала файл «Отчёт»');
  });
});

describe('session links: only a real id becomes a path', () => {
  const stop = (id: string) => made('mcp__canterlot__session_stop', { session_id: id }, hub({ session_id: id, status: 'stopping', worktree_kept: true }), { session });

  it('uuid_and_short_synthetic_ids_keep_their_link', () => {
    expect(resolveCard(stop(CHILD), NOW)!.link).toEqual({ text: '«Карточки ленты»', href: `/c/${CHILD}` });
    expect(resolveCard(stop('t5'), NOW)!.link).toEqual({ text: '«сессия t5»', href: '/c/t5' });
  });

  it('slashes_dot_segments_control_bytes_and_query_characters_get_no_link', () => {
    const hostile = ['../evil', 'a/b', 'a/../b', '.', '..', 'a b', 'a?b', 'a#b', 'a\u0000b', 'a\tb', '-x', '%2e%2e'];
    for (const id of hostile) {
      const resolved = resolveCard(stop(id), NOW);
      expect(resolved, id).not.toBeNull();
      expect(resolved!.link, id).toBeNull();
    }
    const { target } = mounted<unknown>(LineCard as Component<CardProps<unknown>>, stop('a b/../evil'));
    expect(target.querySelector('a')).toBeNull();
  });

  it('a_hostile_id_stays_plain_text_in_the_line', () => {
    const resolved = resolveCard(stop('../evil'), NOW)!;
    expect(resolved.line).toBe('Попросила остановить «сессия ../evil» · копия сохранена');
    expect(resolved.line).not.toContain('/c/');
  });
});
