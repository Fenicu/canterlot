import { sampleAgeMs } from '#lib/stores/metrics-time.js';
import { http } from '#lib/api/http.js';
import { fmt } from '#lib/format/ru.js';

export interface DiagnosticsMachine {
	id: string;
	role: string;
}

export interface DiagnosticsVersions {
	hub: string;
	worker: {
		value: string | null;
		source: string;
		reported_at: string | null;
		explanation: string;
	};
	components: {
		id: string;
		status: string;
		installed_version: string | null;
		min_version: string | null;
		latest_version: string | null;
		sandbox_unavailable: boolean;
		source: string;
	}[];
	components_source: string;
}

export interface DiagnosticsCapabilities {
	source: string;
	reported_at: string | null;
	items: string[];
	explicit_empty: boolean;
	filtered: boolean;
	explanation: string;
}

export interface DiagnosticsConnection {
	role: string;
	availability: string;
	availability_source: string;
	availability_at: string | null;
	live_presence: string;
	live_source: string;
	observed_opens: number;
	observed_closes: number;
	coverage_lost: number;
	open_episodes: number;
	last_observed_disconnect_at: string | null;
	explanation: string;
}

export interface DiagnosticsJournal {
	state: string;
	committed_seq: number | null;
	lag?: number | null;
	updated_at: string | null;
	source: string;
	explanation: string;
}

export interface DiagnosticsJournals {
	cj: DiagnosticsJournal;
	sessions: { open: number; closed: number; discarded: number };
	stops: {
		journal: string;
		reason: string;
		seq: number | null;
		stopped_at: string;
		certainty: string;
		explanation: string;
	}[];
	stops_truncated: boolean;
}

export interface DiagnosticsMetrics {
	state: string;
	source: string;
	stale_after_ms: number;
	observed_at: string | null;
	received_at: string | null;
	observed_age_ms: number | null;
	received_age_ms: number | null;
	stale: boolean;
	invalidated: boolean;
	explanation: string;
}

export interface DiagnosticsHeartbeat {
	age_ms: number | null;
	source: string;
	certainty: string;
	explanation: string;
}

export interface DiagnosticsSync {
	source: string;
	window_days: number;
	sources: {
		current: boolean;
		last_seq: number;
		last_accepted: boolean;
		lost: number;
	}[];
	sources_truncated: boolean;
	lost_total: number;
	lost_current: number;
	gap_occurrences?: number;
	lag?: number | null;
	explanation: string;
}

export interface DiagnosticsExcerpt {
	code: string;
	occurrences: number;
	late_occurrences: number;
	last_received_at: string | null;
	explanation: string;
}

export interface DiagnosticsEvent {
	kind: string;
	code: string;
	reason: string | null;
	source: string;
	certainty: string;
	observed_at: string | null;
	observed_at_ms: number | null;
	received_at: string | null;
	delay_ms: number | null;
	occurrences: number | null;
	late: boolean;
	inference: string | null;
	explanation: string;
}

export interface DiagnosticsChronology {
	items: DiagnosticsEvent[];
	next_cursor: string | null;
	source: string;
}

export interface DiagnosticsCheck {
	check: string;
	status: string;
	reason: string;
	required: string[];
	missing: string[];
	source: string;
	explanation: string;
}

export interface DiagnosticsHarness {
	harness: string;
	status: string;
	reason: string;
	installed_version: string | null;
	min_version: string | null;
	latest_version: string | null;
	sandbox_unavailable: boolean;
	source: string;
	explanation: string;
}

export interface DiagnosticsConfiguration {
	source: string;
	generated_at: string;
	report: string;
	read_only: boolean;
	checks: DiagnosticsCheck[];
	harnesses: DiagnosticsHarness[];
}

export interface MachineDiagnosticsView {
	generated_at: string;
	machine: DiagnosticsMachine;
	versions: DiagnosticsVersions;
	capabilities: DiagnosticsCapabilities;
	connection: DiagnosticsConnection;
	journals: DiagnosticsJournals;
	metrics: DiagnosticsMetrics;
	heartbeat: DiagnosticsHeartbeat;
	sync: DiagnosticsSync;
	excerpts: DiagnosticsExcerpt[];
	chronology: DiagnosticsChronology;
	configuration: DiagnosticsConfiguration;
}

export function diagnosticsQuery(query: { limit?: number; cursor?: string | null } = {}): string {
	const params = new URLSearchParams();
	if (query.limit !== undefined) params.set('limit', String(query.limit));
	if (query.cursor) params.set('cursor', query.cursor);
	const text = params.toString();
	return text ? `?${text}` : '';
}

export async function loadMachineDiagnostics(
	machineId: string,
	query: { limit?: number; cursor?: string | null } = {},
	signal?: AbortSignal
): Promise<MachineDiagnosticsView> {
	const response = await http<MachineDiagnosticsView>(
		'GET',
		`/api/v1/machines/${encodeURIComponent(machineId)}/diagnostics${diagnosticsQuery(query)}`,
		undefined,
		{ signal }
	);
	return response.data;
}

