import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { components } from '#lib/api/generated/openapi.js';
import { NetworkError } from '#lib/api/http.js';
import ComposeUpdate from '#lib/screens/settings/ComposeUpdate.svelte';
import { readPendingApply, PENDING_KEY, type PendingStorage } from '#lib/updates/pendingApply.js';
import type { HubReleaseApi } from '#lib/updates/updatesStore.js';

type UpdatesView = components['schemas']['UpdatesView'];

function memory(): PendingStorage & { map: Map<string, string> } {
	const map = new Map<string, string>();
	return {
		map,
		getItem: (key) => map.get(key) ?? null,
		setItem: (key, value) => { map.set(key, value); },
		removeItem: (key) => { map.delete(key); }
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

describe('settings/compose update release notice', () => {
	let instance: ReturnType<typeof mount> | undefined;

	afterEach(async () => {
		if (instance) await unmount(instance);
		instance = undefined;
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
				deployment: 'compose',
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
		const apply = vi.fn<(version: string, key: string) => Promise<{ run_id: string }>>(async () => ({ run_id: 'run-1' }));
		const storage = memory();
		show({
			updates: view({ running_sessions: 2, updater: { available: true, reason: null, run: null } }),
			api: { get: async () => view(), check: async () => view(), apply },
			storage
		});
		button('Обновить установку')!.click();
		flushSync();
		const body = document.body.textContent ?? '';
		expect(body).toContain('Стек остановится на несколько минут; идущие сессии (2) прервутся');
		button('Продолжить')!.click();
		await vi.waitFor(() => expect(apply).toHaveBeenCalledOnce());
		expect(apply.mock.calls[0]?.[0]).toBe('1.3.0');
		expect(apply.mock.calls[0]?.[1]).toEqual(expect.any(String));
		expect(storage.map.get(PENDING_KEY)).toContain('1.3.0');
		expect(readPendingApply(storage)?.version).toBe('1.3.0');
	});

	it('retry_after_network_error_sends_the_same_idempotency_key', async () => {
		const apply = vi
			.fn<(version: string, key: string) => Promise<{ run_id: string }>>()
			.mockRejectedValueOnce(new NetworkError('hub_unavailable'))
			.mockResolvedValueOnce({ run_id: 'run-1' });
		show({
			updates: view({ updater: { available: true, reason: null, run: null } }),
			api: { get: async () => view(), check: async () => view(), apply },
			storage: memory()
		});
		button('Обновить установку')!.click();
		flushSync();
		button('Продолжить')!.click();
		await vi.waitFor(() => expect(apply).toHaveBeenCalledTimes(1));
		await vi.waitFor(() => expect(document.body.textContent).toContain('Хаб недоступен'));
		button('Продолжить')!.click();
		await vi.waitFor(() => expect(apply).toHaveBeenCalledTimes(2));
		expect(apply.mock.calls[0]?.[1]).toBeTruthy();
		expect(apply.mock.calls[1]?.[1]).toBe(apply.mock.calls[0]?.[1]);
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
