import { describe, expect, it, vi } from 'vitest';
import { FakeClock } from '../../../testing/fake-hub';
import { jobWord } from '#lib/jobs/model.js';
import {
	MAINTENANCE_DRIFT_LINE,
	MAINTENANCE_KEEPS_WORKING,
	maintenanceNextAction,
	maintenanceQueueLine,
	maintenanceScopeLine,
	maintenanceStaleLine,
	maintenanceSummary,
	maintenanceTitle,
	type MaintenanceStatusView
} from '#lib/maintenance/status.js';
import { MaintenanceStore } from '#lib/stores/maintenance.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

const carrier = { id: 'm-carrier', name: 'workstation', role: 'carrier' };
const runner = { id: 'm-runner', name: 'runner-b', role: 'runner' };

function active(patch: Partial<MaintenanceStatusView> = {}): MaintenanceStatusView {
	return {
		active: true,
		handoff_unknown: false,
		scope_changed: false,
		machines: [carrier, runner],
		queued_jobs: [],
		...patch
	};
}

function inactive(): MaintenanceStatusView {
	return { active: false, handoff_unknown: false, scope_changed: false, machines: [], queued_jobs: [] };
}

const flush = async () => {
	for (let i = 0; i < 10; i++) await Promise.resolve();
};

function setup(api: ReturnType<typeof vi.fn>) {
	const clock = new FakeClock(1);
	const connection = { status: { phase: 'live' } } as unknown as ConnectionManager;
	const store = new MaintenanceStore({
		connection,
		api: api as never,
		now: clock.now,
		schedule: clock.schedule,
		intervalMs: 15_000,
		staleAfterMs: 45_000,
		visible: () => true
	});
	return { clock, connection, store };
}

describe('maintenance projection text', () => {
	it('waiting and uncertain states name status, scope, working parts and next action', () => {
		const waiting = active({ queued_jobs: [{ id: 'job-1', conversation_id: 'conv-1' }] });
		expect(maintenanceTitle(waiting)).toBe('Ожидает завершения обновления');
		expect(maintenanceSummary(waiting)).toContain('Задачи в очереди (1)');
		expect(maintenanceSummary(waiting)).toContain('Идущие сессии');
		expect(maintenanceScopeLine(waiting)).toBe('Затронуты: workstation (несущая), runner-b (раннер).');
		expect(maintenanceQueueLine(waiting)).toBe('В очереди на затронутых машинах: 1 — ожидают завершения обновления.');
		expect(maintenanceNextAction(waiting)).toContain('после обновления');
		expect(maintenanceNextAction(waiting)).not.toContain('снять');
		const empty = active();
		expect(maintenanceSummary(empty)).toContain('Очередь пуста');
		expect(maintenanceQueueLine(empty)).toBe('Очередь на затронутых машинах пуста.');
		expect(MAINTENANCE_KEEPS_WORKING).toContain('отмена задач');
		expect(MAINTENANCE_KEEPS_WORKING).toContain('Другие машины не затронуты');
		expect(MAINTENANCE_KEEPS_WORKING).toContain('сроки');

		const unknown = active({ handoff_unknown: true, scope_changed: true });
		expect(maintenanceTitle(unknown)).toBe('Требуется проверка обновления');
		expect(maintenanceSummary(unknown)).toContain('не подтверждён');
		expect(maintenanceSummary(unknown)).toContain('ждут проверки');
		expect(maintenanceNextAction(unknown)).toContain('Проверьте результат обновления');
		expect(maintenanceNextAction(unknown)).toContain('таймера нет');
		expect(MAINTENANCE_DRIFT_LINE).toContain('Состав затронутых машин изменился');
	});

	it('stale age names the last received time', () => {
		const line = maintenanceStaleLine(1_000, 61_000);
		expect(line).toContain('Данные устарели');
		expect(line).toContain('минуту назад');
	});

	it('marks only affected queued jobs and leaves unaffected ones alone', () => {
		expect(jobWord({ state: 'queued', exitCode: null, cancelRequested: false }, true)).toEqual({
			word: 'Ожидает завершения обновления',
			tone: 'warning'
		});
		expect(jobWord({ state: 'queued', exitCode: null, cancelRequested: false }, false)).toEqual({
			word: 'в очереди',
			tone: 'muted'
		});
		expect(jobWord({ state: 'running', exitCode: null, cancelRequested: false }, true)).toEqual({
			word: 'идёт',
			tone: 'accent',
			live: true
		});
		expect(jobWord({ state: 'queued', exitCode: null, cancelRequested: true }, true)).toEqual({
			word: 'отменяется',
			tone: 'warning',
			live: true
		});
	});
});

