import { describe, expect, it, vi } from 'vitest';
import type { OpJournal } from '#lib/ops/journal.js';
import type { DraftStore } from '#lib/drafts/store.js';
import type { ConnectionManager } from '#lib/sync/connection.js';
import type { HubEvent } from '#lib/sync/wire.js';
import { ChatStore, type ChatApi, type SnapshotData } from '#lib/stores/chat.svelte.js';
import { ListStore, type ListSnapshot } from '#lib/stores/list.svelte.js';
import { sha256Hex } from '#lib/stores/blocks.js';
import { listRow } from './fixtures.js';

const CONV = 'conv-go-1';

function ev(
  kind: string,
  payload: unknown,
  seq: string,
  execution: string | null = '00000000-0000-4000-8000-0000000000e1'
): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, '0')}`,
    correlation_id: '00000000-0000-4000-8000-0000000000ef',
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: '2026-12-17T10:00:00.000Z',
    committed_at_from: '2026-12-17T10:00:00.000Z',
    conversation_id: CONV,
    execution_id: execution,
    kind,
    payload
  } as HubEvent;
}

function chat(): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: '0', data: {} }),
    history: async () => ({ items: [] }),
    events: async () => ({ events: [], head: '0' }),
    markRead: async () => undefined
  };
  return new ChatStore(CONV, {
    api,
    ops: {
      ops: new Map(),
      settle() {},
      onOrphanRefused: () => () => undefined
    } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: {
      subscribe: () => ({ release() {}, resync() {}, status: 'idle', cursor: '0' })
    } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: '', offset: 0, rev: 0, state: 'streaming', total_bytes: 0 }),
      sha256Hex
    },
    clock: { now: () => 0 },
    probe: {}
  });
}

function snapshot(store: ChatStore, data: SnapshotData): void {
  store.applier.applySnapshot(data, '0');
}

function apply(store: ChatStore, ...events: HubEvent[]): void {
  store.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

function listEvent(payload: unknown, kind: string, seq = '1'): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, '0')}`,
    correlation_id: '00000000-0000-4000-8000-0000000000ef',
    scope: 'conversations',
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: '2026-12-17T10:00:00.000Z',
    committed_at_from: '2026-12-17T10:00:00.000Z',
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload
  } as HubEvent;
}

function listStore(items = [listRow()]): ListStore {
  const store = new ListStore({
    connection: {
      subscribe: () => ({ release() {}, resync() {}, status: 'live', cursor: '0' })
    } as unknown as ConnectionManager,
    api: {
      snapshot: async () => ({ cursor: '0', data: {} as never }),
      events: async () => ({ events: [], head: '0' })
    }
  });
  store.applier.applySnapshot(
    {
      counts: { all: items.length, pinned: 0, archived: 0, trashed: 0, groups: [] },
      groups: [],
      items,
      limits: [],
      truncated: false,
      presets: []
    } satisfies ListSnapshot,
    '0'
  );
  return store;
}

describe('chat receipt: assigned versus worker-confirmed Go account', () => {
  it('keeps the assignment pending from snapshot until the worker confirmation event arrives', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: false
      }
    });
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });

    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'running', generation: 2, outcome: null, go_account: 'go-primary', go_confirmed: true },
        '2',
        'e2'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: true });
  });

  it('ignores a stale generation confirmation/refusal and never infers it from a running execution', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: false
      }
    });
    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'running', generation: 1, outcome: null, go_account: 'go-primary', go_confirmed: true },
        '2',
        'e1'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });

    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'running', generation: 2, outcome: null, go_account: 'go-primary', go_confirmed: false },
        '3',
        'e2'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
    expect(store.execution).toMatchObject({ state: 'running', go_confirmed: false });
  });

  it('clears confirmation on restart and keeps the assigned account on failure/terminal events', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: true
      }
    });

    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'created', generation: 3, outcome: null, go_account: 'go-primary', go_confirmed: false },
        '2',
        'e3'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });

    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'failed', generation: 3, outcome: 'process_exited', go_account: 'go-primary', go_confirmed: false },
        '3',
        'e3'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
  });

  it('shows the assigned account as pending, not failed, when the execution is lost', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: true
      }
    });
    apply(
      store,
      ev(
        'execution_state_changed',
        {
          state: 'owner_lost',
          generation: 2,
          outcome: 'owner_lost',
          go_account: 'go-primary',
          go_confirmed: false
        },
        '2',
        'e2'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
    expect(store.execution).toMatchObject({ state: 'owner_lost', go_confirmed: false });
  });

  it('clears inherited confirmation on a new generation or changed execution id when a partial event omits Go fields', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: true
      }
    });
    apply(
      store,
      ev('execution_state_changed', { state: 'created', generation: 3, outcome: null }, '2', 'e3')
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
    expect(store.execution).toMatchObject({ state: 'created' });

    apply(
      store,
      ev(
        'execution_state_changed',
        { state: 'running', generation: 3, outcome: null, go_account: 'go-primary', go_confirmed: true },
        '3',
        'e3'
      )
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: true });
    apply(
      store,
      ev('execution_state_changed', { state: 'stopping', generation: 3, outcome: null }, '4', 'e3')
    );
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: true });

    const changed = chat();
    snapshot(changed, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: true
      }
    });
    apply(
      changed,
      ev('execution_state_changed', { state: 'running', generation: 2, outcome: null }, '5', 'e9')
    );
    expect(changed.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
  });

  it('does not erase Go facts on partial legacy conversation/execution events and refreshes on reconnect snapshot', () => {
    const store = chat();
    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'running' },
        go_account: 'go-primary',
        go_confirmed: true
      }
    });
    apply(
      store,
      ev('execution_state_changed', { state: 'stopping', generation: 2, outcome: null }, '2', 'e2'),
      ev('conversation_updated', { title: 'Новое имя' }, '3')
    );
    expect(store.detail).toMatchObject({
      title: 'Новое имя',
      go_account: 'go-primary',
      go_confirmed: true
    });

    snapshot(store, {
      detail: {
        execution: { execution_id: 'e2', generation: 2, state: 'stopped' },
        go_account: 'go-primary',
        go_confirmed: false
      }
    });
    expect(store.detail).toMatchObject({ go_account: 'go-primary', go_confirmed: false });
  });
});

