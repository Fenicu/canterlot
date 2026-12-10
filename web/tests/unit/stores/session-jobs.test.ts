import { describe, expect, it } from 'vitest';
import { ListStore, type ListRow, type ListSnapshot } from '#lib/stores/list.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';
import type { HubEvent } from '#lib/sync/wire.js';


function row(id: string): ListRow {
  return {
    id,
    title: id,
    title_source: 'user',
    color: null,
    pinned: false,
    archived: false,
    groups: [],
    group_pins: [],
    parent_id: null,
    spawn_depth: 0,
    machine: { id: 'm', name: 'mini' },
    harness: { id: 'codex', title: 'Codex', provider: 'codex' },
    workdir: '/w',
    created_at: '2026-12-10T10:00:00.000Z',
    model: 'm',
    effort: 'high',
    permission_mode: 'owner',
    activity: { state: 'idle', evidence: { last_turn_at: '2026-12-10T11:00:00.000Z' } },
    unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    crunch: { enabled: false },
    last_activity_at: null,
    preview: null
  };
}

function event(payload: unknown, kind = 'session_jobs_changed'): HubEvent {
  return {
    v: 1,
    id: '00000000-0000-4000-8000-000000000001',
    correlation_id: '00000000-0000-4000-8000-000000000002',
    scope: 'conversations',
    scope_seq: '1',
    scope_seq_from: '1',
    committed_at: '2026-12-10T12:00:00.000Z',
    committed_at_from: '2026-12-10T12:00:00.000Z',
    conversation_id: 'a',
    execution_id: null,
    kind,
    payload
  } as HubEvent;
}

function store(): ListStore {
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
      counts: { all: 2, pinned: 0, archived: 0, trashed: 0, groups: [] },
      groups: [],
      items: [row('a'), row('b')],
      limits: [],
      truncated: false,
      presets: []
    } satisfies ListSnapshot,
    '0'
  );
  return store;
}

describe('list store: session jobs', () => {
  it('updates only the session named by the event', () => {
    const list = store();
    list.applier.applyEvents([
      {
        overlap: false,
        event: event({ conversation_id: 'a', jobs: { waiting: 2, preparing: 1, running: 1, collecting: 0 } })
      }
    ]);
    expect(list.items.get('a')?.jobs).toEqual({ waiting: 2, preparing: 1, running: 1, collecting: 0 });
    expect(list.items.get('b')?.jobs).toBeUndefined();
  });

  it('clears the indicator on the terminal transition, leaving the row alone', () => {
    const list = store();
    list.applier.applyEvents([
      { overlap: false, event: event({ conversation_id: 'a', jobs: { waiting: 0, preparing: 0, running: 1, collecting: 0 } }) }
    ]);
    const before = list.items.get('a')!;
    list.applier.applyEvents([
      { overlap: false, event: event({ conversation_id: 'a', jobs: { waiting: 0, preparing: 0, running: 0, collecting: 0 } }) }
    ]);
    const after = list.items.get('a')!;
    expect(after.jobs).toEqual({ waiting: 0, preparing: 0, running: 0, collecting: 0 });
    expect(after.activity).toBe(before.activity);
    expect(after.title).toBe(before.title);
    expect(after.preview).toBe(before.preview);
  });
});
