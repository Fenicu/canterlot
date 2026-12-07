import { describe, expect, it } from 'vitest';
import type { components } from '#lib/api/generated/openapi.js';
import {
	applyConfirmation,
	DISMISSED_KEY,
	dismissVersion,
	enableUpdaterCommand,
	isDismissed,
	isUpdateNewer,
	readDismissedVersion,
	runOf,
	unavailableReasonText,
	type UpdateRun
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
		expect(applyConfirmation(3)).toBe('Стек остановится на несколько минут; идущие сессии (3) прервутся');
	});

	it('a_release_is_newer_only_forward', () => {
		expect(isUpdateNewer(view(null))).toBe(false);
		expect(isUpdateNewer(view({ version: '1.2.2', published_at: '', notes_markdown: '' }))).toBe(false);
		expect(isUpdateNewer(view({ version: '1.3.0', published_at: '', notes_markdown: '' }))).toBe(true);
	});

	it('run_record_is_read_tolerantly', () => {
		const run: UpdateRun = { state: 'applying', from: '1.2.2', target: '1.3.0', steps: [] };
		expect(runOf(view(null, { available: true, reason: null, run: run as unknown as Record<string, never> }))).toEqual(run);
		expect(runOf(view(null))).toBeNull();
		expect(runOf(view(null, { available: true, reason: null, run: 'unknown' as unknown as Record<string, never> }))).toBeNull();
	});
});
