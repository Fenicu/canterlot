import { seedMachineDiagnostics } from '../../testing/fake-hub';
import { bootSecondary } from './secondary-fixture';
import { expect, test } from './fixtures';

const MARKER = 'fixture_private_marker_e2e';

function event(index: number) {
	return {
		kind: 'connection_event',
		code: index < 3 ? 'connection_opened' : 'connection_closed',
		reason: index < 3 ? null : 'transport_error',
		source: 'hub_diagnostics',
		certainty: 'observed',
		observed_at: new Date(Date.UTC(2026, 0, 1, 0, index)).toISOString(),
		observed_at_ms: null,
		received_at: null,
		delay_ms: null,
		occurrences: null,
		late: false,
		inference: index === 2 ? 'replacement_not_proven_disconnect' : null,
		explanation: 'fixed server explanation'
	};
}

test('карточка машины показывает диагностику, пустые возможности и продолжение хронологии', async ({ page }) => {
	const booted = await bootSecondary(page, '/machines', (api) => {
		const machine = [...api.machines.values()].find((item) => item.name === 'workstation')!;
		seedMachineDiagnostics(api, machine.id, {
			versions: {
				hub: '1.83.0',
				worker: {
					value: '1.83.0',
					source: 'worker_report',
					reported_at: '2026-01-01T00:00:00.000Z',
					explanation: 'fixed'
				},
				components: [
					{
						id: 'claude_code',
						status: 'installed',
						installed_version: '2.1.319',
						min_version: '2.0.0',
						latest_version: '2.1.320',
						sandbox_unavailable: false,
						source: 'worker_report'
					}
				],
				components_source: 'worker_report'
			},
			capabilities: {
				source: 'live_connection',
				reported_at: null,
				items: [],
				explicit_empty: true,
				filtered: false,
				explanation: 'fixed'
			},
			connection: {
				role: 'worker',
				availability: 'available',
				availability_source: 'hub_database',
				availability_at: '2026-01-01T00:00:00.000Z',
				live_presence: 'present',
				live_source: 'hub_registry',
				observed_opens: 2,
				observed_closes: 1,
				coverage_lost: 0,
				open_episodes: 0,
				last_observed_disconnect_at: '2026-01-01T00:05:00.000Z',
				explanation: 'fixed'
			},
			journals: {
				cj: {
					state: 'open',
					committed_seq: 12,
					updated_at: '2026-01-01T00:00:00.000Z',
					source: 'hub_database',
					explanation: 'fixed'
				},
				sessions: { open: 1, closed: 0, discarded: 0 },
				stops: [],
				stops_truncated: false
			},
			metrics: {
				state: 'stale',
				source: 'hub_database',
				observed_at: '2026-01-01T00:00:00.000Z',
				received_at: '2026-01-01T00:00:05.000Z',
				observed_age_ms: 125_000,
				received_age_ms: 120_000,
				stale: true,
				invalidated: false,
				explanation: 'fixed'
			},
			heartbeat: {
				age_ms: null,
				source: 'none',
				certainty: 'unknown',
				explanation: 'fixed'
			},
			sync: {
				source: 'hub_database',
				window_days: 7,
				sources: [],
				sources_truncated: false,
				lost_total: 3,
				lost_current: 3,
				explanation: 'fixed'
			},
			excerpts: [
				{
					code: MARKER,
					occurrences: 2,
					late_occurrences: 1,
					last_received_at: '2026-01-01T00:00:00.000Z',
					explanation: 'fixed'
				}
			],
			chronology: {
				items: Array.from({ length: 25 }, (_, index) => event(index)),
				next_cursor: null,
				source: 'hub_database'
			},
			configuration: {
				source: 'hub_metadata',
				generated_at: '2026-01-01T00:00:00.000Z',
				report: 'reported',
				read_only: true,
				checks: [
					{
						check: 'diagnostics',
						status: 'applies',
						reason: 'capability_present',
						required: ['diagnostic_batches_v1'],
						missing: [],
						source: 'worker_report',
						explanation: 'fixed'
					},
					{
						check: 'mcp_servers',
						status: 'unknown',
						reason: 'capabilities_unknown',
						required: ['mcp_servers_v1'],
						missing: [],
						source: 'none',
						explanation: 'fixed'
					}
				],
				harnesses: []
			}
		});
	});
	await expect(page.locator('[data-machine-diagnostics]')).toBeVisible({ timeout: 15_000 });
	const root = page.locator('[data-machine-diagnostics]');
	await expect(root).toContainText('Диагностика машины');
	await expect(root).toContainText('Согласовано пусто: дополнительных возможностей нет');
	await expect(root).toContainText('2.1.319');
	await expect(root).toContainText('Неизвестно: сигнал не наблюдался');
	await expect(root).toContainText('устарели');
	await expect(root).toContainText('применимо');
	await expect(root).toContainText('неизвестно');
	await expect(root).toContainText('Неизвестное событие');
	expect((await page.locator('body').innerText()).includes(MARKER)).toBe(false);
	const events = root.locator('[data-diagnostics-event]');
	await expect(events).toHaveCount(20);
	await root.getByRole('button', { name: 'Показать ещё' }).click();
	await expect(events).toHaveCount(25);
	await expect(root.getByRole('button', { name: 'Показать ещё' })).toHaveCount(0);
	const box = await page.locator('.secondary-body').evaluate((body) => ({
		scrollWidth: body.scrollWidth,
		clientWidth: body.clientWidth
	}));
	expect(box.scrollWidth).toBeLessThanOrEqual(box.clientWidth);
	expect(booted.api.machines.size).toBeGreaterThanOrEqual(1);
});

test('ошибка диагностики показывает понятный отказ и не повторяет сырой текст', async ({ page }) => {
	const booted = await bootSecondary(page, '/machines', (api) => {
		api.diagnosticsFailure = MARKER;
	});
	const root = page.locator('[data-machine-diagnostics]');
	await expect(root).toContainText('Не удалось загрузить диагностику', { timeout: 15_000 });
	expect((await root.innerText()).includes(MARKER)).toBe(false);
	booted.api.diagnosticsFailure = null;
	await root.getByRole('button', { name: 'Повторить' }).click();
	await expect(root).not.toContainText('Не удалось загрузить диагностику');
	await expect(root).toContainText('Диагностика машины');
});
