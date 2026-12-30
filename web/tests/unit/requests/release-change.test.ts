import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { releaseChangeView, releaseOutcome } from '#lib/requests/releaseChangeView.js';
import ReleaseChangeCard from '#lib/requests/ReleaseChangeCard.svelte';
import RequestCard from '#lib/requests/RequestCard.svelte';
import { RequestsModel, requestKind } from '#lib/stores/requests.svelte.js';
import { waitFactsFromActivity, waitFactsFromRequest, waitHeadText, waitStatusText } from '#lib/requests/waitCopy.js';
import type { RequestItem } from '#lib/stores/requests.svelte.js';


function payload(operation: 'freeze' | 'change') {
  const before =
    operation === 'change'
      ? {
          version: '1.0',
          goal: 'Старая цель',
          tasks: [{ title: 'Импорт', acceptance: 'Старый критерий', task_id: null, revision: null }]
        }
      : null;
  return {
    release_id: '11111111-1111-7111-8111-111111111111',
    operation,
    base_revision: 2,
    reason: 'Уточнили критерии',
    before,
    after: {
      version: '1.1',
      goal: 'Новая цель',
      tasks: [
        { title: 'Импорт и повтор', acceptance: 'Проверен повтор', task_id: null, revision: null },
        {
          title: 'Связанная задача',
          acceptance: 'Есть пример',
          task_id: '22222222-2222-7222-8222-222222222222',
          revision: 3
        }
      ]
    },
    content_hash: 'abc'
  };
}

beforeEach(() => {
  vi.stubGlobal('matchMedia', (query: string) => ({
    media: query,
    matches: false,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    onchange: null,
    dispatchEvent: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn()
  }));
});

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.textContent = '';
});