describe('list receipt: Go fields in snapshot and live conversation events', () => {
  it('copies Go assignment and confirmation from snapshot and conversation_updated, preserving them on partial events', () => {
    const store = listStore([listRow({ go_account: 'go-primary', go_confirmed: false })]);
    expect(store.items.get(CONV)).toMatchObject({ go_account: 'go-primary', go_confirmed: false });

    const updated = { ...listRow({ title: 'Новое имя' }), go_account: 'go-primary', go_confirmed: true };
    store.applier.applyEvents([
      { overlap: false, event: listEvent(updated, 'conversation_updated', '2') }
    ]);
    expect(store.items.get(CONV)).toMatchObject({
      title: 'Новое имя',
      go_account: 'go-primary',
      go_confirmed: true
    });

    const legacy = { ...listRow({ title: 'Старый хаб' }) };
    store.applier.applyEvents([
      { overlap: false, event: listEvent(legacy, 'conversation_updated', '3') }
    ]);
    expect(store.items.get(CONV)).toMatchObject({
      title: 'Старый хаб',
      go_account: 'go-primary',
      go_confirmed: true
    });
  });

  it('keeps distinct confirmed and pending states in row text and header without calling Auto an account', async () => {
    const { default: SessionRow } = await import('#lib/screens/sessions/SessionRow.svelte');
    const { default: ChatHeader } = await import('#lib/screens/chat/ChatHeader.svelte');
    const { flushSync, mount, unmount } = await import('svelte');
    const pendingRow = mount(SessionRow, {
      target: document.body,
      props: {
        item: listRow({ go_account: 'go-primary', go_confirmed: false }),
        now: Date.parse('2026-12-17T10:00:00.000Z'),
        onopen: () => undefined
      }
    });
    flushSync();
    await vi.waitFor(() => expect(document.body.textContent ?? '').toContain('go-primary'));
    const pendingText = document.body.textContent ?? '';
    expect(pendingText).toContain('go-primary');
    expect(pendingText).toContain('ждёт');
    expect(pendingText).not.toContain('Авто');
    unmount(pendingRow);
    document.body.textContent = '';

    const confirmedRow = mount(SessionRow, {
      target: document.body,
      props: {
        item: listRow({ go_account: 'go-primary', go_confirmed: true }),
        now: Date.parse('2026-12-17T10:00:00.000Z'),
        onopen: () => undefined
      }
    });
    flushSync();
    await vi.waitFor(() => expect(document.body.textContent ?? '').toContain('подтверждено'));
    const confirmedText = document.body.textContent ?? '';
    expect(confirmedText).toContain('подтверждено');
    expect(confirmedText).not.toContain('ждёт');
    unmount(confirmedRow);
    document.body.textContent = '';

    const { chatWith } = await import('./fixtures.js');
    const header = mount(ChatHeader, {
      target: document.body,
      props: {
        chat: chatWith(
          { go_account: 'go-primary', go_confirmed: false },
          { activity: { state: 'failed', evidence: { reason: 'process_exited' } } }
        ),
        now: Date.parse('2026-12-17T10:00:00.000Z')
      }
    });
    flushSync();
    const binding = document.body.querySelector<HTMLElement>('[data-role="go-binding"]');
    expect(binding).not.toBeNull();
    expect(binding!.textContent).toContain('go-primary');
    expect(binding!.textContent).toContain('ждёт подтверждения');
    expect(binding!.textContent).not.toContain('Авто');
    expect(binding!.textContent).not.toContain('Сбой');
    unmount(header);
  });
});
