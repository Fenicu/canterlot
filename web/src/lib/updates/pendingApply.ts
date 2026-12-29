import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';
import type { RunView } from './updatesStore.js';

export const PENDING_KEY = 'canterlot.pending-update';
export const HOST_INSTRUCTIONS_AFTER_MS = 30 * 60 * 1000;
export const UPDATE_DOCS_URL =
	'https://github.com/Fenicu/canterlot/blob/main/docs/deploy/compose.md#обновление-кнопкой';
export const HOST_INSTRUCTIONS =
	'С момента заявки прошло больше 30 минут. Проверьте итог на хосте командой docker compose logs updater.';

export interface PendingApply {
	version: string;
	started_at: string;
	idempotency_key: string;
}

export interface PendingStorage {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

export function browserStorage(): PendingStorage | null {
	try { return localStorage; } catch { return null; }
}

export function hasEvidence(owner: string): boolean {
	try {
		const storage = browserStorage();
		return !!storage && storage.getItem('canterlot:current_owner') === owner &&
			!!(storage.getItem(PENDING_KEY + '.' + owner) || storage.getItem(PENDING_KEY));
	} catch { return false; }
}

export function pendingPhase(pending: PendingApply, nowMs: number) {
	return nowMs - Date.parse(pending.started_at) >= HOST_INSTRUCTIONS_AFTER_MS ? 'host_instructions' : 'applying';
}

// discovery.rs хеширует 16 байт UUID, а не его текстовое представление.
export function requestId(owner: string, key: string): string {
	if (!/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(owner)) throw Error('Invalid owner');
	const bytes = Uint8Array.from(owner.replaceAll('-', '').match(/../g)!, pair => parseInt(pair, 16));
	const digest = sha256.create().update(bytes).update(new TextEncoder().encode(':' + key)).digest();
	return bytesToHex(digest.subarray(0, 16));
}

const phases = ['sent', 'reserved', 'pending', 'dispatching', 'ambiguous', 'confirmed', 'refused', 'conflict'] as const;
export type Receipt = PendingApply & {
	phase: typeof phases[number];
	runId?: string;
	reason?: string;
	run?: RunView;
};

export interface Evidence {
	receipt?: Receipt;
	installation?: RunView;
	// Старая вкладка может ещё пользоваться своей записью. Не меняем её даже после сверки.
	legacyId?: string;
}

function record(value: unknown): value is Record<string, unknown> {
	return !!value && typeof value === 'object' && !Array.isArray(value);
}
function token(value: unknown): value is string {
	return typeof value === 'string' && /^[a-zA-Z0-9._-]{1,128}$/.test(value);
}
function version(value: unknown): value is string {
	return typeof value === 'string' && /^\d+\.\d+\.\d+$/.test(value);
}
function pending(value: unknown): value is PendingApply {
	return record(value) && version(value.version) && token(value.idempotency_key)
		&& typeof value.started_at === 'string' && Number.isFinite(Date.parse(value.started_at));
}

function validRun(run: unknown): run is RunView {
	return record(run) && token(run.id) && token(run.state) && version(run.from) && version(run.target)
		&& (run.revision == null || (typeof run.revision === 'number' && Number.isSafeInteger(run.revision) && run.revision >= 0))
		&& (run.request_id == null || token(run.request_id))
		&& (run.error_code == null || token(run.error_code))
		&& (run.outcome == null || token(run.outcome))
		&& (run.sticky_no_restore == null || typeof run.sticky_no_restore === 'boolean')
		&& typeof run.started_at === 'string' && Number.isFinite(Date.parse(run.started_at));
}

function validate(data: Evidence, owner: string) {
	const r = data?.receipt;
	if (!record(data) || (!r && !data.installation)
		|| (data.legacyId !== undefined && (!token(data.legacyId) || !/^[a-f0-9]{32}$/.test(data.legacyId)))
		|| (data.installation !== undefined && !validRun(data.installation))
		|| (r !== undefined && (!pending(r) || !phases.includes(r.phase)
			|| (r.runId !== undefined && !token(r.runId))
			|| (r.phase === 'confirmed' && !r.runId)
			|| (r.runId && r.phase !== 'confirmed' && r.phase !== 'conflict')
			|| (r.reason !== undefined && !token(r.reason))
			|| (r.run !== undefined && (!validRun(r.run) || r.run.id !== r.runId || r.run.target !== r.version
				|| (r.run.request_id && r.run.request_id !== requestId(owner, r.idempotency_key))))))) {
		throw Error('Invalid update evidence');
	}
}

export function newReceipt(owner: string, version: string): Receipt {
	const key = crypto.randomUUID();
	requestId(owner, key);
	return { version, idempotency_key: key, started_at: new Date().toISOString(), phase: 'sent' };
}

// Вкладкам нужны номер, ревизия, этап и причина. Журнал и служебные поля остаются на хабе.
function summary(run?: RunView) {
	if (!run) return;
	const { id, request_id, from, target, started_at, revision, state, outcome, error_code, sticky_no_restore } = run;
	return { id, request_id, from, target, started_at, revision, state, outcome, error_code, sticky_no_restore };
}

export function compact(data: Evidence) {
	const { receipt, installation, legacyId } = data;
	return JSON.stringify({
		receipt: receipt && { ...receipt, run: summary(receipt.run) },
		installation: installation?.id !== receipt?.run?.id ? summary(installation) : undefined,
		legacyId
	});
}

export function readEvidence(storage: PendingStorage, owner: string) {
	const slot = PENDING_KEY + '.' + owner;
	const raw = storage.getItem(slot);
	const data: Evidence = raw === null ? {} : JSON.parse(raw);
	if (raw !== null) {
		validate(data, owner);
		if (data.receipt?.run?.steps || data.installation?.steps) throw Error('Unexpected stored steps');
		data.installation ??= data.receipt?.run;
	}
	const previous = storage.getItem(PENDING_KEY);
	let legacy: PendingApply | undefined;
	if (previous !== null) {
		const value: unknown = JSON.parse(previous);
		if (!pending(value)) throw Error('Invalid legacy update');
		if (requestId(owner, value.idempotency_key) !== data.legacyId) {
			legacy = { version: value.version, started_at: value.started_at, idempotency_key: value.idempotency_key };
		}
	}
	// Замена только прочитанной записи под Web Lock. При отказе записи запуск запрещён.
	function save(next: Evidence) {
		validate(next, owner);
		const encoded = compact(next);
		if (storage.getItem(slot) !== raw || storage.getItem(PENDING_KEY) !== previous) throw Error('Update changed');
		if (encoded !== raw) storage.setItem(slot, encoded);
		if (storage.getItem(slot) !== encoded) throw Error('Update not saved');
	}
	return { data, legacy, save };
}