describe('MaintenanceStore lifecycle', () => {
	it('polls globally while visible, pauses hidden and refreshes immediately on return', async () => {
		let visible = true;
		const clock = new FakeClock(1);
		const connection = { status: { phase: 'live' } } as unknown as ConnectionManager;
		const api = vi.fn(async () => ({ data: active() }));
		const store = new MaintenanceStore({
			connection,
			api: api as never,
			now: clock.now,
			schedule: clock.schedule,
			intervalMs: 15_000,
			visible: () => visible
		});
		store.open();
		await flush();
		expect(api).toHaveBeenCalledTimes(1);
		expect(store.status).toMatchObject({ active: true, machines: [carrier, runner] });
		expect(store.fetchedAt).toBe(0);
		await clock.advanceAsync(15_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(2);
		visible = false;
		store.setVisible(false);
		await clock.advanceAsync(60_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(2);
		visible = true;
		store.setVisible(true);
		await flush();
		expect(api).toHaveBeenCalledTimes(3);
		store.close();
	});

	it('retains last known state with stale age on disconnect and clears on fresh inactive', async () => {
		const api = vi
			.fn()
			.mockResolvedValueOnce({ data: active({ queued_jobs: [{ id: 'job-1', conversation_id: 'conv-1' }] }) })
			.mockResolvedValueOnce({ data: inactive() });
		const { clock, connection, store } = setup(api);
		store.open();
		await flush();
		expect(store.status?.active).toBe(true);
		expect(store.isAffectedJob('job-1')).toBe(true);
		expect(store.isAffectedJob('job-2')).toBe(false);
		expect(store.affectedConversationCount('conv-1')).toBe(1);
		expect(store.affectedConversationCount('conv-2')).toBe(0);

		connection.status.phase = 'reconnecting';
		store.observePhase('reconnecting');
		await clock.advanceAsync(30_000);
		expect(store.status?.active).toBe(true);
		expect(store.fetchedAt).toBe(0);
		expect(store.isStale()).toBe(true);
		expect(store.ageMs()).toBe(30_000);

		connection.status.phase = 'live';
		store.observePhase('live');
		await flush();
		expect(api).toHaveBeenCalledTimes(2);
		expect(store.status).toBeNull();
		expect(store.fetchedAt).toBeNull();
		expect(store.isStale()).toBe(false);
		expect(store.isAffectedJob('job-1')).toBe(false);
		store.close();
	});

	it('keeps the last projection after an error and recovers on the next fresh read', async () => {
		const api = vi
			.fn()
			.mockResolvedValueOnce({ data: active() })
			.mockRejectedValueOnce(new Error('synthetic network failure'))
			.mockResolvedValueOnce({ data: active({ handoff_unknown: true }) });
		const { clock, store } = setup(api);
		store.open();
		await flush();
		expect(store.status?.handoff_unknown).toBe(false);
		await clock.advanceAsync(15_000);
		await flush();
		expect(store.status?.active).toBe(true);
		expect(store.isStale()).toBe(true);
		await clock.advanceAsync(15_000);
		await flush();
		expect(store.status?.handoff_unknown).toBe(true);
		expect(store.isStale()).toBe(false);
		expect(store.fetchedAt).toBe(30_000);
		store.close();
	});

	it('ignores older responses that resolve after a newer fresh inactive response', async () => {
		const api = vi.fn(async () => ({ data: inactive() }));
		const { store } = setup(api);
		store.open();
		await flush();
		const older = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		const newer = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		api.mockReturnValueOnce(older.promise).mockReturnValueOnce(newer.promise);
		const first = store.refresh();
		const second = store.refresh();
		newer.resolve({ data: inactive() });
		await second;
		expect(store.status).toBeNull();
		older.resolve({ data: active() });
		await first;
		await flush();
		expect(store.status).toBeNull();
		store.close();
	});

	it('never resurrects state from a response arriving after close or owner retirement', async () => {
		const pending = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		const api = vi.fn().mockReturnValueOnce(pending.promise);
		const { store } = setup(api);
		store.open();
		expect(api).toHaveBeenCalledTimes(1);
		store.close();
		pending.resolve({ data: active() });
		await flush();
		expect(store.status).toBeNull();
		expect(store.fetchedAt).toBeNull();
	});

	it('degrades cleanly on an older hub without the route', async () => {
		const missing = Object.assign(new Error('not found'), { status: 404 });
		const api = vi.fn().mockRejectedValue(missing);
		const { clock, store } = setup(api);
		store.open();
		await flush();
		expect(api).toHaveBeenCalledTimes(1);
		expect(store.status).toBeNull();
		expect(store.isStale()).toBe(false);
		await clock.advanceAsync(60_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(1);
		store.close();
	});

	it('retains the last active projection through a late inactive response after disconnect', async () => {
		const saved = active({ handoff_unknown: true, queued_jobs: [{ id: 'job-1', conversation_id: 'conv-1' }] });
		const api = vi.fn().mockResolvedValueOnce({ data: saved });
		const { clock, connection, store } = setup(api);
		store.open();
		await flush();
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);
		clock.advance(5_000);

		const late = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		api.mockReturnValueOnce(late.promise);
		const read = store.refresh();
		connection.status.phase = 'reconnecting';
		store.observePhase('reconnecting');
		late.resolve({ data: inactive() });
		await read;
		await flush();

		expect(api).toHaveBeenCalledTimes(2);
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);
		expect(store.isStale()).toBe(true);

		connection.status.phase = 'live';
		const fresh = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		api.mockReturnValueOnce(fresh.promise);
		store.observePhase('live');
		expect(api).toHaveBeenCalledTimes(3);
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);
		fresh.resolve({ data: inactive() });
		await flush();
		expect(store.status).toBeNull();
		expect(store.fetchedAt).toBeNull();
		expect(store.isStale()).toBe(false);
		store.close();
	});

	it('retains state through a late 404 and offline focus refresh, then clears only after reconnect', async () => {
		const saved = active({ handoff_unknown: true });
		const api = vi.fn().mockResolvedValueOnce({ data: saved });
		const { connection, store } = setup(api);
		store.open();
		await flush();
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);

		const late = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		api.mockReturnValueOnce(late.promise);
		const read = store.refresh();
		connection.status.phase = 'reconnecting';
		store.observePhase('reconnecting');
		late.reject(Object.assign(new Error('not found'), { status: 404 }));
		await read;
		await flush();
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);
		expect(store.isStale()).toBe(true);

		await store.refresh();
		await flush();
		expect(api).toHaveBeenCalledTimes(2);
		expect(store.status).toEqual(saved);
		expect(store.fetchedAt).toBe(0);
		expect(store.isStale()).toBe(true);

		connection.status.phase = 'live';
		const fresh = Promise.withResolvers<{ data: MaintenanceStatusView }>();
		api.mockReturnValueOnce(fresh.promise);
		store.observePhase('live');
		expect(api).toHaveBeenCalledTimes(3);
		expect(store.status).toEqual(saved);
		fresh.resolve({ data: inactive() });
		await flush();
		expect(store.status).toBeNull();
		expect(store.fetchedAt).toBeNull();
		expect(store.isStale()).toBe(false);
		store.close();
	});

	it('degrades on a fresh live 404 and restores polling after a later successful live fetch', async () => {
		const api = vi
			.fn()
			.mockResolvedValueOnce({ data: active({ handoff_unknown: true }) })
			.mockRejectedValueOnce(Object.assign(new Error('not found'), { status: 404 }))
			.mockResolvedValue({ data: active() });
		const { clock, store } = setup(api);
		store.open();
		await flush();
		expect(store.status?.handoff_unknown).toBe(true);

		await clock.advanceAsync(15_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(2);
		expect(store.status).toBeNull();
		expect(store.fetchedAt).toBeNull();
		expect(store.isStale()).toBe(false);

		await clock.advanceAsync(60_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(2);

		await store.refresh();
		await flush();
		expect(api).toHaveBeenCalledTimes(3);
		expect(store.status?.active).toBe(true);
		expect(store.fetchedAt).toBe(75_000);
		expect(store.isStale()).toBe(false);

		await clock.advanceAsync(15_000);
		await flush();
		expect(api).toHaveBeenCalledTimes(4);
		store.close();
	});

});
