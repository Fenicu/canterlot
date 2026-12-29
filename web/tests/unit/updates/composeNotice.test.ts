import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { components } from '#lib/api/generated/openapi.js';
import { ApiError, NetworkError } from '#lib/api/http.js';
import { retireOwner } from '#lib/storage/owner.js';
import ComposeUpdate from '#lib/screens/settings/ComposeUpdate.svelte';
import { PENDING_KEY, requestId, type PendingStorage } from '#lib/updates/pendingApply.js';
import type { ApplyState, HubReleaseApi } from '#lib/updates/updatesStore.js';

type UpdatesView = components['schemas']['UpdatesView'];

function memory(): PendingStorage & { map: Map<string, string> } {
	const map = new Map<string, string>();
	return {
		map,
		getItem: (key) => map.get(key) ?? null,
		setItem: (key, value) => { map.set(key, value); }
	};
}

function view(overrides: Partial<UpdatesView> = {}): UpdatesView {
	return {
		current: '1.2.2',
		check: 'on',
		latest: { version: '1.3.0', published_at: '2026-12-06T10:00:00.000Z', notes_markdown: '## Добавлено\n\n- кнопка обновления' },
		checked_at: '2026-12-07T10:00:00.000Z',
		check_error: null,
		running_sessions: 0,
		updater: { available: false, reason: 'not_enabled', run: null },
		...overrides
	};
}

const owner = '00000000-0000-0000-0000-000000000000';
const offer = view({ running_sessions: 2, updater: { available: true } });
const offline = new NetworkError();
const missing = new ApiError(404, 'not_found', '', 'browser', 'never', '');
const now = '2026-12-07T10:00:00Z';
function client() {
	return {
		get: vi.fn(async () => offer),
		check: vi.fn(async () => offer),
		apply: vi.fn<HubReleaseApi['apply']>(async () => ({ run_id: 'accepted' })),
		request: vi.fn<HubReleaseApi['request']>().mockRejectedValue(missing),
		version: vi.fn(async () => '1.2.2')
	};
}