describe('releaseChangeView', () => {
  it('shows_a_freeze_with_the_exact_promise_and_criteria', () => {
    const view = releaseChangeView(payload('freeze'));
    expect(view.operation).toBe('freeze');
    expect(view.title).toBe('Зафиксировать выпуск');
    expect(view.version).toBe('1.1');
    expect(view.baseRevision).toBe(2);
    expect(view.after?.goal).toBe('Новая цель');
    expect(view.after?.tasks[0]?.acceptance).toBe('Проверен повтор');
    expect(view.after?.tasks[1]?.task_id).toBe('22222222-2222-7222-8222-222222222222');
    expect(view.lines.length).toBeGreaterThan(0);
  });

  it('shows_the_exact_old_and_new_diff_for_a_change', () => {
    const view = releaseChangeView(payload('change'));
    expect(view.operation).toBe('change');
    expect(view.title).toBe('Изменить выпуск');
    expect(view.before?.goal).toBe('Старая цель');
    expect(view.after?.goal).toBe('Новая цель');
    const texts = view.lines.map((line: { text: string }) => line.text).join('\n');
    expect(texts).toContain('Версия: 1.0 → 1.1');
    expect(texts).toContain('Старая цель');
    expect(texts).toContain('Новая цель');
    expect(texts).toContain('Старый критерий');
    expect(texts).toContain('Проверен повтор');
    expect(texts).toContain('22222222-2222-7222-8222-222222222222');
    expect(view.unchanged).toBe(0);
  });

  it('maps_release_outcomes_to_owner_words', () => {
    expect(releaseOutcome('allowed')).toMatchObject({ word: 'Применено', tone: 'done' });
    expect(releaseOutcome('declined')).toMatchObject({ word: 'Отклонено', tone: 'quiet' });
    expect(releaseOutcome('release_changed')).toMatchObject({
      word: 'Выпуск уже изменился',
      tone: 'warning'
    });
    expect(releaseOutcome('release_authority_lost')).toMatchObject({
      word: 'Нет доступа к выпуску',
      tone: 'danger'
    });
    expect(releaseOutcome('job_failed')).toMatchObject({ word: 'Решение не применилось', tone: 'danger' });
  });

  it('renders_the_exact_promise_and_diff_before_the_owner_decides', async () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    const onDecision = vi.fn().mockResolvedValue(undefined);
    const request: RequestItem = {
      id: 'req-release',
      conversationId: 'conv-1',
      kind: 'release_change',
      state: 'open',
      payload: payload('change')
    };
    const instance = mount(ReleaseChangeCard, { target, props: { request, onDecision } });
    flushSync();
    const text = target.textContent ?? '';
    expect(text).toContain('Изменить выпуск');
    expect(text).toContain('Новая цель');
    expect(text).toContain('Проверен повтор');
    expect(text).toContain('22222222-2222-7222-8222-222222222222');
    expect(text).toContain('Старая цель');
    expect(text).toContain('Версия: 1.0 → 1.1');
    const allow = target.querySelector<HTMLButtonElement>('[data-action="allow"]')!;
    expect(allow.textContent).toContain('Разрешить');
    allow.click();
    expect(onDecision).toHaveBeenCalledWith({ kind: 'permission', behavior: 'allow' });
    const deny = target.querySelector<HTMLButtonElement>('[data-action="deny"]')!;
    deny.click();
    expect(onDecision).toHaveBeenCalledWith({ kind: 'permission', behavior: 'deny' });
    void unmount(instance);
  });

  it('renders_the_release_request_card_in_the_owner_feed', () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    const request = {
      id: 'req-release',
      conversationId: 'conv-1',
      kind: 'release_change',
      state: 'open',
      payload: payload('freeze')
    } as RequestItem;
    const instance = mount(RequestCard, {
      target,
      props: { request, onDecision: vi.fn().mockResolvedValue(undefined) }
    });
    flushSync();
    const text = target.textContent ?? '';
    expect(text).toContain('Зафиксировать выпуск');
    expect(text).toContain('Новая цель');
    expect(text).toContain('Зафиксировать');
    void unmount(instance);
  });

  it('shows_positions_for_a_pure_reorder_and_matches_duplicate_titles', () => {
    const reorder = {
      release_id: '11111111-1111-7111-8111-111111111111',
      operation: 'change',
      base_revision: 1,
      before: {
        version: '1.0',
        goal: 'Цель',
        tasks: [
          { title: 'A', acceptance: 'a1', task_id: null, revision: null },
          { title: 'B', acceptance: 'b2', task_id: null, revision: null },
          { title: 'D', acceptance: 'x', task_id: null, revision: null },
          { title: 'D', acceptance: 'y', task_id: null, revision: null }
        ]
      },
      after: {
        version: '1.0',
        goal: 'Цель',
        tasks: [
          { title: 'D', acceptance: 'y', task_id: null, revision: null },
          { title: 'D', acceptance: 'x', task_id: null, revision: null },
          { title: 'B', acceptance: 'b2', task_id: null, revision: null },
          { title: 'A', acceptance: 'a1', task_id: null, revision: null }
        ]
      }
    };
    const view = releaseChangeView(reorder);
    expect(view.complete).toBe(true);
    const texts = view.lines.map((line: { text: string }) => line.text);
    expect(texts.some((line) => line.includes('Позиция 4 → 1') && line.includes('критерий: y'))).toBe(true);
    expect(texts.some((line) => line.includes('Позиция 3 → 2') && line.includes('критерий: x'))).toBe(true);
    expect(texts.some((line) => line.includes('Позиция 2 → 3') && line.includes('критерий: b2'))).toBe(true);
    expect(texts.some((line) => line.includes('Позиция 1 → 4') && line.includes('критерий: a1'))).toBe(true);
    expect(view.unchanged).toBe(2);
    expect(view.lines).toHaveLength(4);
    expect(view.lines.every((line) => line.mark === 'changed')).toBe(true);
    expect(view.lines.every((line) => line.text.startsWith('Позиция '))).toBe(true);
  });

  it('rejects_unusable_release_identity_and_scope_fields', () => {
    const freeze = payload('freeze');
    const change = payload('change');
    const manualFreeze = releaseChangeView({
      ...freeze,
      after: {
        version: '1.1',
        goal: 'Новая цель',
        tasks: [{ title: 'Ручная задача' }]
      }
    });
    expect(manualFreeze.complete).toBe(true);
    expect(manualFreeze.after?.tasks).toEqual([
      { title: 'Ручная задача', acceptance: null, task_id: null, revision: null }
    ]);
    const exactChange = releaseChangeView(change);
    expect(exactChange.complete).toBe(true);
    expect(exactChange.before).toEqual(change.before);
    expect(exactChange.after).toEqual(change.after);

    const badFreeze = (patch: Record<string, unknown>) =>
      releaseChangeView({ ...freeze, ...patch }).complete;
    expect(badFreeze({})).toBe(true);
    expect(badFreeze({ release_id: undefined })).toBe(false);
    expect(badFreeze({ release_id: '' })).toBe(false);
    expect(badFreeze({ release_id: 'not-a-uuid' })).toBe(false);
    expect(badFreeze({ release_id: '00000000-0000-0000-0000-000000000000' })).toBe(false);
    expect(badFreeze({ base_revision: undefined })).toBe(false);
    expect(badFreeze({ base_revision: 0 })).toBe(false);
    expect(badFreeze({ base_revision: -1 })).toBe(false);
    expect(badFreeze({ base_revision: 1.5 })).toBe(false);
    expect(badFreeze({ base_revision: '2' })).toBe(false);
    expect(badFreeze({ base_revision: Number.MAX_SAFE_INTEGER + 1 })).toBe(false);
    expect(releaseChangeView({ ...freeze, before: { oops: true } }).complete).toBe(false);
    expect(releaseChangeView({ ...freeze, before: freeze.after }).complete).toBe(false);

    const linked = '33333333-3333-7333-8333-333333333333';
    const withTask = (task: Record<string, unknown>) =>
      releaseChangeView({
        ...freeze,
        after: { ...freeze.after, tasks: [task] }
      }).complete;
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: '', revision: null })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: 'not-a-uuid', revision: 1 })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: linked, revision: null })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: linked, revision: 0 })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: linked, revision: 1.5 })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: null, revision: 2 })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: linked, revision: 2 })).toBe(true);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: linked, revision: Number.MAX_SAFE_INTEGER + 1 })).toBe(false);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: undefined, revision: undefined })).toBe(true);
    expect(withTask({ title: 'Связь', acceptance: 'x', task_id: null, revision: null })).toBe(true);
  });

  it('disables_approval_for_malformed_or_unsupported_cards_but_keeps_denial', () => {
    expect(releaseChangeView({ ...payload('change'), after: { version: '1.1', goal: 'Цель' } }).complete).toBe(false);
    expect(releaseChangeView({ ...payload('freeze'), operation: 'deploy' }).complete).toBe(false);
    const malformed = releaseChangeView({
      ...payload('change'),
      before: { version: '1.1', goal: 'Цель' },
      after: { version: '1.1', goal: 'Цель' }
    });
    expect(malformed.complete).toBe(false);
    expect(malformed.problem.length).toBeGreaterThan(0);
    const target = document.createElement('div');
    document.body.appendChild(target);
    const onDecision = vi.fn().mockResolvedValue(undefined);
    const request: RequestItem = {
      id: 'req-broken',
      conversationId: 'conv-1',
      kind: 'release_change',
      state: 'open',
      payload: { ...payload('change'), after: { version: '1.1', goal: 'Цель' } }
    };
    const instance = mount(ReleaseChangeCard, { target, props: { request, onDecision } });
    flushSync();
    expect(target.textContent).toContain('Подтвердить обещание нельзя');
    const allow = target.querySelector<HTMLButtonElement>('[data-action="allow"]')!;
    const deny = target.querySelector<HTMLButtonElement>('[data-action="deny"]')!;
    expect(allow.disabled).toBe(true);
    expect(deny.disabled).toBe(false);
    allow.click();
    expect(onDecision).not.toHaveBeenCalled();
    deny.click();
    expect(onDecision).toHaveBeenCalledWith({ kind: 'permission', behavior: 'deny' });
    void unmount(instance);
  });
});

