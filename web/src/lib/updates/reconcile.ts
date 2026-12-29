import { compareVersions } from '#lib/version.js';
import { ApiError } from '#lib/api/http.js';
import { isUpdateNewer, runActive, runOf, runSettled, type ApplyState, type RunView, type UpdatesView } from './updatesStore.js';
import type { Evidence, Receipt } from './pendingApply.js';

const refusals = new Set([
	'not_latest', 'not_enabled', 'updater_rejected', 'running', 'prepare_timeout', 'half_updated',
	'downgrade_refused', 'unknown_release', 'no_restore', 'environment_mismatch', 'low_disk',
	'verify_failed', 'file_dropped'
]);

// Некоторые ответы 409 означают, что обновлялка не смогла сверить связь с ходом.
export function refusal(error: unknown): string | undefined {
	if (!(error instanceof ApiError) || error.status !== 409 || !refusals.has(error.code)) return;
	if (['request_link_requires_reconciliation', 'request_binding_write', 'request_binding_unreadable',
		'record_write', 'record_unreadable', 'run_id_conflict', 'request_intent_conflict',
		'bad request_id', 'bad run_id'].includes(error.details?.detail ?? '')) return;
	return error.code;
}

function newerRun(previous?: RunView, next?: RunView | null): RunView | undefined {
	if (!next) return previous;
	if (!previous) return next;
	if ((next.revision ?? 0) < (previous.revision ?? 0)) return previous;
	if (previous.id === next.id && runSettled(previous) && !runSettled(next)) return previous;
	if (previous.id === next.id && previous.revision != null && previous.revision === next.revision && !next.steps && previous.steps) return previous;
	return next;
}

// После отказа записи в памяти могут остаться более свежие сведения, чем на диске.
export function mergeLocal(stored: Evidence, local: Evidence): Evidence {
	const installation = newerRun(local.installation, stored.installation);
	let receipt = stored.receipt;
	const memory = local.receipt;
	if (receipt && memory && receipt.idempotency_key === memory.idempotency_key) {
		if (receipt.phase === 'conflict' || receipt.version !== memory.version) receipt = { ...receipt, phase: 'conflict' };
		else if (memory.phase === 'conflict' || (!receipt.runId && memory.phase === 'refused')) receipt = memory;
		else if (memory.runId) {
			receipt = accepted(receipt, memory.runId);
			receipt = { ...receipt, run: newerRun(memory.run, receipt.run) };
		}
	}
	return { ...stored, receipt, installation };
}

export function accepted(r: Receipt, runId: string): Receipt {
	if (r.phase === 'conflict' || r.phase === 'refused' || !runId || (r.runId && r.runId !== runId)) {
		return { ...r, phase: 'conflict' };
	}
	return { ...r, phase: 'confirmed', runId };
}

function observe(r: Receipt, id: string, run: RunView): Receipt {
	if (run.id !== r.runId || run.target !== r.version || (run.request_id != null && run.request_id !== id)
		|| (r.run && r.run.from !== run.from)) return { ...r, phase: 'conflict' };
	const old = r.run;
	if (old?.revision != null && old.revision === run.revision &&
		(old.state !== run.state || (old.outcome ?? null) !== (run.outcome ?? null) || (old.error_code ?? null) !== (run.error_code ?? null) ||
			!!old.sticky_no_restore !== !!run.sticky_no_restore)) return { ...r, phase: 'conflict' };
	return { ...r, run: newerRun(old, run) };
}

export function addressed(r: Receipt, id: string, response: ApplyState): Receipt {
	const conflict: Receipt = { ...r, phase: 'conflict' };
	if (response.request_id !== id || response.version !== r.version || r.phase === 'conflict') return conflict;
	const { state, run_id, current, last } = response;
	if (state === 'confirmed' && run_id) {
		const bound = accepted(r, run_id);
		if (current && last) return conflict;
		const run = current ?? last;
		if (!run) return bound;
		if (response.revision != null && run.revision != null && response.revision !== run.revision) return conflict;
		return observe(bound, id, { ...run, revision: run.revision ?? response.revision });
	}
	if (run_id || current || last) return conflict;
	if (state === 'refused') return r.runId ? conflict : { ...r, phase: 'refused' };
	if (r.runId || r.phase === 'refused') return r;
	if (state === 'reserved' || state === 'dispatching' || state === 'pending' || state === 'ambiguous') {
		return { ...r, phase: state };
	}
	return conflict;
}