describe('settings/compose update release notice', () => {
	let instance: ReturnType<typeof mount> | undefined;

	beforeEach(() => {
		vi.stubGlobal('navigator', { onLine: true, locks: { request: async (_: string, fn: () => unknown) => fn() } });
	});
	afterEach(async () => {
		if (instance) await unmount(instance);
		instance = undefined;
		vi.unstubAllGlobals();
		vi.useRealTimers();
		document.body.textContent = '';
	});

	function show(props: {
		updates?: UpdatesView | null;
		api?: HubReleaseApi | null;
		storage?: PendingStorage | null;
	} = {}): void {
		instance = mount(ComposeUpdate, {
			target: document.body,
			props: {
				deployment: 'compose', owner,
				current: '1.2.2',
				updates: 'updates' in props ? props.updates : view(),
				api: props.api ?? null,
				storage: props.storage ?? memory()
			}
		});
		flushSync();
	}

	const button = (text: string) =>
		[...document.querySelectorAll('button')].find((entry) => entry.textContent?.includes(text));
	const command = () => document.querySelector('[data-update-command]')?.textContent ?? '';

	it('notice_shows_command_without_updater', () => {
		show();
		const body = document.body.textContent ?? '';
		expect(body).toContain('Доступна');
		expect(body).toContain('1.3.0');
		expect(body).toContain('кнопка обновления');
		expect(command()).toContain('V=1.3.0\n');
		expect(button('Обновить установку')).toBeUndefined();
	});

	it('button_confirms_with_running_sessions_count', async () => {
		const api = client();
		const { apply } = api;
		const storage = memory();
		show({
			updates: view({ running_sessions: 2, updater: { available: true, reason: null, run: null } }),
			api,
			storage
		});
		button('Обновить установку')!.click();
		flushSync();
		const body = document.body.textContent ?? '';
		expect(body).toContain('Хаб будет недоступен несколько минут. Обновление прервёт 2 сессии.');
		button('Продолжить')!.click();
		await vi.waitFor(() => expect(apply).toHaveBeenCalledOnce());
		expect(apply.mock.calls[0]?.[0]).toBe('1.3.0');
		expect(apply.mock.calls[0]?.[1]).toEqual(expect.any(String));
		const saved = storage.map.get(PENDING_KEY + '.' + owner);
		expect(saved).toContain('1.3.0');
		expect(saved).toContain(apply.mock.calls[0]![1]);
	});

	function confirm() {
		button('Обновить установку')!.click();
		flushSync();
		button('Продолжить')!.click();
		flushSync();
	}

	it('recovers a lost reply only by addressed reads, even with a foreign success', async () => {
		const api = client();
		api.apply.mockRejectedValue(offline);
		show({ updates: offer, api });
		confirm();
		await vi.waitFor(() => expect(api.request).toHaveBeenCalled());
		const id = requestId(owner, api.apply.mock.calls[0]![1]);
		expect(api.request).toHaveBeenCalledWith(id);
		api.get.mockResolvedValue(view({ latest: null, updater: { available: true, last: {
			schema: 1, id: 'other', from: '1.2.2', target: '1.3.0', state: 'done',
			outcome: 'done', sticky_no_restore: false, started_at: now, steps: []
		} } }));
		api.request.mockResolvedValue({ request_id: id, version: '1.3.0', state: 'confirmed',
			run_id: 'accepted', elapsed_source: 'unknown', observed_at: now, requested_at: now });
		button('Проверить состояние')!.click();
		await vi.waitFor(() => expect(document.body.textContent).toContain('Заявка принята'));
		expect(document.body.textContent).not.toContain('Хаб обновлён');
		expect(button('Продолжить')).toBeUndefined();
		expect(button('Обновить установку')).toBeUndefined();
		expect(api.apply).toHaveBeenCalledOnce();
	});

	it.each([
		{ running_sessions: 7 },
		{ updater: { available: false } },
		{ latest: { ...offer.latest!, version: '1.4.0' } }
	])('requires new consent for a changed preview %j', async change => {
		const api = client();
		show({ updates: offer, api });
		api.get.mockResolvedValue({ ...offer, ...change });
		confirm();
		await vi.waitFor(() => expect(button('Продолжить')).toBeUndefined());
		expect(api.apply).not.toHaveBeenCalled();
	});

	it.each(['quota', 'corrupt', 'lock', 'readback'])('fails closed on %s', async fault => {
		const api = client();
		const storage = memory();
		if (fault === 'quota') storage.setItem = () => { throw Error('quota'); };
		if (fault === 'readback') storage.setItem = () => {};
		if (fault === 'corrupt') storage.map.set(PENDING_KEY, '{');
		if (fault === 'lock') vi.stubGlobal('navigator', { onLine: true });
		show({ updates: offer, api, storage });
		if (button('Обновить установку')) confirm();
		await vi.waitFor(() => expect(document.querySelector('[role=alert]')?.textContent).toContain('согласовать вкладки'));
		expect(api.apply).not.toHaveBeenCalled();
		if (fault === 'corrupt') expect(storage.map.get(PENDING_KEY)).toBe('{');
	});

	it('cancels during final validation and ignores a double tap', async () => {
		const api = client();
		const check = Promise.withResolvers<UpdatesView>();
		show({ updates: offer, api });
		api.get.mockReturnValueOnce(check.promise);
		button('Обновить установку')!.click();
		flushSync();
		button('Продолжить')!.click();
		button('Продолжить')!.click();
		button('Отмена')!.click();
		check.resolve(offer);
		await vi.waitFor(() => expect(api.get).toHaveBeenCalledTimes(3));
		expect(api.apply).not.toHaveBeenCalled();
		expect(button('Продолжить')).toBeUndefined();
	});

	it('dispatches once on a double tap and never promotes the reserved number', async () => {
		const api = client();
		api.apply.mockRejectedValue(new ApiError(409, 'unknown_release', '', 'browser', 'never', '',
			{ detail: 'request_binding_write' }));
		api.request.mockImplementation(async request_id => ({
			request_id, version: '1.3.0', state: 'dispatching', reserved_run_id: 'reserve',
			requested_at: now, observed_at: now, elapsed_source: 'unknown'
		}));
		const storage = memory();
		show({ updates: offer, api, storage });
		button('Обновить установку')!.click();
		flushSync();
		button('Продолжить')!.click();
		button('Продолжить')!.click();
		await vi.waitFor(() => expect(document.body.textContent).toContain('передаёт заявку'));
		expect(storage.getItem(PENDING_KEY + '.' + owner)).not.toContain('reserve');
		expect(button('Обновить установку')).toBeUndefined();
		expect(api.apply).toHaveBeenCalledOnce();
	});

	it('preserves a proven refusal even if saving the POST response fails', async () => {
		const api = client();
		const storage = memory();
		api.apply.mockImplementation(async () => {
			storage.setItem = () => { throw Error('quota'); };
			throw new ApiError(409, 'low_disk', '', 'browser', 'never', '');
		});
		show({ updates: offer, api, storage });
		confirm();
		await vi.waitFor(() => expect(document.body.textContent).toContain('согласовать вкладки'));
		expect(document.body.textContent).toContain('Не хватает места');
		expect(button('Обновить установку')).toBeUndefined();
		expect(api.apply).toHaveBeenCalledOnce();
	});

	it('preserves the explicit refusal across a 404 and requires a fresh confirmation', async () => {
		const api = client();
		api.apply.mockRejectedValue(new ApiError(409, 'low_disk', '', 'browser', 'never', ''));
		show({ updates: offer, api });
		confirm();
		await vi.waitFor(() => expect(document.body.textContent).toContain('Не хватает места'));
		expect(button('Продолжить')).toBeUndefined();
		expect(button('Обновить установку')).toBeDefined();
		expect(api.apply).toHaveBeenCalledOnce();
	});

	it('does not replace a newer receipt with a late refusal after navigation', async () => {
		const api = client();
		const response = Promise.withResolvers<{ run_id: string }>();
		api.apply.mockReturnValue(response.promise);
		const storage = memory();
		show({ updates: offer, api, storage });
		confirm();
		await vi.waitFor(() => expect(api.apply).toHaveBeenCalledOnce());
		await unmount(instance!);
		instance = undefined;
		const saved = JSON.stringify({ receipt: { version: '1.3.0', idempotency_key: 'later', started_at: now, phase: 'sent' } });
		storage.setItem(PENDING_KEY + '.' + owner, saved);
		response.reject(new ApiError(409, 'low_disk', '', 'browser', 'never', ''));
		await response.promise.catch(() => {});
		expect(storage.getItem(PENDING_KEY + '.' + owner)).toBe(saved);
	});

	it('retires the owner before a delayed acceptance can write any data', async () => {
		const api = client();
		const response = Promise.withResolvers<{ run_id: string }>();
		api.apply.mockReturnValue(response.promise);
		const storage = memory();
		show({ updates: offer, api, storage });
		confirm();
		await vi.waitFor(() => expect(api.apply).toHaveBeenCalledOnce());
		retireOwner();
		storage.map.clear();
		response.resolve({ run_id: 'accepted' });
		await response.promise;
		flushSync();
		expect(storage.map.size).toBe(0);
		expect(document.body.textContent).not.toContain('1.3.0');
	});

	it('reads the same request after returning and never accepts a different run id', async () => {
		const api = client();
		const storage = memory();
		show({ updates: offer, api, storage });
		confirm();
		await vi.waitFor(() => expect(storage.getItem(PENDING_KEY + '.' + owner)).toContain('accepted'));
		await unmount(instance!);
		document.body.textContent = '';
		const id = requestId(owner, api.apply.mock.calls[0]![1]);
		api.request.mockResolvedValue({ request_id: id, version: '1.3.0', state: 'confirmed', run_id: 'different',
			requested_at: now, observed_at: now, elapsed_source: 'unknown' });
		show({ updates: offer, api, storage });
		await vi.waitFor(() => expect(document.body.textContent).toContain('расходятся'));
		expect(storage.getItem(PENDING_KEY + '.' + owner)).toContain('accepted');
		expect(button('Обновить установку')).toBeUndefined();
		expect(api.apply).toHaveBeenCalledOnce();
	});

	describe('higher release after a restart without another updater run', () => {
		const oldKey = 'previous-request';
		const id = requestId(owner, oldKey);
		const last = {
			id: 'previous', request_id: id, from: '1.2.2', target: '1.3.0', started_at: now,
			state: 'failed', outcome: 'failed', error_code: 'init_failed', sticky_no_restore: true, revision: 8
		};
		const next = view({ current: last.target, latest: { ...offer.latest!, version: '1.4.0' },
			updater: { available: true, last }, running_sessions: 2 });
		const linked = { request_id: id, run_id: last.id, version: last.target, state: 'confirmed',
			requested_at: now, observed_at: now, elapsed_source: 'unknown', last };
		let api: ReturnType<typeof client>;

		beforeEach(() => {
			vi.useFakeTimers();
			api = client();
			api.get.mockResolvedValue(next);
			api.version.mockResolvedValue(last.target);
			api.request.mockImplementation(async address => {
				if (address !== id) throw missing;
				return linked;
			});
		});

		async function open(link = true) {
			const storage = memory();
			if (link) storage.setItem(PENDING_KEY, JSON.stringify({
				version: last.target, started_at: now, idempotency_key: oldKey
			}));
			show({ updates: next, api, storage });
			await vi.advanceTimersByTimeAsync(0);
			expect(api.apply).not.toHaveBeenCalled();
			return storage;
		}

		async function refuseC(mode: 'explicit' | 'lost' | 'deleted', previous: ApplyState = linked) {
			const storage = await open();
			api.apply.mockRejectedValueOnce(mode === 'lost' ? offline : new ApiError(409, 'low_disk', '', 'browser', 'never', ''));
			api.request.mockImplementation(async request_id => {
				if (request_id === id) return previous;
				if (mode === 'deleted' || request_id !== requestId(owner, api.apply.mock.calls[0]![1])) throw missing;
				return { request_id, version: '1.4.0', state: 'refused', reserved_run_id: 'reserve',
					requested_at: now, observed_at: now, elapsed_source: 'unknown' };
			});
			confirm();
			await vi.advanceTimersByTimeAsync(0);
			expect(api.apply).toHaveBeenCalledOnce();
			const key = api.apply.mock.calls[0]![1];
			expect(key).not.toBe(oldKey);
			expect(document.body.textContent).toContain('Хаб отклонил заявку');
			await unmount(instance!);
			instance = undefined;
			return { storage, key };
		}

		const done = { ...last, state: 'done', outcome: 'done', sticky_no_restore: false, error_code: null };
		const completed = { ...next, current: '1.3.1', updater: { available: true, last: done } };

		async function refusedAfterDone(current = completed.current) {
			const snapshot = { ...completed, current };
			api.get.mockResolvedValue(snapshot);
			api.version.mockResolvedValue(current);
			const previous = { ...linked, last: done };
			api.request.mockResolvedValue(previous);
			const { storage, key } = await refuseC('explicit', previous);
			const refused = { request_id: requestId(owner, key), version: '1.4.0', state: 'refused',
				reserved_run_id: 'reserve', requested_at: now, observed_at: now, elapsed_source: 'unknown' };
			return { snapshot, storage, key, refused };
		}

		it.each(['dispatching', 'reserved', 'pending', 'ambiguous', 'revision', 'config', 'stale',
			'reservation', 'request', 'empty', 'wrong id', 'wrong version'])(
			'withholds retry after completed B and explicit refusal of C until fresh proof (%s)', async fault => {
				const { snapshot, storage, key, refused } = await refusedAfterDone();
				if (fault === 'config') api.version.mockResolvedValue(last.from);
				else if (fault === 'stale') api.get.mockResolvedValue({ ...snapshot, updater: { ...snapshot.updater, revision: 7 } });
				else if (fault === 'empty') api.get.mockResolvedValue({ ...snapshot, updater: { available: true } });
				else if (fault === 'request') api.get.mockResolvedValue({ ...snapshot,
					updater: { available: true, last: { ...done, request_id: refused.request_id } } });
				else if (fault === 'reservation') api.request.mockResolvedValue({ ...refused, reserved_run_id: done.id });
				else if (fault === 'revision') api.request.mockResolvedValue({ ...refused, revision: 8 });
				else if (fault === 'wrong id') api.request.mockResolvedValue({ ...refused, request_id: id });
				else if (fault === 'wrong version') api.request.mockResolvedValue({ ...refused, version: last.target });
				else api.request.mockResolvedValue({ ...refused, state: fault });
				show({ updates: snapshot, api, storage });
				expect.soft(button('Обновить установку')).toBeUndefined();
				await vi.advanceTimersByTimeAsync(0);
				if (button('Обновить установку')) confirm();
				await vi.advanceTimersByTimeAsync(0);
				expect.soft(api.apply).toHaveBeenCalledOnce();
				expect.soft(button('Обновить установку')).toBeUndefined();
				expect.soft(document.querySelector('[data-update-command]')).toBeNull();

				api.get.mockResolvedValue(snapshot);
				api.version.mockResolvedValue(snapshot.current);
				api.request.mockResolvedValue(refused);
				button('Проверить состояние')!.click();
				await vi.advanceTimersByTimeAsync(0);
				expect(button('Продолжить')).toBeUndefined();
				expect(button('Обновить установку')).toBeDefined();
				confirm();
				await vi.advanceTimersByTimeAsync(0);
				expect(api.apply).toHaveBeenCalledTimes(2);
				expect(api.apply.mock.calls[1]![1]).not.toBe(key);
			}
		);

		it.each(['1.3.0', '1.3.1'])('rechecks a refused request in an open dialog after completed B at %s', async current => {
			const { snapshot, storage, refused } = await refusedAfterDone(current);
			show({ updates: snapshot, api, storage });
			await vi.advanceTimersByTimeAsync(0);
			button('Обновить установку')!.click();
			flushSync();
			api.request.mockClear().mockResolvedValue({ ...refused, state: 'dispatching' });
			button('Продолжить')!.click();
			await vi.advanceTimersByTimeAsync(0);
			expect(api.request.mock.calls[0]).toEqual([refused.request_id]);
			expect(api.apply).toHaveBeenCalledOnce();
			expect(button('Продолжить')).toBeUndefined();
			expect(button('Обновить установку')).toBeUndefined();
		});

		it.each(['explicit', 'lost', 'deleted'] as const)('rechecks B and refused C before a fresh retry (%s)', async mode => {
			const { storage, key } = await refuseC(mode);
			const address = requestId(owner, key);
			api.request.mockClear();
			show({ updates: next, api, storage });
			await vi.advanceTimersByTimeAsync(0);
			expect(api.request).toHaveBeenCalledExactlyOnceWith(address);
			expect(document.body.textContent).toContain(mode === 'lost' ? 'Причина недоступна' : 'Не хватает места');
			expect(document.body.textContent).toContain('Автоматический откат запрещён');
			expect(document.body.textContent).toContain('Обновить вручную');
			expect(button('Продолжить')).toBeUndefined();
			button('Обновить установку')!.click();
			flushSync();
			expect(document.body.textContent).toContain('Обновление прервёт 2 сессии');
			expect(api.apply).toHaveBeenCalledOnce();
			api.version.mockClear();
			api.request.mockClear();
			button('Продолжить')!.click();
			await vi.advanceTimersByTimeAsync(0);
			expect(api.apply).toHaveBeenCalledTimes(2);
			expect(api.version.mock.invocationCallOrder[0]).toBeLessThan(api.apply.mock.invocationCallOrder[1]!);
			expect(api.request.mock.calls[0]).toEqual([address]);
			expect(api.request.mock.invocationCallOrder[0]).toBeLessThan(api.apply.mock.invocationCallOrder[1]!);
			expect(api.apply.mock.calls[1]![0]).toBe('1.4.0');
			expect([oldKey, key]).not.toContain(api.apply.mock.calls[1]![1]);
		});

		it('keeps a conflict observed in another tab while retrying refused C', async () => {
			const { storage } = await refuseC('explicit');
			show({ updates: next, api, storage });
			await vi.advanceTimersByTimeAsync(0);
			const slot = PENDING_KEY + '.' + owner;
			const saved = JSON.parse(storage.getItem(slot)!);
			saved.receipt.phase = 'conflict';
			storage.setItem(slot, JSON.stringify(saved));
			confirm();
			await vi.advanceTimersByTimeAsync(0);
			expect(api.apply).toHaveBeenCalledOnce();
			expect(button('Обновить установку')).toBeUndefined();
			expect(document.body.textContent).toContain('расходятся');
		});

		it.each(['ambiguous', 'pending', 'dispatching', 'reserved', 'run', 'last', 'current', 'version',
			'identity', 'config', 'stale', 'missing', 'same request', 'same reservation'])(
			'blocks conflicting proof for refused C during final consent and refresh (%s)', async fault => {
				const { storage, key } = await refuseC('lost');
				show({ updates: next, api, storage });
				await vi.advanceTimersByTimeAsync(0);
				const request_id = requestId(owner, key);
				const refused = { request_id, version: '1.4.0', state: 'refused', reserved_run_id: 'reserve',
					requested_at: now, observed_at: now, elapsed_source: 'unknown' };
				if (fault === 'missing') api.request.mockRejectedValue(missing);
				else if (fault === 'config') api.version.mockResolvedValue(last.from);
				else if (fault === 'stale') api.get.mockResolvedValue({ ...next, updater: { available: true, last, revision: 7 } });
				else if (fault === 'same request') api.get.mockResolvedValue({ ...next, updater: { available: true, last: { ...last, request_id } } });
				else if (fault === 'same reservation') api.request.mockResolvedValue({ ...refused, reserved_run_id: last.id });
				else if (fault === 'identity') api.request.mockResolvedValue({ ...refused, request_id: id });
				else if (fault === 'version') api.request.mockResolvedValue({ ...refused, version: last.target });
				else if (fault === 'run') api.request.mockResolvedValue({ ...refused, run_id: last.id });
				else if (fault === 'last' || fault === 'current') api.request.mockResolvedValue({ ...refused, [fault]: last });
				else api.request.mockResolvedValue({ ...refused, state: fault });
				confirm();
				await vi.advanceTimersByTimeAsync(0);
				expect(api.apply).toHaveBeenCalledOnce();
				expect(button('Обновить установку')).toBeUndefined();
				expect(document.querySelector('[data-update-command]')).toBeNull();
			}
		);

		it.each([true, false])('keeps failure history and requires a fresh key for C (linked=%s)', async link => {
			await open(link);
			expect(button('Обновить установку')).toBeDefined();
			expect(document.body.textContent).toContain('Обновить вручную');
			expect(document.body.textContent).toContain('Автоматический откат запрещён');
			expect(document.body.textContent).toContain('Подготовка новой версии завершилась с ошибкой');
			expect(document.body.textContent).toContain('Сейчас отвечает хаб версии 1.3.0');
			expect(document.body.textContent).not.toMatch(/Хаб обновлён|Возвращена версия|восстановлена/);
			button('Обновить установку')!.click();
			flushSync();
			expect(document.body.textContent).toContain('Обновление прервёт 2 сессии');
			expect(api.apply).not.toHaveBeenCalled();
			button('Продолжить')!.click();
			await vi.advanceTimersByTimeAsync(0);
			expect(api.apply).toHaveBeenCalledOnce();
			expect(api.apply).toHaveBeenCalledWith('1.4.0', expect.any(String));
			expect(api.apply.mock.calls[0]![1]).not.toBe(oldKey);
		});

		it.each(['config', 'offline', 'impact', 'absent', 'claim', 'revision', 'active', 'empty', 'newer snapshot'])(
			'revalidates %s under the lock before dispatch', async change => {
				await open();
				expect(button('Обновить установку')).toBeDefined();
				if (change === 'config') api.version.mockResolvedValue(last.from);
				if (change === 'offline') api.version.mockRejectedValue(offline);
				if (change === 'impact') api.get.mockResolvedValue({ ...next, running_sessions: 7 });
				if (change === 'absent') api.get.mockResolvedValue({ ...next, updater: { available: false, last } });
				if (change === 'claim') api.request.mockRejectedValue(missing);
				if (change === 'revision') api.get.mockResolvedValue({ ...next, updater: { available: true, last: { ...last, revision: 7 } } });
				if (change === 'newer snapshot') api.get.mockResolvedValue({ ...next, updater: { available: true, last, revision: 9 } });
				if (change === 'empty') api.get.mockResolvedValue({ ...next, updater: { available: true } });
				if (change === 'active') api.get.mockResolvedValue({ ...next, updater: { available: true, last,
					current: { ...last, id: 'later', revision: 9, state: 'applying', outcome: null } } });
				confirm();
				await vi.advanceTimersByTimeAsync(0);
				expect(api.apply).not.toHaveBeenCalled();
				expect(button('Продолжить')).toBeUndefined();
			}
		);

		it.each(['old', 'mismatch', 'restore_failed', 'restore_conflict', 'init_unknown', 'unresolved', 'unavailable'])(
			'keeps the previous safety guard for %s', async fault => {
				if (fault === 'old') api.get.mockResolvedValue({ ...next, current: last.from });
				if (fault === 'old' || fault === 'mismatch') api.version.mockResolvedValue(last.from);
				if (fault === 'unresolved') api.request.mockRejectedValue(missing);
				if (fault === 'unavailable') api.get.mockResolvedValue({ ...next, updater: { available: false, last } });
				if (['restore_failed', 'restore_conflict', 'init_unknown'].includes(fault)) {
					const failed = { ...last, error_code: fault };
					api.get.mockResolvedValue({ ...next, updater: { available: true, last: failed } });
					api.request.mockResolvedValue({ ...linked, last: failed });
				}
				await open();
				expect(button('Обновить установку')).toBeUndefined();
				expect(document.querySelector('[data-update-command]')).toBeNull();
			}
		);

		it('distinguishes a later manual version from the historical completed target', async () => {
			api.get.mockResolvedValue(completed);
			api.version.mockResolvedValue('1.3.1');
			api.request.mockResolvedValue({ ...linked, last: done });
			await open();
			expect(button('Обновить установку')).toBeDefined();
			expect(document.body.textContent).toContain('Сейчас отвечает хаб версии 1.3.1');
			expect(document.body.textContent).not.toContain('Хаб обновлён');
		});
	});

	it('unavailable_reason_is_shown', () => {
		show({
			updates: view({ updater: { available: false, reason: 'rootless_docker', run: null } })
		});
		const body = document.body.textContent ?? '';
		expect(body).toContain('rootless Docker');
		expect(body).not.toContain('rootless_docker');
		expect(button('Обновить установку')).toBeUndefined();
	});
});