const EVENT_TITLES: Record<string, string> = {
	connected: 'Воркер подключил диагностику',
	journal_withheld: 'Журнал удержан: нет согласованной возможности',
	journal_refused: 'Хаб отклонил запись журнала',
	gap: 'Пропуск наблюдений',
	watch_observed: 'Наблюдение сторожа машины',
	unknown_reason: 'Неизвестный код факта (скрыт)',
	connection_opened: 'Источник диагностики зарегистрирован',
	coverage_lost: 'Покрытие наблюдения потеряно: время и причина закрытия неизвестны, это не обрыв'
};

const CLOSE_TITLES: Record<string, string> = {
	transport_error: 'Соединение закрыто: транспортная ошибка',
	stream_end: 'Соединение закрыто: поток завершён',
	session_cancelled: 'Соединение закрыто при остановке хаба, это не сбой воркера',
	deadline_exceeded: 'Соединение закрыто по сроку',
	resource_exhausted: 'Соединение закрыто из-за исчерпания ресурса',
	credential_revoked: 'Соединение закрыто после отзыва доступа',
	invalid_argument: 'Соединение закрыто после некорректного кадра',
	failed_precondition: 'Соединение закрыто: предусловие не выполнено',
	permission_denied: 'Соединение закрыто после отказа в доступе',
	internal: 'Соединение закрыто из-за внутренней ошибки хаба',
	cancelled: 'Соединение отменено',
	unavailable: 'Соединение закрыто: поток недоступен',
	command_stored_timeout: 'Соединение закрыто: нет квитанции команды',
	connection_replaced: 'Соединение заменено новым, это не доказательство обрыва',
	unknown_reason: 'Соединение закрыто: причина неизвестна'
};

export function eventTitle(code: string, reason?: string | null): string {
	if (code === 'connection_closed') {
		return CLOSE_TITLES[reason ?? ''] ?? 'Соединение закрыто: причина неизвестна';
	}
	return EVENT_TITLES[code] ?? 'Неизвестное событие';
}

export function certaintyLabel(value: string): string {
	switch (value) {
		case 'observed':
			return 'наблюдение';
		case 'reported':
			return 'сообщение воркера';
		case 'inferred':
			return 'вывод';
		case 'unknown':
		default:
			return 'неизвестно';
	}
}

export function sourceLabel(value: string): string {
	switch (value) {
		case 'worker_batch':
			return 'пакет воркера';
		case 'hub_registry':
			return 'реестр хаба';
		case 'hub_database':
			return 'база хаба';
		case 'hub_diagnostics':
			return 'диагностика хаба';
		case 'hub_watch':
			return 'сторож хаба';
		case 'none':
			return 'нет данных';
		default:
			return 'неизвестный источник';
	}
}

export function inferenceLabel(value: string): string {
	switch (value) {
		case 'late_from_replaced_connection':
			return 'Поздний пакет от прежнего соединения';
		case 'observation_time_missing':
			return 'Время наблюдения отсутствует';
		case 'observation_time_unreliable':
			return 'Время наблюдения недостоверно';
		case 'received_after_observation':
			return 'Получено позже наблюдения';
		case 'replacement_not_proven_disconnect':
			return 'Замена соединения не доказывает обрыв';
		case 'close_time_and_reason_unknown':
			return 'Время и причина закрытия неизвестны';
		default:
			return 'Неизвестное пояснение';
	}
}

const CHECK_TITLES: Record<string, string> = {
	diagnostics: 'Диагностика',
	jobs_inplace: 'Команды на месте',
	resource_lease: 'Очередь тяжёлых задач',
	remote_work: 'Удалённая работа',
	mcp_servers: 'MCP-серверы',
	mcp_config: 'Настройка MCP',
	opencode_catalog: 'Каталог OpenCode',
	opencode_login: 'Вход OpenCode',
	watchdog: 'Сторож машины',
	cli_versions: 'Версии CLI',
	cli_missing: 'Недостающие CLI',
	slash_catalog: 'Команды и навыки CLI',
	schedule_precheck: 'Предпроверка расписаний',
	go_declarations: 'Объявления OpenCode Go',
	go_native_catalog: 'Каталог OpenCode Go',
	go_native_execution: 'Исполнение OpenCode Go',
	goals: 'Цели сессий',
	runners: 'Раннеры',
	session_tools: 'Инструменты сессий',
	instructions: 'Инструкции',
	alarms: 'Будильники',
	nudge: 'Автопинок',
	secret_requests: 'Запросы секретов',
	credential_expiry: 'Срок входа провайдеров',
	provider_credits: 'Остатки провайдеров'
};

export function checkTitle(check: string): string {
	return CHECK_TITLES[check] ?? 'Проверка конфигурации';
}