// Сводка установки может уточнить уже подтверждённый ход, но не назначить его заявке.
export function reconcile(data: Evidence, view: UpdatesView | null, id?: string): Evidence {
	let { receipt, installation } = data;
	installation = newerRun(installation, runOf(view));
	if (id && receipt?.phase === 'confirmed') {
		for (const run of [view?.updater.last, view?.updater.run, view?.updater.current, installation]) {
			if (run && run.id === receipt.runId) receipt = observe(receipt, id, run);
		}
		if (receipt.run && (!installation || installation.id === receipt.runId ||
			(receipt.run.revision ?? 0) > (installation.revision ?? 0))) {
			installation = newerRun(installation, receipt.run);
		}
	}
	return { ...data, receipt, installation };
}

export function dangerous(run?: RunView): boolean {
	return !!run && (runActive(run) || !!run.sticky_no_restore ||
		['restore_failed', 'restore_conflict', 'init_unknown', 'helper_lost'].includes(run.error_code ?? ''));
}

export function expectedVersion(run?: RunView): string | undefined {
	if (!run || !runSettled(run) || dangerous(run)) return;
	if (run.outcome === 'done' && !run.error_code) return run.target;
	if (run.outcome === 'restored') return run.from;
}

// После ручного запуска хаба запись обновлялки не меняется. Файлы установки
// проверит сама обновлялка при новой заявке, их версия браузеру неизвестна.
export function historicalRun(
	view: UpdatesView | null, data: Evidence, version: string, address: ApplyState | null, id?: string
): boolean {
	const { installation: run, receipt } = data;
	if (view?.updater.available !== true || view.updater.current || !run || !runSettled(run) ||
		(view.updater.revision != null && view.updater.revision !== run.revision) ||
		!version || version !== view.current || !isUpdateNewer(view)) return false;
	const same = (other?: RunView | null) => other?.id === run.id && other.revision === run.revision
		&& other.target === run.target && other.from === run.from && other.state === run.state
		&& other.outcome === run.outcome && other.error_code === run.error_code
		&& other.request_id === run.request_id && !!other.sticky_no_restore === !!run.sticky_no_restore;
	if (!same(runOf(view)) || (view.updater.last && !same(view.updater.last))) return false;
	if (receipt?.phase === 'refused') {
		// После отказа до запуска остаётся прежний ход установки. Старый хаб
		// может удалить запись заявки, тогда нужен явный отказ из ответа POST.
		if (!id || receipt.runId || receipt.run || run.request_id === id) return false;
		if (address) {
			if (address.state !== 'refused' || address.request_id !== id || address.version !== receipt.version ||
				address.run_id != null || address.current || address.last || address.revision != null ||
				address.reserved_run_id === run.id) return false;
		} else if (!receipt.reason || !refusals.has(receipt.reason)) return false;
	} else if (receipt && (receipt.phase !== 'confirmed' || !same(receipt.run) ||
		address?.state !== 'confirmed' || address.run_id !== receipt.runId || address.current ||
		!same(address.last))) return false;
	if (run.state === 'failed') {
		return run.error_code === 'init_failed' && !!run.sticky_no_restore && version === run.target;
	}
	return run.state === 'done' && !run.error_code && !run.sticky_no_restore &&
		compareVersions(version, run.target) > 0;
}

export function decision(view: UpdatesView | null, data: Evidence, historical: boolean): string | null {
	if (view?.updater.available !== true || !isUpdateNewer(view) || !Number.isSafeInteger(view.running_sessions)
		|| view.running_sessions < 0) return null;
	if (!historical && (dangerous(data.installation) || dangerous(runOf(view) ?? undefined))) return null;
	const run = data.installation;
	return JSON.stringify([view.current, view.latest?.version, view.latest?.published_at, view.running_sessions,
		data.receipt?.idempotency_key, run?.id, run?.revision, run?.state, historical]);
}
