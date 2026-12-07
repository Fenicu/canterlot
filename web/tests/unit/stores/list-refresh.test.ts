import { describe, expect, it, vi } from 'vitest';
import { ListStore } from '#lib/stores/list.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

function storeWith(resync: ReturnType<typeof vi.fn>): ListStore {
  return new ListStore({
    connection: {
      subscribe: () => ({ release() {}, resync, status: 'live', cursor: '0' }),
    } as unknown as ConnectionManager,
    api: {
      snapshot: async () => ({ cursor: '0', data: {} as never }),
      events: async () => ({ events: [], head: '0' }),
    },
  });
}

describe('list store: cloud card refresh', () => {
  it('keeps the card refresh out of the resync budget', () => {
    const resync = vi.fn();
    const store = storeWith(resync);
    store.open();
    store.refresh(true);
    expect(resync).toHaveBeenCalledWith(true);
    store.refresh();
    expect(resync).toHaveBeenLastCalledWith(false);
  });
});