export function checkStatusLabel(status: string): string {
	switch (status) {
		case 'applies':
			return 'применимо';
		case 'does_not_apply':
			return 'не применимо';
		case 'unknown':
		default:
			return 'неизвестно';
	}
}

export function checkReasonText(status: string, reason: string): string {
	switch (reason) {
		case 'capabilities_unknown':
			return 'Неизвестно: нет данных о согласованных возможностях';
		case 'owner_disabled':
			return 'Владелец не включил удалённую работу на этой машине';
		case 'capability_present':
			return 'применимо: нужные возможности согласованы';
		case 'capability_absent':
			return 'Нужная возможность воркера не согласована';
		case 'missing':
			return 'Компонент не установлен по отчёту воркера';
		case 'installed':
			return 'Компонент установлен по отчёту воркера';
		default:
			if (status === 'unknown') return 'Неизвестно';
			if (status === 'applies') return 'применимо';
			return 'Не применимо по сохранённым данным хаба';
	}
}

export function capabilityText(capabilities: Pick<DiagnosticsCapabilities, 'source' | 'items' | 'explicit_empty'>): string {
	if (capabilities.source === 'none') return 'Неизвестно: нет согласованных данных о возможностях';
	if (capabilities.items.length === 0) {
		return capabilities.explicit_empty
			? 'Согласовано пусто: дополнительных возможностей нет'
			: 'Неизвестно: нет согласованных данных о возможностях';
	}
	return capabilities.items.join(', ');
}

export function journalStateLabel(state: string): string {
	switch (state) {
		case 'open':
			return 'открыт';
		case 'closed':
			return 'закрыт';
		case 'discarded':
			return 'отброшен';
		case 'stopped':
			return 'остановлен';
		case 'sealed':
			return 'запечатан';
		default:
			return 'Неизвестно';
	}
}

export function metricsStateLabel(state: string): string {
	switch (state) {
		case 'fresh':
			return 'свежие';
		case 'stale':
			return 'устарели';
		case 'unknown_time':
			return 'неизвестно: время замера не определено';
		case 'invalidated':
			return 'недействительны для текущего сеанса';
		case 'missing':
			return 'нет данных';
		default:
			return 'Неизвестно';
	}
}

export function componentStatusLabel(status: string): string {
	switch (status) {
		case 'installed':
			return 'установлен';
		case 'missing':
			return 'не установлен';
		default:
			return 'неизвестно';
	}
}

export function availabilityLabel(value: string): string {
	switch (value) {
		case 'available':
		case 'online':
			return 'В сети';
		case 'degraded':
			return 'Связь нестабильна';
		case 'unavailable':
		case 'offline':
			return 'Не в сети';
		default:
			return 'Неизвестно';
	}
}

export function livePresenceLabel(value: string): string {
	switch (value) {
		case 'present':
			return 'на связи';
		case 'absent':
			return 'нет связи';
		default:
			return 'неизвестно';
	}
}

export interface MetricsLiveState {
	state: string;
	stale: boolean;
	observedAgeMs: number | null;
	receivedAgeMs: number | null;
}

/** Живое состояние метрик на открытом экране: порог с сервера и новые события карточки. */
export function metricsLive(
	metrics: Pick<
		DiagnosticsMetrics,
		'state' | 'observed_at' | 'received_at' | 'observed_age_ms' | 'received_age_ms' | 'invalidated' | 'stale' | 'stale_after_ms'
	>,
	generatedAt: string,
	now: number,
	storeInvalidated = false
): MetricsLiveState {
	const observedAgeMs = sampleAgeMs(metrics, Date.parse(generatedAt)) === null
		? null
		: liveAge(metrics.observed_age_ms, generatedAt, now);
	const receivedAgeMs = liveAge(metrics.received_age_ms, generatedAt, now);
	let state = metrics.state;
	if (metrics.invalidated || (storeInvalidated && observedAgeMs !== null)) {
		state = 'invalidated';
	} else if (metrics.state === 'missing') {
		state = 'missing';
	} else if (metrics.observed_at === null || metrics.observed_age_ms === null || observedAgeMs === null) {
		state = 'unknown_time';
	} else {
		const threshold = Number.isFinite(metrics.stale_after_ms) ? Math.max(0, metrics.stale_after_ms) : 90_000;
		state = observedAgeMs >= threshold ? 'stale' : 'fresh';
	}
	return { state, stale: state !== 'fresh', observedAgeMs, receivedAgeMs };
}

export function ageLabel(ms: number | null | undefined): string {
	if (ms === null || ms === undefined) return 'неизвестно';
	const value = Math.max(0, ms);
	if (value < 60_000) return `${Math.floor(value / 1000)} с`;
	return fmt.durationCoarse(value);
}

export function liveAge(base: number | null | undefined, generatedAt: string, now: number): number | null {
	if (base === null || base === undefined || !Number.isFinite(base)) return null;
	const generated = Date.parse(generatedAt);
	if (!Number.isFinite(generated)) return base;
	return base + Math.max(0, now - generated);
}
