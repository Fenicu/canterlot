import { describe, expect, it, vi } from 'vitest';
import { requestId } from '#lib/updates/pendingApply.js';
import type { components } from '#lib/api/generated/openapi.js';
import {
	applyConfirmation,
	hubReleaseApi,
	DISMISSED_KEY,
	dismissVersion,
	enableUpdaterCommand,
	isDismissed,
	isUpdateNewer,
	readDismissedVersion,
	runOf,
	runOutcomeText,
	unavailableReasonText,
	type RunView
} from '#lib/updates/updatesStore.js';

type UpdatesView = components['schemas']['UpdatesView'];

const view = (latest: UpdatesView['latest'], updater: UpdatesView['updater'] = { available: false, reason: 'not_enabled', run: null }): UpdatesView => ({
	current: '1.2.2',
	check: 'on',
	latest,
	checked_at: null,
	check_error: null,
	running_sessions: 0,
	updater
});

function memory() {
	const map = new Map<string, string>();
	return { map, getItem: (key: string) => map.get(key) ?? null, setItem: (key: string, value: string) => { map.set(key, value); } };
}

function runView(overrides: Partial<RunView> = {}): RunView {
	return {
		schema: 1,
		id: 'run-1',
		from: '1.2.2',
		target: '1.3.0',
		state: 'applying',
		helper: null,
		steps: [],
		outcome: null,
		error_code: null,
		sticky_no_restore: false,
		started_at: '2026-12-07T10:00:00.000Z',
		finished_at: null,
		...overrides
	};
}

describe('состояние обновления установки', () => {
	it('dismissal_is_per_version', () => {
		const storage = memory();
		expect(DISMISSED_KEY).toBe('canterlot.update-dismissed');
		expect(isDismissed(storage, '1.3.0')).toBe(false);
		dismissVersion(storage, '1.3.0');
		expect(readDismissedVersion(storage)).toBe('1.3.0');
		expect(isDismissed(storage, '1.3.0')).toBe(true);
		expect(isDismissed(storage, '1.3.1')).toBe(false);
	});

	it('enable_command_uses_installed_version_and_sums', () => {
		const command = enableUpdaterCommand('1.2.2');
		expect(command).toContain('V=1.2.2');
		expect(command).toContain('download/v$V');
		expect(command).toContain('compose.updater.yaml');
		expect(command).toContain('SHA256SUMS');
		expect(command).toContain('grep " [ *]compose.updater.yaml$" SHA256SUMS | sha256sum -c -');
		expect(command).toContain('COMPOSE_FILE');
		expect(command).toContain('docker compose up -d');
		// Ставится файл установленной версии, а не последней.
		expect(command).not.toContain('1.3.0');
	});

	it('unavailable_reason_is_a_plain_sentence_not_a_code', () => {
		expect(unavailableReasonText('not_enabled')).toContain('не включено');
		expect(unavailableReasonText('rootless_docker')).toContain('rootless Docker');
		expect(unavailableReasonText('docker_desktop')).toContain('Docker Desktop');
		expect(unavailableReasonText('self_container_missing')).not.toContain('self_container_missing');
	});

	it('button_confirmation_names_the_running_sessions', () => {
		expect(applyConfirmation(3)).toBe('Хаб будет недоступен несколько минут. Обновление прервёт 3 сессии.');
		expect(applyConfirmation(1)).toContain('прервёт 1 сессию');
		expect(applyConfirmation(7)).toContain('прервёт 7 сессий');
		expect(applyConfirmation(0)).toBe('Хаб будет недоступен несколько минут. Активных сессий нет.');
	});

	it('a_release_is_newer_only_forward', () => {
		expect(isUpdateNewer(view(null))).toBe(false);
		expect(isUpdateNewer(view({ version: '1.2.2', published_at: '', notes_markdown: '' }))).toBe(false);
		expect(isUpdateNewer(view({ version: '1.3.0', published_at: '', notes_markdown: '' }))).toBe(true);
	});

	it('run_record_is_read_from_the_view', () => {
		const run = runView();
		expect(runOf(view(null, { available: true, reason: null, run }))).toEqual(run);
		expect(runOf(view(null))).toBeNull();
	});

	it('pull_failed_is_shown_as_a_failure_with_its_sentence', () => {
		expect(runOutcomeText(runView({ outcome: 'restored', error_code: 'pull_failed' }))).toBe(
			'Не удалось скачать новые образы: прежняя версия осталась'
		);
	});

	it('unknown_run_code_falls_back_to_a_sentence_naming_the_code', () => {
		const text = runOutcomeText(runView({ outcome: 'failed', error_code: 'mystery_code' }));
		expect(text).toContain('mystery_code');
		expect(text).not.toBe('Обновление не удалось. Подробности в журнале обновлялки');
	});

	it('every_known_run_code_has_a_plain_sentence', () => {
		const restored = new Set(['pull_failed', 'init_exit_3']);
		for (const code of [
			'pull_failed',
			'timeout',
			'helper_lost',
			'restore_failed',
			'file_missing',
			'hub_unhealthy',
			'service_failed',
			'init_not_started',
			'init_exit_3',
			'init_failed'
		]) {
			const text = runOutcomeText(
				runView({ outcome: restored.has(code) ? 'restored' : 'failed', error_code: code })
			);
			expect(text.length).toBeGreaterThan(0);
			expect(text).not.toContain(code);
			expect(text).not.toBe('Обновление не удалось. Подробности в журнале обновлялки');
		}
	});
});

it('matches discovery.rs request_id_is_stable_and_well_formed and reads its exact address', async () => {
	const id = requestId('00000000-0000-0000-0000-000000000000', 'key_one');
	expect(id).toBe('fb0c87736a9f4874f79d0b1de32e6c0f');
	expect(requestId('00010203-0405-0607-0809-0A0B0C0D0E0F', 'key_one')).toBe('1ffa353a0186e79d431f053b8faa19a0');
	const fetcher = vi.fn(async () => Response.json({ request_id: id }));
	vi.stubGlobal('fetch', fetcher);
	try {
		await hubReleaseApi().request(id);
		expect(fetcher).toHaveBeenCalledWith('/api/v1/hub-release/requests/' + id, expect.objectContaining({ method: 'GET' }));
	} finally {
		vi.unstubAllGlobals();
	}
});

it('sends one apply with the stored key, then gets a fresh hub version independently', async () => {
	const fetcher = vi.fn().mockResolvedValueOnce(Response.json({ run_id: 'accepted' }, { status: 202 }))
		.mockResolvedValueOnce(Response.json({ deployment: 'compose', version: '1.3.0' }));
	vi.stubGlobal('fetch', fetcher);
	try {
		const api = hubReleaseApi();
		await expect(api.apply('1.3.0', 'key_one')).resolves.toEqual({ run_id: 'accepted' });
		const [url, options] = fetcher.mock.calls[0]!;
		expect(url).toBe('/api/v1/hub-release/apply');
		expect(options.method).toBe('POST');
		expect(options.headers.get('Idempotency-Key')).toBe('key_one');
		expect(JSON.parse(options.body)).toEqual({ version: '1.3.0' });
		await expect(api.version()).resolves.toBe('1.3.0');
		expect(fetcher).toHaveBeenLastCalledWith('/api/v1/config', expect.objectContaining({ method: 'GET' }));
		expect(fetcher).toHaveBeenCalledTimes(2);
	} finally {
		vi.unstubAllGlobals();
	}
});
