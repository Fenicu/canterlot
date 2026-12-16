import { describe, expect, it } from 'vitest';
import { FakeClock, FakeHub, FakeHubApi, seedMachine } from '../../../testing/fake-hub';
import { MachinesStore, type MachineManagement } from '#lib/stores/machines.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

const active: MachineManagement = { access: 'active', archived: false, revision: 1, revoke_supported: true };

function setup() {
	const api = new FakeHubApi(new FakeHub());
	const first = seedMachine(api, { management: active });
	const other = seedMachine(api, { management: active });
	const store = new MachinesStore({
		connection: {} as ConnectionManager,
		clock: new FakeClock(1),
		api: { snapshot: () => api.machinesSnapshot(), events: async () => ({ events: [], head: '0' }) as never }
	});
	store.applier.applySnapshot({ items: [first, other] }, '1');
	return { store, first, other };
}

describe('machine management', () => {
	it('keeps archive and access through a late snapshot without discarding other fresh fields', () => {
		const { store, first, other } = setup();
		const archived = { ...active, archived: true, revision: 2 };
		const revoked = { ...archived, access: 'revoked' as const, revision: 3 };
		store.mergeManagement(first.id, archived);
		store.mergeManagement(first.id, revoked);
		store.applier.applySnapshot({ items: [{ ...first, management: archived, availability: 'unavailable' }, other] }, '2');
		expect(store.items.get(first.id)).toMatchObject({ management: revoked, availability: 'unavailable' });
		expect(store.items.get(other.id)?.management).toEqual(active);
		expect(store.catalog()).toHaveLength(first.harnesses.length + other.harnesses.length);
	});

	it('ignores a replay after restore, accepts a later explicit reactivation and never resurrects a missing row', () => {
		const { store, first } = setup();
		const restored = { ...active, access: 'revoked' as const, revision: 5 };
		store.mergeManagement(first.id, restored);
		store.mergeManagement(first.id, { ...active, archived: true, revision: 4 });
		expect(store.items.get(first.id)?.management).toEqual(restored);
		store.applier.applySnapshot({ items: [{ ...first, management: { ...active, revision: 6 } }] }, '2');
		expect(store.items.get(first.id)?.management?.access).toBe('active');
		store.applier.applySnapshot({ items: [] }, '3');
		store.mergeManagement(first.id, restored);
		expect(store.items.has(first.id)).toBe(false);
	});
});
