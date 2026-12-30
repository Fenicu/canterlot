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
				stale_after_ms: 90_000,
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

test('порог свежести пересекается на открытом экране без опроса', async ({ page }) => {
	const start = Date.now();
	await page.clock.install({ time: new Date(start) });
	const snapshotAt = new Date(start).toISOString();
	const booted = await bootSecondary(page, '/machines', (api) => {
		const machine = [...api.machines.values()].find((item) => item.name === 'workstation')!;
		seedMachineDiagnostics(api, machine.id, {
			generated_at: snapshotAt,
			metrics: {
				state: 'fresh',
				source: 'hub_database',
				observed_at: new Date(start - 1000).toISOString(),
				received_at: new Date(start - 500).toISOString(),
				observed_age_ms: 500,
				received_age_ms: 400,
				stale_after_ms: 5000,
				stale: false,
				invalidated: false,
				explanation: 'fixed'
			}
		});
	});
	const root = page.locator('[data-machine-diagnostics]');
	await expect(root.locator('[data-diagnostics-metrics]')).toHaveAttribute('data-metrics-state', 'fresh', { timeout: 15_000 });
	await expect(root).toContainText('свежие');
	expect(booted.api.diagnosticsCalls.length).toBe(1);
	await page.clock.fastForward(6000);
	await expect(root.locator('[data-diagnostics-metrics]')).toHaveAttribute('data-metrics-state', 'stale');
	await expect(root).toContainText('устарели');
	expect(booted.api.diagnosticsCalls.length).toBe(1);
});

test('ошибка обновления, новый разрыв и восстановление не выдают старый снимок за текущую связь', async ({ page }) => {
	let snapshotAt = '';
	let nextSnapshotAt = '';
	let recoveredSnapshotAt = '';
	const booted = await bootSecondary(page, '/machines', (api) => {
		const machine = [...api.machines.values()].find((item) => item.name === 'workstation')!;
		snapshotAt = new Date().toISOString();
		seedMachineDiagnostics(api, machine.id, {
			generated_at: snapshotAt,
			connection: {
				role: 'worker',
				availability: 'available',
				availability_source: 'hub_database',
				availability_at: snapshotAt,
				live_presence: 'present',
				live_source: 'hub_registry',
				observed_opens: 1,
				observed_closes: 0,
				coverage_lost: 0,
				open_episodes: 1,
				last_observed_disconnect_at: null,
				explanation: 'fixed'
			},
			metrics: {
				state: 'fresh',
				source: 'hub_database',
				observed_at: snapshotAt,
				received_at: snapshotAt,
				observed_age_ms: 100,
				received_age_ms: 50,
				stale_after_ms: 600_000,
				stale: false,
				invalidated: false,
				explanation: 'fixed'
			},
			heartbeat: { age_ms: 100, source: 'hub_registry', certainty: 'observed', explanation: 'fixed' }
		});
	});
	const root = page.locator('[data-machine-diagnostics]');
	const snapshot = root.locator('[data-diagnostics-snapshot]');
	await expect(root.locator('[data-diagnostics-connection-state]')).toHaveAttribute('data-live-state', 'present', { timeout: 15_000 });
	await expect(snapshot).toHaveAttribute('data-snapshot-at', snapshotAt);
	await expect(snapshot).toContainText('Снимок на');
	await expect(snapshot).toContainText('источник: сохранённые данные хаба');

	// Неудачное обновление оставляет старый снимок, но не называет его текущей связью.
	booted.api.diagnosticsFailure = 'fixture_private_marker_e2e';
	await root.getByRole('button', { name: 'Обновить' }).click();
	await expect(root).toContainText('Не удалось загрузить диагностику');
	await expect(root.locator('[data-diagnostics-connection-state]')).toHaveAttribute('data-live-state', 'unknown');
	await expect(snapshot).toHaveAttribute('data-snapshot-at', snapshotAt);
	expect((await root.innerText()).includes('fixture_private_marker_e2e')).toBe(false);

	// Новый разрыв в сторe машины перечитывает проекцию и показывает недействительные метрики.
	booted.api.diagnosticsFailure = null;
	const machine = [...booted.api.machines.values()].find((item) => item.name === 'workstation')!;
	const current = booted.api.diagnostics.get(machine.id)!;
	nextSnapshotAt = new Date(Date.now() + 1000).toISOString();
	booted.api.diagnostics.set(machine.id, {
		...current,
		generated_at: nextSnapshotAt,
		connection: { ...current.connection, live_presence: 'absent', open_episodes: 0, observed_closes: 1 },
		metrics: { ...current.metrics, state: 'invalidated', invalidated: true, stale: true },
		heartbeat: { ...current.heartbeat, age_ms: null, source: 'none', certainty: 'unknown' }
	});
	booted.hub.append('machines', {
		kind: 'machine_availability_changed',
		payload: { machine_id: machine.id, availability: 'available', metrics_invalidated: true }
	});
	booted.hub.flush();
	await expect(root.locator('[data-diagnostics-connection-state]')).toHaveAttribute('data-live-state', 'absent');
	await expect(root.locator('[data-diagnostics-metrics]')).toHaveAttribute('data-metrics-state', 'invalidated');
	await expect(snapshot).toHaveAttribute('data-snapshot-at', nextSnapshotAt);
	await expect(root).toContainText('недействительны');

	// Восстановление с новым замером снова даёт свежий снимок и живую связь.
	recoveredSnapshotAt = new Date(Date.now() + 2000).toISOString();
	const broken = booted.api.diagnostics.get(machine.id)!;
	booted.api.diagnostics.set(machine.id, {
		...broken,
		generated_at: recoveredSnapshotAt,
		connection: { ...broken.connection, live_presence: 'present', open_episodes: 1, observed_closes: 1 },
		metrics: {
			...broken.metrics,
			state: 'fresh',
			observed_at: recoveredSnapshotAt,
			received_at: recoveredSnapshotAt,
			observed_age_ms: 100,
			received_age_ms: 50,
			stale: false,
			invalidated: false
		},
		heartbeat: { age_ms: 50, source: 'hub_registry', certainty: 'observed', explanation: 'fixed' }
	});
	booted.hub.append('machines', {
		kind: 'machine_metrics',
		payload: {
			machine_id: machine.id,
			observed_at: recoveredSnapshotAt,
			received_at: recoveredSnapshotAt,
			machine_time_ms: 1,
			cpu_cores: 2,
			cpu_permille: 100,
			mem_total_bytes: 1000,
			mem_available_bytes: 500,
			load1_centi: 10,
			load5_centi: 10,
			load15_centi: 10,
			disks: [],
			executions: []
		}
	});
	booted.hub.flush();
	await expect(root.locator('[data-diagnostics-connection-state]')).toHaveAttribute('data-live-state', 'present');
	await expect(root.locator('[data-diagnostics-metrics]')).toHaveAttribute('data-metrics-state', 'fresh');
	await expect(snapshot).toHaveAttribute('data-snapshot-at', recoveredSnapshotAt);
	await expect(root).toContainText('свежие');
});
