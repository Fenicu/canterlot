import { describe, expect, it } from 'vitest';
import {
	ageLabel,
	capabilityText,
	certaintyLabel,
	checkReasonText,
	checkStatusLabel,
	checkTitle,
	eventTitle,
	inferenceLabel,
	journalStateLabel,
	liveAge,
	metricsLive,
	metricsStateLabel,
	sourceLabel
} from '#lib/screens/machines/diagnostics.js';

describe('machine diagnostics presentation', () => {
	it('translates closed codes and never echoes an unknown code', () => {
		expect(eventTitle('connected')).toBe('Воркер подключил диагностику');
		expect(eventTitle('journal_withheld')).toBe('Журнал удержан: нет согласованной возможности');
		expect(eventTitle('journal_refused')).toBe('Хаб отклонил запись журнала');
		expect(eventTitle('gap')).toBe('Пропуск наблюдений');
		expect(eventTitle('watch_observed')).toBe('Наблюдение сторожа машины');
		expect(eventTitle('connection_opened')).toBe('Источник диагностики зарегистрирован');
		expect(eventTitle('connection_closed', 'transport_error')).toBe('Соединение закрыто: транспортная ошибка');
		expect(eventTitle('connection_closed', 'connection_replaced')).toContain('не доказательство обрыва');
		expect(eventTitle('coverage_lost')).toContain('не обрыв');
		expect(eventTitle('fixture_private_marker_7d51c')).toBe('Неизвестное событие');
		expect(eventTitle('connection_closed', 'fixture_private_marker_7d51c')).toBe(
			'Соединение закрыто: причина неизвестна'
		);
		expect(certaintyLabel('observed')).toBe('наблюдение');
		expect(certaintyLabel('reported')).toBe('сообщение воркера');
		expect(certaintyLabel('unknown')).toBe('неизвестно');
		expect(certaintyLabel('inferred')).toBe('вывод');
		expect(certaintyLabel('fixture_marker')).toBe('неизвестно');
		expect(sourceLabel('worker_batch')).toBe('пакет воркера');
		expect(sourceLabel('hub_registry')).toBe('реестр хаба');
		expect(sourceLabel('hub_database')).toBe('база хаба');
		expect(sourceLabel('hub_diagnostics')).toBe('диагностика хаба');
		expect(sourceLabel('hub_watch')).toBe('сторож хаба');
		expect(sourceLabel('none')).toBe('нет данных');
		expect(sourceLabel('fixture_marker')).toBe('неизвестный источник');
		expect(inferenceLabel('observation_time_missing')).toBe('Время наблюдения отсутствует');
		expect(inferenceLabel('close_time_and_reason_unknown')).toBe(
			'Время и причина закрытия неизвестны'
		);
		expect(inferenceLabel('fixture_marker')).toBe('Неизвестное пояснение');
	});

	it('keeps unknown and zero ages explicit and advances ages with server time', () => {
		expect(ageLabel(null)).toBe('неизвестно');
		expect(ageLabel(undefined)).toBe('неизвестно');
		expect(ageLabel(0)).toBe('0 с');
		expect(ageLabel(120_000)).toBe('2 мин');
		const generated = '2026-01-01T00:00:00.000Z';
		const now = Date.parse(generated) + 3_000;
		expect(liveAge(5_000, generated, now)).toBe(8_000);
		expect(liveAge(0, generated, now)).toBe(3_000);
		expect(liveAge(null, generated, now)).toBeNull();
		expect(liveAge(5_000, generated, Date.parse(generated) - 10_000)).toBe(5_000);
		expect(liveAge(5_000, 'not-a-time', now)).toBe(5_000);
	});


	it('crosses the metrics threshold dynamically and honours newer invalidation', () => {
		const generated = '2026-01-01T00:00:00.000Z';
		const base = {
			state: 'fresh',
			source: 'hub_database',
			observed_at: '2025-12-31T23:59:59.000Z',
			received_at: '2026-01-01T00:00:00.000Z',
			observed_age_ms: 1000,
			received_age_ms: 500,
			stale: false,
			invalidated: false,
			explanation: 'fixed',
			stale_after_ms: 5000
		};
		const at = (offset: number) => Date.parse(generated) + offset;
		expect(
			metricsLive({ ...base, received_at: '2025-12-31T23:57:59.000Z', received_age_ms: 121_000 }, generated, at(100))
		).toMatchObject({ state: 'unknown_time', stale: true, observedAgeMs: null });
		expect(metricsLive(base, generated, at(3999))).toMatchObject({
			state: 'fresh',
			stale: false,
			observedAgeMs: 4999,
			receivedAgeMs: 4499
		});
		expect(metricsLive(base, generated, at(4000))).toMatchObject({
			state: 'stale',
			stale: true,
			observedAgeMs: 5000
		});
		expect(metricsLive(base, generated, at(100), true)).toMatchObject({
			state: 'invalidated',
			stale: true
		});
		expect(metricsLive({ ...base, invalidated: true }, generated, at(100))).toMatchObject({
			state: 'invalidated',
			stale: true
		});
		expect(
			metricsLive({ ...base, state: 'unknown_time', observed_at: null, observed_age_ms: null }, generated, at(100))
		).toMatchObject({ state: 'unknown_time', stale: true, observedAgeMs: null });
		expect(
			metricsLive({ ...base, state: 'missing', observed_at: null, observed_age_ms: null, received_at: null, received_age_ms: null }, generated, at(100))
		).toMatchObject({ state: 'missing', stale: true, receivedAgeMs: null });
		expect(liveAge(null, generated, at(100))).toBeNull();
	});

	it('explains empty capabilities, unknown evidence and configuration checks in Russian', () => {
		expect(
			capabilityText({ source: 'live_connection', items: [], explicit_empty: true })
		).toBe('Согласовано пусто: дополнительных возможностей нет');
		expect(capabilityText({ source: 'none', items: [], explicit_empty: false })).toBe(
			'Неизвестно: нет согласованных данных о возможностях'
		);
		expect(
			capabilityText({
				source: 'worker_report',
				items: ['diagnostic_batches_v1', 'pilot_v1'],
				explicit_empty: false
			})
		).toBe('diagnostic_batches_v1, pilot_v1');
		expect(journalStateLabel('sealed')).toContain('запечатан');
		expect(journalStateLabel('stopped')).toContain('остановлен');
		expect(journalStateLabel('fixture_marker')).toBe('Неизвестно');
		expect(metricsStateLabel('fresh')).toBe('свежие');
		expect(metricsStateLabel('stale')).toBe('устарели');
		expect(metricsStateLabel('unknown_time')).toContain('неизвестно');
		expect(metricsStateLabel('invalidated')).toContain('недействительны');
		expect(metricsStateLabel('missing')).toBe('нет данных');
		expect(metricsStateLabel('fixture_marker')).toBe('Неизвестно');
		expect(checkTitle('diagnostics')).toBe('Диагностика');
		expect(checkTitle('mcp_servers')).toBe('MCP-серверы');
		expect(checkTitle('mcp_config')).toBe('Настройка MCP');
		expect(checkTitle('fixture_marker')).toBe('Проверка конфигурации');
		expect(checkStatusLabel('applies')).toBe('применимо');
		expect(checkStatusLabel('does_not_apply')).toBe('не применимо');
		expect(checkStatusLabel('unknown')).toBe('неизвестно');
		expect(checkStatusLabel('fixture_marker')).toBe('неизвестно');
		expect(checkReasonText('unknown', 'capabilities_unknown')).toContain('Неизвестно');
		expect(checkReasonText('does_not_apply', 'owner_disabled')).toContain('Владелец');
		expect(checkReasonText('does_not_apply', 'capability_absent')).toContain('возможность');
		expect(checkReasonText('does_not_apply', 'missing')).toContain('не установлен');
		expect(checkReasonText('applies', 'capability_present')).toContain('применимо');
		expect(checkReasonText('does_not_apply', 'fixture_marker')).toBe(
			'Не применимо по сохранённым данным хаба'
		);
	});
});