describe('release_change in requests and wait copy', () => {
  it('recognizes_the_request_kind_and_closed_outcomes', () => {
    expect(requestKind('release_change')).toBe('release_change');
    const model = new RequestsModel('conv-1');
    model.applyOpened({
      kind: 'request_opened',
      conversation_id: 'conv-1',
      payload: { request_id: 'r1', kind: 'release_change', payload: payload('freeze') }
    } as never);
    expect(model.items.get('r1')?.kind).toBe('release_change');
    expect(model.items.get('r1')?.state).toBe('open');
    model.applyDecided({ payload: { request_id: 'r1', decision: { behavior: 'allow' } } } as never);
    model.applyClosed({
      kind: 'request_closed',
      conversation_id: 'conv-1',
      payload: { request_id: 'r1', reason: 'allowed' }
    } as never);
    expect(model.items.get('r1')).toMatchObject({ state: 'applied', closedReason: 'allowed' });

    for (const [reason, state] of [
      ['declined', 'closed'],
      ['release_changed', 'closed'],
      ['release_closed', 'closed'],
      ['release_authority_lost', 'closed'],
      ['job_failed', 'not_applied']
    ] as const) {
      const other = new RequestsModel('conv-1');
      other.applyOpened({
        kind: 'request_opened',
        conversation_id: 'conv-1',
        payload: { request_id: 'r2', kind: 'release_change', payload: payload('freeze') }
      } as never);
      other.applyClosed({
        kind: 'request_closed',
        conversation_id: 'conv-1',
        payload: { request_id: 'r2', reason }
      } as never);
      expect(other.items.get('r2'), reason).toMatchObject({ state, closedReason: reason });
    }
  });

  it('names_the_release_wait_in_list_and_card_copy', () => {
    const now = Date.parse('2026-11-14T12:00:00.000Z');
    const facts = waitFactsFromRequest('release_change', payload('freeze'), new Date(now - 60_000).toISOString());
    expect(facts.kind).toBe('release_change');
    expect(waitStatusText(facts, now)).toContain('Ждёт решения по выпуску');
    expect(waitHeadText(facts, now)).toContain('Выпуск');
    const fromList = waitFactsFromActivity({
      state: 'waiting_for_user',
      evidence: {
        request_kind: 'release_change',
        question: 'Ждёт решения по выпуску: 1.1',
        request_created_at: new Date(now - 120_000).toISOString()
      },
      since: new Date(now - 120_000).toISOString()
    });
    expect(fromList?.kind).toBe('release_change');
    expect(waitStatusText(fromList!, now)).toContain('Ждёт решения по выпуску');
  });
});
