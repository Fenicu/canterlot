/** Заявка на обновление, пережившая перезапуск хаба: хранится на устройстве. */

export const PENDING_KEY = 'canterlot.pending-update';

/** Через сколько минут без ответа хаба показываются команды для хоста. */
export const HOST_INSTRUCTIONS_AFTER_MS = 30 * 60 * 1000;

export const UPDATE_DOCS_URL =
	'https://github.com/Fenicu/canterlot/blob/main/docs/deploy/compose.md#обновление-кнопкой';

export const HOST_INSTRUCTIONS =
	'Обновление идёт дольше 30 минут. Хаб мог не вернуться: посмотрите итог на хосте командой docker compose logs updater. Подробности — в разделе «Обновление кнопкой» документации.';

export interface PendingApply {
	version: string;
	started_at: string;
	/** Ключ повтора: с ним хаб узнаёт повторную заявку и не заводит второй ход. */
	idempotency_key: string;
}

export interface PendingStorage {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
	removeItem?(key: string): void;
}

export type PendingPhase = 'applying' | 'host_instructions';

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** Запись читается только целиком: битая или чужая не должна показывать ложное обновление. */
export function readPendingApply(storage: PendingStorage): PendingApply | null {
	try {
		const raw = storage.getItem(PENDING_KEY);
		if (!raw) return null;
		const parsed: unknown = JSON.parse(raw);
		if (!isRecord(parsed)) return null;
		const version = parsed.version;
		const startedAt = parsed.started_at;
		const key = parsed.idempotency_key;
		if (typeof version !== 'string' || !/^\d+\.\d+\.\d+$/.test(version)) return null;
		if (typeof startedAt !== 'string' || !Number.isFinite(Date.parse(startedAt))) return null;
		// Без ключа повтор после сетевого сбоя завёл бы второй ход: такую запись не берём.
		if (typeof key !== 'string' || key.length === 0) return null;
		return { version, started_at: startedAt, idempotency_key: key };
	} catch {
		return null;
	}
}

export function writePendingApply(storage: PendingStorage, pending: PendingApply): void {
	try {
		storage.setItem(PENDING_KEY, JSON.stringify(pending));
	} catch {
		// Недоступное хранилище не мешает самой заявке: состояние просто не переживёт перезагрузку.
	}
}

export function clearPendingApply(storage: PendingStorage): void {
	try {
		storage.removeItem?.(PENDING_KEY);
	} catch {
		// См. выше.
	}
}

/** До 30 минут хаб может перезапускаться; после — владельцу нужны команды для хоста. */
export function pendingPhase(pending: PendingApply, nowMs: number): PendingPhase {
	const started = Date.parse(pending.started_at);
	if (!Number.isFinite(started) || nowMs - started < HOST_INSTRUCTIONS_AFTER_MS) return 'applying';
	return 'host_instructions';
}