describe('recovery without resubmission', () => {
	const instances: ReturnType<typeof mount>[] = [];
	const key = 'key_one';
	const id = 'fb0c87736a9f4874f79d0b1de32e6c0f';
	const legacy = JSON.stringify({ version: '1.3.0', idempotency_key: key, started_at: now });
	const base = { request_id: id, version: '1.3.0', requested_at: now, observed_at: now, elapsed_source: 'unknown' };
	const run = { id: 'mine', request_id: id, target: '1.3.0', from: '1.2.2', started_at: now, steps: [] };
	let storage: ReturnType<typeof memory>;
	let api: ReturnType<typeof client>;

	beforeEach(() => {
		vi.useFakeTimers();
		vi.stubGlobal('navigator', { onLine: true, locks: { request: async (_: string, fn: () => unknown) => fn() } });
		api = client();
		storage = memory();
		storage.setItem(PENDING_KEY, legacy);
	});
	afterEach(async () => {
		for (const instance of instances.splice(0)) await unmount(instance);
		document.body.textContent = '';
		vi.unstubAllGlobals();
		vi.useRealTimers();
		expect(api.apply).not.toHaveBeenCalled();
		expect(storage.getItem(PENDING_KEY)).toBe(legacy);
	});

	async function open() {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instances.push(mount(ComposeUpdate, { target, props: { deployment: 'compose', current: '1.2.2', owner, storage, api, updates: offer } }));
		flushSync();
		await vi.advanceTimersByTimeAsync(0);
		return target;
	}
	function result(state: string, error_code: string | null, sticky_no_restore = false, revision = 8) {
		api.request.mockResolvedValue({ ...base, state: 'confirmed', run_id: run.id, revision,
			last: { ...run, revision, state, outcome: state, error_code, sticky_no_restore } });
	}

	it.each([
		['reserved', 'зарегистрирована'], ['dispatching', 'передаёт'], ['ambiguous', 'неизвестен'],
		['refused', 'Причина недоступна']
	])('distinguishes %s without binding the reservation', async (state, message) => {
		api.request.mockResolvedValue({ ...base, state, reserved_run_id: 'mine' });
		api.get.mockResolvedValue(view({ updater: { available: true, last: { ...run, state: 'done', outcome: 'done' } } }));
		const page = await open();
		expect(api.request).toHaveBeenCalledWith(id);
		expect(page.textContent).toContain(message);
		expect(page.textContent).not.toContain('Хаб обновлён');
	});

	it('keeps 404 uncertain and never promotes unverified legacy data', async () => {
		const page = await open();
		expect(page.textContent).toContain('неизвестен');
		expect(page.textContent).not.toContain('Обновить установку');
		expect(storage.getItem(PENDING_KEY + '.' + owner)).toBeNull();
	});

	it.each([
		['restored', 'init_exit_3', false, '1.2.2', 'Возвращена версия 1.2.2', 'до миграций'],
		['restored', 'init_exit_3', false, '1.3.0', 'Версия не совпадает', '1.3.0'],
		['failed', 'restore_failed', true, '1.2.2', 'Не удалось вернуть', 'на хосте'],
		['failed', 'init_failed', true, '1.2.2', 'Автоматический откат запрещён', 'ошибкой'],
		['failed', 'init_unknown', true, '1.2.2', 'Автоматический откат запрещён', 'неизвестен'],
		['done', null, false, '1.2.2', 'Версия не совпадает', '1.2.2'],
		['done', null, false, '1.3.0', 'Хаб обновлён до 1.3.0', '1.3.0']
	] as const)('checks %s %s against config %s %s', async (state, code, sticky, version, title, detail) => {
		result(state, code, sticky);
		api.version.mockResolvedValue(version);
		api.get.mockResolvedValue(view({ current: version, latest: null, updater: { available: true } }));
		const page = await open();
		expect(page.textContent).toContain(title);
		expect(page.textContent).toContain(detail);
		if (!title.startsWith('Возвращена')) expect(page.textContent).not.toContain('Возвращена версия');
		if (!title.startsWith('Хаб обновлён')) expect(page.textContent).not.toContain('Хаб обновлён');
	});

	it('retains the last verified stage through more than 31 seconds of outage and resumes', async () => {
		api.request.mockResolvedValue({ ...base, state: 'confirmed', run_id: run.id, current: { ...run, revision: 3, state: 'verifying' } });
		const page = await open();
		api.get.mockRejectedValue(offline);
		api.request.mockRejectedValue(offline);
		await vi.advanceTimersByTimeAsync(35_000);
		expect(page.textContent).toContain('Восстанавливаем связь');
		expect(page.textContent).toContain('контрольные суммы');
		expect(page.textContent).toContain('docker compose logs updater');
		result('done', null);
		api.get.mockResolvedValue(view({ current: '1.3.0', latest: null }));
		api.version.mockResolvedValue('1.3.0');
		await vi.advanceTimersByTimeAsync(30_000);
		expect(page.textContent).toContain('Хаб обновлён до 1.3.0');
	});

	it('shows a later unrelated installation separately from a sticky failure', async () => {
		result('failed', 'init_unknown', true);
		api.get.mockResolvedValue(view({ current: '1.4.0', updater: { available: true, last: {
			...run, id: 'later', request_id: 'other', revision: 12, state: 'done', outcome: 'done', target: '1.4.0'
		} } }));
		api.version.mockResolvedValue('1.4.0');
		const page = await open();
		expect(page.textContent).toContain('другой запуск');
		expect(page.textContent).toContain('подготовки неизвестен');
		expect(page.textContent).toContain('Хаб 1.4.0');
		expect(page.textContent).not.toContain('Хаб обновлён');
	});

	it('does not report restoration or success while config is unavailable', async () => {
		result('restored', 'init_exit_3');
		api.version.mockRejectedValue(offline);
		const page = await open();
		expect(page.textContent).toContain('Восстанавливаем связь');
		expect(page.textContent).not.toContain('Возвращена версия');
	});

	it('does not present a cached success against an ambiguous address after reload', async () => {
		result('done', null);
		api.get.mockResolvedValue(view({ current: '1.3.0', latest: null }));
		api.version.mockResolvedValue('1.3.0');
		expect((await open()).textContent).toContain('Хаб обновлён');
		api.request.mockResolvedValue({ ...base, state: 'ambiguous', reserved_run_id: 'mine' });
		const page = await open();
		expect(page.textContent).not.toContain('Хаб обновлён');
		expect(page.textContent).toContain('неизвестен');
	});

	it('rejects a conflicting config and installation read even if the target matches config', async () => {
		result('done', null);
		api.version.mockResolvedValue('1.3.0');
		const page = await open();
		expect(page.textContent).not.toContain('Хаб обновлён');
		expect(page.textContent).toContain('Версия не совпадает');
	});

	it('does not promote a mismatched terminal result or expose a second apply', async () => {
		api.request.mockResolvedValue({ ...base, state: 'confirmed', run_id: 'mine',
			last: { ...run, id: 'foreign', state: 'done', outcome: 'done' } });
		api.version.mockResolvedValue('1.3.0');
		const page = await open();
		expect(page.textContent).not.toContain('Хаб обновлён');
		expect(page.textContent).not.toContain('Обновить установку');
	});

	it('keeps failure evidence after an empty updater read and cannot invent a rollback', async () => {
		result('failed', 'restore_failed', true);
		await open();
		api.request.mockResolvedValue({ ...base, state: 'confirmed', run_id: 'mine' });
		const page = await open();
		expect(page.textContent).toContain('Не удалось вернуть');
		expect(page.textContent).not.toContain('Возвращена версия');
		expect(page.textContent).not.toContain('Обновить установку');
	});
	it('allows a new decision after confirmed restoration, without resending the old key', async () => {
		result('restored', 'init_exit_3');
		const page = await open();
		expect(page.textContent).toContain('Возвращена версия 1.2.2');
		expect(page.textContent).toContain('Обновить установку');
		expect(page.textContent).not.toContain('Продолжить');
	});

	it('never replaces revision 8 in another tab with stale success at revision 6', async () => {
		result('failed', 'init_failed', true);
		await open();
		result('done', null, false, 6);
		api.version.mockResolvedValue('1.3.0');
		const page = await open();
		expect(page.textContent).toContain('Автоматический откат запрещён');
		expect(page.textContent).not.toContain('Хаб обновлён');
	});
});
