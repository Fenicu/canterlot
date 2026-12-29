import { describe, expect, it } from 'vitest';
import {
	HOST_INSTRUCTIONS,
	HOST_INSTRUCTIONS_AFTER_MS,
	PENDING_KEY,
	pendingPhase,
	readEvidence,
	type PendingStorage
} from '#lib/updates/pendingApply.js';

function memory(): PendingStorage & { map: Map<string, string> } {
	const map = new Map<string, string>();
	return {
		map,
		getItem: (key) => map.get(key) ?? null,
		setItem: (key, value) => {
			map.set(key, value);
		}
	};
}

const owner = '00000000-0000-0000-0000-000000000000';
const started = '2026-12-07T10:00:00.000Z';
const key = '3f7c1c1e-6f6a-4e3e-9a4e-2b4c5d6e7f80';

describe('ожидание обновления на устройстве', () => {
	it('pending_apply_survives_hub_restart', () => {
		const storage = memory();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '2.0.0', started_at: started, idempotency_key: key }));
		// Хаб пересоздан: страница читает хранилище устройства заново.
		const afterRestart = memory();
		for (const [entry, value] of storage.map) afterRestart.setItem(entry, value);
		expect(PENDING_KEY).toBe('canterlot.pending-update');
		expect(readEvidence(afterRestart, owner).legacy).toEqual({
			version: '2.0.0',
			started_at: started,
			idempotency_key: key
		});
	});

	it('pending_apply_without_a_key_is_ignored', () => {
		const storage = memory();
		storage.setItem(
			PENDING_KEY,
			JSON.stringify({ version: '2.0.0', started_at: started })
		);
		expect(() => readEvidence(storage, owner)).toThrow();
	});

	it('host_instructions_after_30_minutes', () => {
		const pending = { version: '2.0.0', started_at: started, idempotency_key: key };
		const at = Date.parse(started);
		expect(pendingPhase(pending, at + 29 * 60_000)).toBe('applying');
		expect(pendingPhase(pending, at + HOST_INSTRUCTIONS_AFTER_MS)).toBe('host_instructions');
		expect(pendingPhase(pending, at + 31 * 60_000)).toBe('host_instructions');
		expect(HOST_INSTRUCTIONS).toContain('30 минут');
		expect(HOST_INSTRUCTIONS).toContain('docker compose logs updater');
	});

	it('broken_or_missing_record_is_ignored', () => {
		const storage = memory();
		expect(readEvidence(storage, owner).legacy).toBeUndefined();
		storage.setItem(PENDING_KEY, '{not json');
		expect(() => readEvidence(storage, owner)).toThrow();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '', started_at: started }));
		expect(() => readEvidence(storage, owner)).toThrow();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '2.0.0', started_at: 'nope' }));
		expect(() => readEvidence(storage, owner)).toThrow();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '2.0.0', started_at: started, idempotency_key: key }));
		expect(readEvidence(storage, owner).legacy?.idempotency_key).toBe(key);
	});

	it('rejects stale replacement and keeps different owners separate', () => {
		const storage = memory();
		const stale = readEvidence(storage, owner);
		const receipt = { version: '2.0.0', started_at: started, idempotency_key: key, phase: 'sent' as const };
		readEvidence(storage, owner).save({ receipt });
		expect(() => stale.save({ receipt: { ...receipt, idempotency_key: 'late' } })).toThrow();
		expect(readEvidence(storage, owner).data.receipt).toEqual(receipt);
		expect(readEvidence(storage, owner.slice(0, -1) + '1').data).toEqual({});
	});
});
