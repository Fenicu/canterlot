import { describe, expect, it } from 'vitest';
import {
	clearPendingApply,
	HOST_INSTRUCTIONS,
	HOST_INSTRUCTIONS_AFTER_MS,
	PENDING_KEY,
	pendingPhase,
	readPendingApply,
	writePendingApply,
	type PendingStorage
} from '#lib/updates/pendingApply.js';

function memory(): PendingStorage & { map: Map<string, string> } {
	const map = new Map<string, string>();
	return {
		map,
		getItem: (key) => map.get(key) ?? null,
		setItem: (key, value) => {
			map.set(key, value);
		},
		removeItem: (key) => {
			map.delete(key);
		}
	};
}

const started = '2026-12-07T10:00:00.000Z';
const key = '3f7c1c1e-6f6a-4e3e-9a4e-2b4c5d6e7f80';

describe('ожидание обновления на устройстве', () => {
	it('pending_apply_survives_hub_restart', () => {
		const storage = memory();
		writePendingApply(storage, { version: '2.0.0', started_at: started, idempotency_key: key });
		// Хаб пересоздан: страница читает хранилище устройства заново.
		const afterRestart = memory();
		for (const [entry, value] of storage.map) afterRestart.setItem(entry, value);
		expect(PENDING_KEY).toBe('canterlot.pending-update');
		expect(readPendingApply(afterRestart)).toEqual({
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
		expect(readPendingApply(storage)).toBeNull();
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
		expect(readPendingApply(storage)).toBeNull();
		storage.setItem(PENDING_KEY, '{not json');
		expect(readPendingApply(storage)).toBeNull();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '', started_at: started }));
		expect(readPendingApply(storage)).toBeNull();
		storage.setItem(PENDING_KEY, JSON.stringify({ version: '2.0.0', started_at: 'nope' }));
		expect(readPendingApply(storage)).toBeNull();
		writePendingApply(storage, { version: '2.0.0', started_at: started, idempotency_key: key });
		clearPendingApply(storage);
		expect(readPendingApply(storage)).toBeNull();
	});
});
