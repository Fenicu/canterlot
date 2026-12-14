import { describe, expect, it, vi } from 'vitest';
import { ChatStore, type ChatApi, type HistoryItem, type SnapshotData } from '#lib/stores/chat.svelte.js';
import type { HubEvent } from '#lib/sync/wire.js';
import { sha256Hex } from '#lib/stores/blocks.js';
import { terminalMarker, type InlineSuggestionView } from '#lib/composer/inlineSuggestion.js';

const CONV = '00000000-0000-4000-8000-0000000000aa';
const EXEC = '00000000-0000-4000-8000-000000000201';
const INPUT = '00000000-0000-4000-8000-000000000401';
const CMD = '00000000-0000-4000-8000-000000000301';
const BLOCK = '00000000-0000-4000-8000-000000000101';
const TEXT = 'Ответ.\n\n⟦next: Проверить 日本語 и 🚀.⟧';
const AT = '2026-10-28T12:00:00.000Z';

const SOURCE = {
  block_id: BLOCK,
  block_revision: 1,
  execution_id: EXEC,
  execution_generation: 1,
  input_command_id: CMD,
  input_id: INPUT,
  consent_revision: 5,
};

function ev(kind: string, payload: unknown, seq = '1', execution: string | null = null): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, '0')}`,
    correlation_id: '00000000-0000-4000-8000-0000000000ef',
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: AT,
    committed_at_from: AT,
    conversation_id: CONV,
    execution_id: execution,
    kind,
    payload,
  } as HubEvent;
}

function chatOf(api: Partial<ChatApi> = {}): ChatStore {
  const full: ChatApi = {
    conversationSnapshot: async () => ({ cursor: '0', data: {} }),
    history: async () => ({ items: [] }),
    events: async () => ({ events: [], head: '0' }),
    markRead: async () => undefined,
    ...api,
  };
  return new ChatStore(CONV, {
    api: full,
    ops: {
      ops: new Map(),
      settle() {},
      onOrphanRefused: () => () => undefined,
    } as never,
    drafts: {} as never,
    connection: {
      subscribe: () => ({ release() {}, resync() {}, status: 'idle', cursor: '0' }),
    } as never,
    blockIO: {
      fetchContent: async () => ({
        content: '',
        offset: 0,
        rev: 0,
        state: 'streaming',
        total_bytes: 0,
      }),
      sha256Hex,
    },
    clock: { now: () => 0 },
    probe: {},
    deviceId: 'device-a',
  });
}

function snapshot(chat: ChatStore, data: SnapshotData): void {
  chat.applier.applySnapshot(data, '0');
}

function apply(chat: ChatStore, ...events: HubEvent[]): void {
  chat.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

function detail(activity: 'idle' | 'working' = 'idle'): Record<string, unknown> {
  return {
    id: CONV,
    title: 'Pi',
    harness: { id: 'pi', title: 'Pi', provider: 'pi' },
    side_of: null,
    parent_conversation_id: null,
    spawn_depth: 0,
    trashed_at: null,
    activity: { state: activity, evidence: {}, since: AT },
    execution: { execution_id: EXEC, generation: 1, state: 'running' },
    settings: { effective: { model: 'm1', effort: 'medium', permission_mode: 'owner' }, pending: null, rev: 1 },
  };
}

const snapshotQueue = { queued: [], pause_reasons: [], hold_reasons: [], run_slot: 'free' as const };
const liveQueue = { queued: 0, pause_reasons: [], hold_reasons: [], run_slot: 'free' };

function view(insert: InlineSuggestionView['insert'] = null, patch: Partial<InlineSuggestionView> = {}): InlineSuggestionView {
  const marker = terminalMarker(TEXT)!;
  return {
    block_id: BLOCK,
    revision: 1,
    suggestion: {
      text: marker.text,
      start: marker.start,
      end: marker.end,
      source: { ...SOURCE },
    },
    insert,
    ...patch,
  };
}

function insert() {
  return { binding: 'a'.repeat(64), empty_revision: 0, source: { ...SOURCE } };
}

function startBlock(seq = '2'): HubEvent {
  return ev(
    'block_started',
    {
      block_id: BLOCK,
      rev: 0,
      kind: 'text',
      input_command_id: CMD,
      parent_block_id: null,
      agent: 'orchestrator',
      model: 'm1',
      tool_name: null,
      summary: null,
      approved_by: null,
      main_assistant_text: true,
    },
    seq,
    EXEC,
  );
}

function finalBlock(text = TEXT, seq = '3', rev = 1): HubEvent {
  return ev('block_final', { block_id: BLOCK, rev, text, checksum: 'x' }, seq, EXEC);
}

function runFinished(seq = '4'): HubEvent {
  return ev('run_finished', { input_id: INPUT, input_command_id: CMD }, seq, EXEC);
}

function idle(seq = '5'): HubEvent {
  return ev(
    'derived_changed',
    {
      conversation_id: CONV,
      activity: { state: 'idle', evidence: {}, since: AT },
      unread_count: 0,
      queue: liveQueue,
      last_activity_at: AT,
      settings: { model: 'm1', effort: 'medium', permission_mode: 'owner' },
      crunch: { enabled: false },
      working_ms: 0,
    },
    seq,
  );
}

function historyBlock(text: string): HistoryItem {
  return {
    kind: 'block',
    id: BLOCK,
    block_kind: 'text',
    content: text,
    content_bytes: new TextEncoder().encode(text).length,
    content_truncated: false,
    created_seq: '1',
    created_at: AT,
    rev: 1,
    state: 'final',
    agent: 'orchestrator',
    model: 'm1',
    tool_name: null,
    summary: null,
    parent_block_id: null,
    input_command_id: CMD,
    main_assistant_text: true,
  };
}

describe('подсказка в основном ответе', () => {
  it('не спрашивает хаб об обычной прозе без метки', async () => {
    const inlineSuggestion = vi.fn(async () => view());
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock('Обычный ответ без подсказки.'), runFinished(), idle());
    await Promise.resolve();
    await Promise.resolve();
    expect(inlineSuggestion).not.toHaveBeenCalled();
    expect(chat.inlineLive).toBeNull();
  });

  it('после финала, RunFinished и простоя показывает живую привязку', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock(), runFinished(), idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(chat.inlineLive?.text).toBe('Проверить 日本語 и 🚀.');
    expect(chat.inlineProjections.get(BLOCK)?.display).toBe('Ответ.');
    expect(chat.inlineLive?.insert.source.input_command_id).toBe(CMD);
  });

  it('блок субагента с чужой меткой не вооружает живую подсказку', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    const child = ev(
      'block_started',
      { block_id: BLOCK, rev: 0, kind: 'text', input_command_id: CMD, parent_block_id: null, agent: 'general', model: 'm1', tool_name: null, summary: null, approved_by: null, main_assistant_text: true },
      '2',
      EXEC,
    );
    apply(chat, child, finalBlock(), runFinished(), idle());
    await Promise.resolve();
    await Promise.resolve();
    expect(inlineSuggestion).not.toHaveBeenCalled();
    expect(chat.inlineLive).toBeNull();
    expect(chat.inlineProjections.get(BLOCK)).toBeUndefined();
  });

  it('поздний исторический ответ без предложения не стирает живую проекцию', async () => {
    let releaseHistorical: ((value: InlineSuggestionView) => void) | undefined;
    let calls = 0;
    const inlineSuggestion = vi.fn(async () => {
      calls += 1;
      // Первый запрос — исторический до RunFinished: хаб вернёт пусто, но ответ придёт поздно.
      if (calls === 1)
        return new Promise<InlineSuggestionView>((resolve) => {
          releaseHistorical = resolve;
        });
      return view(insert());
    });
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('working'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock());
    await vi.waitFor(() => expect(calls).toBe(1));

    apply(chat, runFinished(), idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(chat.inlineProjections.get(BLOCK)?.text).toBe('Проверить 日本語 и 🚀.');

    // Старый исторический ответ добирается после живого: проекцию и предложение он не трогает.
    releaseHistorical?.({ ...view(null), suggestion: null });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(chat.inlineProjections.get(BLOCK)?.text).toBe('Проверить 日本語 и 🚀.');
    expect(chat.inlineLive?.text).toBe('Проверить 日本語 и 🚀.');
  });

  it('делает событийную финальную проверку, если проекция пришла до простоя', async () => {
    let calls = 0;
    const inlineSuggestion = vi.fn(async () => {
      calls += 1;
      return view(calls === 1 ? null : insert());
    });
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('working'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock());
    await vi.waitFor(() => expect(calls).toBe(1));
    expect(chat.inlineLive).toBeNull();
    // Метаданные хода приходят раньше простоя: живой привязки ещё нет.
    apply(chat, runFinished());
    await Promise.resolve();
    expect(chat.inlineLive).toBeNull();
    // Фаза стала idle уже после ответа: один событийный запрос, не таймер.
    apply(chat, idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(calls).toBe(2);
  });

  it('переживает порядок RunFinished раньше block_started и не теряет факты хода', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    // Догон страницы мог применить финиш раньше начала блока.
    apply(chat, runFinished(), startBlock(), finalBlock(), idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(inlineSuggestion).toHaveBeenCalled();
  });

  it('не теряет завершение хода, задержанное страницей истории, и даёт ход следующему', async () => {
    const BLOCK2 = '00000000-0000-4000-8000-000000000102';
    const INPUT2 = '00000000-0000-4000-8000-000000000402';
    const CMD2 = '00000000-0000-4000-8000-000000000302';
    const TEXT2 = 'Второй ответ.\n\n⟦next: Вторая фраза.⟧';
    const SOURCE2 = { ...SOURCE, block_id: BLOCK2, input_id: INPUT2, input_command_id: CMD2 };
    let releaseHistory: (value: { items: never[] }) => void = () => undefined;
    const history = vi.fn(
      () =>
        new Promise<{ items: never[] }>((resolve) => {
          releaseHistory = resolve;
        }),
    );
    const view2 = (insert2: InlineSuggestionView['insert']): InlineSuggestionView => {
      const marker = terminalMarker(TEXT2)!;
      return {
        block_id: BLOCK2,
        revision: 1,
        suggestion: { text: marker.text, start: marker.start, end: marker.end, source: { ...SOURCE2 } },
        insert: insert2,
      };
    };
    const inlineSuggestion = vi.fn(async (_conv: string, query: { block_id: string }) =>
      query.block_id === BLOCK2
        ? view2({ binding: 'b'.repeat(64), empty_revision: 0, source: { ...SOURCE2 } })
        : view(insert()),
    );
    const chat = chatOf({ inlineSuggestion, history });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });

    // Пока страница истории в пути, события ленты ждут её, а run_finished раньше применялся сразу.
    const loading = chat.reloadTail();
    apply(
      chat,
      ev('input_queued', { input_id: INPUT, input_seq: '10', idempotency_key: 'k-held', state: 'queued', content: [{ type: 'text', text: 'Вопрос' }] }, '10'),
      ev('input_state_changed', { input_id: INPUT, state: 'accepted' }, '11'),
      startBlock('12'),
      finalBlock(TEXT, '13'),
      runFinished('14'),
      idle('15'),
    );
    releaseHistory({ items: [] });
    await loading;
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(chat.inlineLive?.text).toBe('Проверить 日本語 и 🚀.');

    // Следующий ход: очередь снимает первое предложение, его завершение не воскресает.
    apply(
      chat,
      ev('input_queued', { input_id: INPUT2, input_seq: '20', idempotency_key: 'k-second', state: 'queued', content: [{ type: 'text', text: 'Ещё вопрос' }] }, '20'),
      ev('input_state_changed', { input_id: INPUT2, state: 'accepted' }, '21'),
      ev('block_started', { block_id: BLOCK2, rev: 0, kind: 'text', input_command_id: CMD2, parent_block_id: null, agent: 'orchestrator', model: 'm1', tool_name: null, summary: null, approved_by: null, main_assistant_text: true }, '22', EXEC),
      ev('block_final', { block_id: BLOCK2, rev: 1, text: TEXT2, checksum: 'y' }, '23', EXEC),
      ev('run_finished', { input_id: INPUT2, input_command_id: CMD2 }, '24', EXEC),
      idle('25'),
    );
    await vi.waitFor(() => expect(chat.inlineLive?.blockId).toBe(BLOCK2));
    expect(chat.inlineLive?.text).toBe('Вторая фраза.');
  });

  it('не кеширует пустой ответ, пока фаза ещё генерирует, и спрашивает на готовности', async () => {
    let calls = 0;
    const inlineSuggestion = vi.fn(async () => {
      calls += 1;
      return view(calls === 1 ? null : insert());
    });
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, ev('phase_changed', { phase: 'generating' }, '2'));
    apply(chat, startBlock('3'), finalBlock(TEXT, '4'), runFinished('5'), idle('6'));
    // Ранний ответ и простоя недостаточно: хаб ещё генерирует.
    await vi.waitFor(() => expect(calls).toBe(1));
    expect(chat.inlineLive).toBeNull();
    // Фаза стала готовой: новая живая проверка, а не старый пустой кеш.
    apply(chat, ev('phase_changed', { phase: 'awaiting_input' }, '7'));
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    expect(calls).toBe(2);
  });

  it('снимок показывает только историю и не воскрешает живое предложение', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, {
      detail: detail('idle'),
      queue: snapshotQueue,
      history: { items: [historyBlock(TEXT)] },
    });
    await vi.waitFor(() => expect(chat.inlineProjections.get(BLOCK)).toBeTruthy());
    expect(chat.inlineProjections.get(BLOCK)?.text).toBe('Проверить 日本語 и 🚀.');
    expect(chat.inlineLive).toBeNull();
  });

  it('снятие согласия убирает живое предложение, а поздний ответ не оживляет его', async () => {
    let release: ((value: InlineSuggestionView) => void) | undefined;
    let calls = 0;
    const inlineSuggestion = vi.fn(async () => {
      calls += 1;
      if (calls === 1) return view(null);
      return new Promise<InlineSuggestionView>((resolve) => {
        release = resolve;
      });
    });
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('working'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock());
    await vi.waitFor(() => expect(calls).toBe(1));
    apply(chat, runFinished(), idle());
    await vi.waitFor(() => expect(calls).toBe(2));
    apply(chat, ev('suggestion_consent_changed', { harness: 'pi', enabled: false, revision: 6 }, '6'));
    release?.(view(insert()));
    await Promise.resolve();
    await Promise.resolve();
    expect(chat.inlineLive).toBeNull();
    // Историческая фраза остаётся: она не зависит от живого разрешения.
    expect(chat.inlineProjections.get(BLOCK)?.text).toBe('Проверить 日本語 и 🚀.');
  });

  it('новый ввод и остановка очереди снимают предложение без возврата', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock(), runFinished(), idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    apply(chat, ev('queue_state_changed', { pause_reasons: [{ reason: 'limit_reached' }], hold_reasons: [], run_slot: 'free' }, '6'));
    expect(chat.inlineLive).toBeNull();
    // Возврат очереди не оживляет старую привязку.
    apply(chat, ev('queue_state_changed', { pause_reasons: [], hold_reasons: [], run_slot: 'free' }, '7'));
    expect(chat.inlineLive).toBeNull();
  });

  it('отличает своё эхо подстановки от чужого текста с той же фразой', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert()));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock(), runFinished(), idle());
    await vi.waitFor(() => expect(chat.inlineLive).not.toBeNull());
    chat.noteInsertStarted();
    apply(chat, ev('draft_changed', { conversation_id: CONV, revision: 2, text: 'Проверить 日本語 и 🚀.', attachment_ids: [], device_id: 'device-a' }, '6'));
    expect(chat.inlineLive).not.toBeNull();
    apply(chat, ev('draft_changed', { conversation_id: CONV, revision: 3, text: 'Проверить 日本語 и 🚀.', attachment_ids: [], device_id: 'device-b' }, '7'));
    expect(chat.inlineLive).toBeNull();
  });

  it('отбрасывает ответ с чужим блоком или байтовыми границами', async () => {
    const inlineSuggestion = vi.fn(async () => view(insert(), { block_id: '00000000-0000-4000-8000-000000000999' }));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock(), runFinished(), idle());
    await vi.waitFor(() => expect(inlineSuggestion).toHaveBeenCalled());
    await Promise.resolve();
    expect(chat.inlineLive).toBeNull();
    expect(chat.inlineProjections.get(BLOCK)).toBeUndefined();
  });

  it('не доверяет небезопасным целым в источнике', async () => {
    const unsafe = insert();
    unsafe.source.execution_generation = Number.MAX_SAFE_INTEGER + 2;
    const inlineSuggestion = vi.fn(async () => view(unsafe));
    const chat = chatOf({ inlineSuggestion });
    chat.markInlineVisible(true);
    snapshot(chat, { detail: detail('idle'), queue: snapshotQueue });
    apply(chat, startBlock(), finalBlock(), runFinished(), idle());
    await vi.waitFor(() => expect(inlineSuggestion).toHaveBeenCalled());
    await Promise.resolve();
    expect(chat.inlineLive).toBeNull();
  });
});
