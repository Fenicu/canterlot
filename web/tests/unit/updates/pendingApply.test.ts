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

describe('ожидание обновления на устройстве', () => {
	it('pending_apply_survives_hub_restart', () => {
		const storage = memory();
		writePendingApply(storage, { version: '2.0.0', started_at: started });
		// Хаб пересоздан: страница читает хранилище устройства заново.
		const afterRestart = memory();
		for (const [key, value] of storage.map) afterRestart.setItem(key, value);
		expect(PENDING_KEY).toBe('canterlot.pending-update');
		expect(readPendingApply(afterRestart)).toEqual({ version: '2.0.0', started_at: started });
	});

	it('host_instructions_after_30_minutes', () => {
		const pending = { version: '2.0.0', started_at: started };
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
		writePendingApply(storage, { version: '2.0.0', started_at: started });
		clearPendingApply(storage);
		expect(readPendingApply(storage)).toBeNull();
	});
});
