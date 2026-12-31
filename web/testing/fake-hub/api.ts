import { utf8Length, utf8Slice, type BlockPage } from '../../src/lib/stores/blocks';
import type { RoutineReport } from '../../src/lib/routines/reports';
import type { AlarmView, HistoryBlock, HistoryInput, HistoryItem, HistoryPage, LanePage, SnapshotData } from '../../src/lib/stores/chat.svelte';
import type { DelegationNode } from '../../src/lib/stores/delegation';
import type { Counts, ListRow, ListSnapshot } from '../../src/lib/stores/list.svelte';
import type { ProviderLimits } from '../../src/lib/stores/limits';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, NOTE_DAY_RANGE, type LimitDisplay, type Subscription } from '../../src/lib/limits/registry';
import type { MachineRecord } from '../../src/lib/stores/machines.svelte';
import type { MachineDiagnosticsView } from '../../src/lib/screens/machines/diagnostics.js';
import type { RunInfo } from '../../src/lib/stores/run';
import type { TodoList } from '../../src/lib/stores/todos.svelte';
import type { PlanTask, PlanTaskDetail } from '../../src/lib/stores/plan.svelte';
import type { RangeResult } from '../../src/lib/sync/scope';
import type { HubEvent } from '../../src/lib/sync/wire';
import type { DraftRecord } from '../../src/lib/drafts/sync';
import type { SecretRequestAnswer, SecretRequestView } from '../../src/lib/requests/secretRequest';
import type { FakeHub } from './hub';
import type { BlobRequest } from './range';
import type { components } from '../../src/lib/api/generated/openapi.js';
import { sessionJobs } from './jobs';
import { parseCron } from '../../src/lib/screens/settings/schedules.js';
import {
	FakeLimitSources,
	limitSourceKeyId,
	type FakeLimitSourceWait
} from './limit-sources';
import { FakeGoAccounts } from './go-accounts';
import { emptyMaintenanceStatus, type FakeMaintenanceStatus } from './maintenance';

type PresetSummary = components['schemas']['PresetSummary'];
type MessageSnippet = components['schemas']['MessageSnippet'];
type QueueSnapshot = components['schemas']['SnapshotQueueView'];
export type NudgeRuleView = components['schemas']['NudgeRuleView'];
export type NudgeEventView = components['schemas']['NudgeEventView'];
type QueueItemView = components['schemas']['QueueItemView'];
type SearchBody = components['schemas']['SearchBody'];
type SearchHit = components['schemas']['Hit'];
type SearchPage = components['schemas']['SearchPage'];
type SearchSegment = components['schemas']['SnippetSegment'];
type BookmarkView = components['schemas']['BookmarkView'];
type BookmarkPage = components['schemas']['BookmarkPage'];
type ImagesPage = components['schemas']['ImagesPage'];
type ImageItem = components['schemas']['ImageItem'];
type GoalView = components['schemas']['GoalView'];
type Schedule = components['schemas']['Schedule'];
type ScheduleRun = components['schemas']['ScheduleRun'];
type NewSchedule = components['schemas']['NewSchedule'];
type PatchSchedule = components['schemas']['PatchSchedule'];
type MemoryEntryView = components['schemas']['MemoryEntryView'];
type MemoryUsageView = components['schemas']['MemoryUsageView'];
type MemoryRevisionView = components['schemas']['MemoryRevisionView'];
type InlineSuggestionView = components['schemas']['InlineSuggestionView'];
type InlineSuggestionInserted = components['schemas']['InlineSuggestionInserted'];
type InsertSuggestion = components['schemas']['InsertSuggestion'];

/** Отказ памяти в форме ответа хаба: статус, код и детали. */
export class FakeMemoryError extends Error {
	constructor(readonly status: number, readonly code: string, message: string, readonly details?: Record<string, unknown>) {
		super(message);
		this.name = 'FakeMemoryError';
	}
}

/** Запись ленты обновлений CLI и моделей, как её отдаёт `GET /api/v1/updates`. */
export interface FakeUpdate {
	id: string;
	kind: string;
	machine: string;
	harness: string;
	created_at: string;
	payload: Record<string, unknown>;
	update_command?: string | null;
}

/** Отказ фиктивного хаба по ревизии: несёт актуальный черновик для ответа 409. */
export class FakeDraftConflict extends Error {
	readonly record: DraftRecord;

	constructor(record: DraftRecord) {
		super('draft_revision_conflict');
		this.name = 'FakeDraftConflict';
		this.record = record;
	}
}

/** Отказ подстановки подсказки в закрытой форме хаба: статус и код без текста и черновика. */
export class FakeInlineSuggestionError extends Error {
	constructor(readonly status: number, readonly code: string) {
		super(code);
		this.name = 'FakeInlineSuggestionError';
	}
}

/** Отказ правки расписания по устаревшей ревизии: несёт актуальную версию для ответа 409. */
export class FakeScheduleConflict extends Error {
	constructor(readonly current: number) {
		super('schedule_revision_conflict');
		this.name = 'FakeScheduleConflict';
	}
}

/** Отказ действия резерва в форме ответа хаба. */
export class FakeReserveError extends Error {
	constructor(
		readonly status: number,
		readonly code: string,
		message: string
	) {
		super(message);
		this.name = 'FakeReserveError';
	}
}

/** Отказ настроек показа лимитов в форме ответа хаба: статус, код и необязательное поле. */
export class FakeLimitDisplayError extends Error {
	constructor(
		readonly status: number,
		readonly code: string,
		message: string,
		readonly details?: Record<string, unknown>
	) {
		super(message);
		this.name = 'FakeLimitDisplayError';
	}
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** У тела ровно эти поля: хаб отвергает и лишнее, и недостающее. */
function exactKeys(value: Record<string, unknown>, keys: readonly string[]): boolean {
	const actual = Object.keys(value);
	return actual.length === keys.length && keys.every((key) => actual.includes(key));
}

function isStringList(value: unknown): value is string[] {
	return Array.isArray(value) && value.every((item) => typeof item === 'string');
}

/** `days` в хабе — u8: дробное, отрицательное или больше 255 не разбирается. */
function isByte(value: unknown): value is number {
	return typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= 255;
}

const SEARCH_CAP = 200;
const SEARCH_WINDOW = 90;

function escapeRegExp(text: string): string {
	return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/**
 * Простое соответствие вместо полнотекстового поиска хаба: слово запроса совпадает
 * с началом слова текста («отчёт» находит «отчёта»), середина слова и пути не совпадают.
 */
function searchTerms(q: string): { include: RegExp[]; exclude: RegExp[] } {
	const include: RegExp[] = [];
	const exclude: RegExp[] = [];
	for (const raw of q.toLowerCase().match(/"[^"]+"|\S+/g) ?? []) {
		const negative = raw.startsWith('-') && raw.length > 1;
		const word = (negative ? raw.slice(1) : raw).replace(/^"|"$/g, '');
		if (!word || word === 'or') continue;
		const pattern = new RegExp(`(^|[^\\p{L}\\p{N}])(${escapeRegExp(word)})`, 'giu');
		(negative ? exclude : include).push(pattern);
	}
	return { include, exclude };
}

function hitRanges(text: string, terms: RegExp[]): [number, number][] {
	const ranges: [number, number][] = [];
	for (const term of terms) {
		term.lastIndex = 0;
		for (const match of text.matchAll(term)) {
			const start = (match.index ?? 0) + (match[1]?.length ?? 0);
			let end = start + (match[2]?.length ?? 0);
			while (end < text.length && /[\p{L}\p{N}]/u.test(text[end]!)) end++;
			ranges.push([start, end]);
		}
	}
	return ranges.sort((a, b) => a[0] - b[0]);
}

function snippetOf(text: string, terms: RegExp[]): SearchSegment[] {
	const ranges = hitRanges(text, terms);
	const first = ranges[0]?.[0] ?? 0;
	const from = Math.max(0, first - Math.floor(SEARCH_WINDOW / 3));
	const to = Math.min(text.length, from + SEARCH_WINDOW);
	const segments: SearchSegment[] = [];
	let at = from;
	if (from > 0) segments.push({ text: '… ', hit: false });
	for (const [start, end] of ranges) {
		if (start < at || start >= to) continue;
		if (start > at) segments.push({ text: text.slice(at, start), hit: false });
		segments.push({ text: text.slice(start, Math.min(end, to)), hit: true });
		at = Math.min(end, to);
	}
	if (at < to) segments.push({ text: text.slice(at, to), hit: false });
	if (to < text.length) segments.push({ text: ' …', hit: false });
	return segments;
}

export const NUDGE_BUILTIN_TEXT =
	'[canterlot] Automatic reminder from canterlot, not the owner: you ended your turn without a final status. If the task is finished, give your report and end it with the line {markers}. If you are blocked, explain why and end with STATUS: BLOCKED. Otherwise continue from where you stopped. Do not end your turn while anything is still running or uncommitted.\nObserved: {signals}.';

const WAITING = new Set(['queued', 'dispatched', 'on_machine']);

/** У хаба ввод без места в ленте лежит в очереди снимка, а не в истории. */
type FakeRewindRow = components['schemas']['RewindView'] & { kind: 'rewind' };

/** Откат, скрывший запись ленты. */
function rewoundBy(item: HistoryItem): string | undefined {
	return (item as { rewound_by?: string }).rewound_by;
}

/** История до разреза без откаченного: подписи как у хаба. */
function rewindExcerpt(history: HistoryItem[], before: string): string {
	return history
		.filter((item) => !rewoundBy(item) && cmp(seqOf(item), before) < 0)
		.sort((a, b) => cmp(seqOf(a), seqOf(b)))
		.flatMap((item) => {
			if (item.kind === 'input') {
				const words = item.content.flatMap((block) => (block.type === 'text' ? [block.text ?? ''] : [])).join('\n');
				return item.origin || !item.feed_seq ? [] : [`**Владелец:**\n${words}`];
			}
			return item.kind === 'block' && item.block_kind === 'text' ? [`**Агент:**\n${item.content}`] : [];
		})
		.join('\n\n');
}

function waiting(item: HistoryItem): boolean {
	return item.kind === 'input' && WAITING.has(item.state);
}

const PAGE = 256 * 1024;

export interface CanonicalBlock {
	text: string;
	rev: number;
	state: string;
}

export interface FakePresetOrigin {
	by: string;
	conversation_id: string | null;
	conversation_title: string | null;
	at: string | null;
}

export interface FakePreset {
	id: string;
	kind: 'clean' | 'owner' | 'custom' | 'nudge';
	purpose: 'instructions' | 'nudge';
	title: string;
	description: string;
	revision: number | null;
	text_bytes: number | null;
	text: string | null;
	created: FakePresetOrigin;
	last_edit: FakePresetOrigin | null;
	used_by: number;
}

export class FakeHubApi {
	readonly blocks = new Map<string, CanonicalBlock>();
	readonly histories = new Map<string, HistoryItem[]>();
	readonly details = new Map<string, Record<string, unknown>>();
	readonly list = new Map<string, ListRow>();
	readonly delegations = new Map<string, DelegationNode[]>();
	readonly runs = new Map<string, RunInfo>();
	readonly usage = new Map<string, components['schemas']['SessionUsageView']>();
	readonly machines = new Map<string, MachineRecord>();
	/** Диагностика машин: явно засеянные ответы хаба; иначе собирается безопасная заглушка. */
	readonly diagnostics = new Map<string, MachineDiagnosticsView>();
	/** Если задано, GET диагностики отвечает отказом с этим кодом (сырой текст не проверяется UI). */
	diagnosticsFailure: string | null = null;
	readonly diagnosticsCalls: { machine: string; limit: number; cursor: string | null }[] = [];
	/** Последнее состояние входа OpenCode на машину: как `LoginView` из хаба. */
	readonly logins = new Map<string, components['schemas']['LoginView']>();
	/** Запросы входа: метод и переключатель продолжения, как их прислал экран. */
	readonly loginCalls: { machine: string; method: string; resume: boolean | null }[] = [];
	/** Живой воркер умеет вход из приложения; тест старого воркера выключает это. */
	loginSupported = true;
	loginUnavailableReason: string | null = null;
	/** Ожидающие машины для экрана «Добавить машину»; по умолчанию пусто. */
	pendingMachines: components['schemas']['PendingMachineView'][] = [];
	/** Задачи на месте (`job_run`) по id: строка, как её отдаёт хаб, без вывода. */
	readonly jobs = new Map<string, components['schemas']['JobView']>();
	/** Вывод задач: журнал целиком; хвост хаба — его последние байты. */
	readonly jobLogs = new Map<string, string>();
	/** Задачи, чей полный журнал убран по сроку хранения: остался хвост. */
	readonly jobLogsExpired = new Set<string>();
	/** Облачные окна: живые и законченные, как их отдаёт `GET /cloud/windows`. */
	readonly cloudWindows = new Map<string, components['schemas']['CloudWindowView']>();
	/** Открытые карточки облачных окон: снимок списка отдаёт их оболочке. */
	readonly cloudCards = new Map<string, components['schemas']['RequestView']>();
	/** Бюджет облака: настройки владельца и профили. */
	cloudBudget: components['schemas']['BudgetView'] = {
		month: new Date().toISOString().slice(0, 7),
		monthly_budget_kopecks: 300_000,
		spent_kopecks: 113_800,
		remaining_kopecks: 186_200,
		auto_mode: false,
		revision: 3,
		provider_block_code: null,
		provider_block_at: null,
		configured: true,
		profiles: [
			{ cores: 32, memory_gb: 64, disk_gb: 80, compute_kopecks_per_hour: 1646, disk_kopecks_per_hour: 160 },
			{ cores: 16, memory_gb: 32, disk_gb: 80, compute_kopecks_per_hour: 837, disk_kopecks_per_hour: 160 }
		]
	};
	/** Запросы формы запуска, правки бюджета, снятия блока и удаления окон: их сверяют разовые проверки. */
	readonly cloudProposalCalls: { hours: number; reason: string; key: string }[] = [];
	readonly cloudDeleteCalls: { id: string; key: string }[] = [];
	readonly cloudBudgetPuts: { body: components['schemas']['Update']; key: string }[] = [];
	readonly cloudBlockClears: string[] = [];
	/** Отмены владельца: задача и ключ идемпотентности. */
	readonly jobCancelCalls: { id: string; key: string }[] = [];
	/** Запросы журнала: позиция и предел, как их прислал экран. */
	readonly jobLogCalls: { id: string; offset: string | null; limit: string | null }[] = [];
	/** Лента обновлений и моделей, которую раздаёт фиктивный хаб. */
	updates: FakeUpdate[] = [];
	readonly updatesCalls: { limit?: number; cursor?: string | null; machine?: string | null; kind?: string | null }[] = [];
	/** Владельческая проекция обслуживания: активный охват и свои задачи в очереди. */
	maintenance: FakeMaintenanceStatus = emptyMaintenanceStatus();
	/** Сбой маршрута обслуживания для проверки старого хаба или обрыва связи. */
	maintenanceFailure: 'missing' | 'network' | null = null;
	/** Выпуск canterlot и состояние обновлялки, как их отдаёт `GET /api/v1/hub-release`. */
	hubRelease: components['schemas']['UpdatesView'] = {
		current: '1.0.0',
		check: 'off',
		latest: null,
		checked_at: null,
		check_error: null,
		running_sessions: 0,
		updater: { available: false, reason: 'not_enabled', run: null }
	};
	readonly hubReleaseApplyCalls: { version: string; key: string }[] = [];
	hubReleaseCheckCalls = 0;
	directories = ['/home/owner', '/home/owner/projects', '/srv/canterlot', '/srv/canterlot/web', '/srv/canterlot/.git', '/srv/notes'];
	readonly historyCalls: { machine: string; workdir: string }[] = [];
	claudeHistoryItems: components['schemas']['ClaudeHistoryView'][] = [
		{ id: '01a1a7af-6e9b-7517-8b6e-92d714b66fc3', modified_at_ms: Date.UTC(2026, 10, 4, 18, 30), size: 184_320, preview: 'Почини удалённую сессию: нужен список её истории' },
		{ id: '01a1b001-0000-7000-8000-000000000002', modified_at_ms: Date.UTC(2026, 10, 1, 9, 5), size: 2048, preview: 'Короткая беседа' }
	];
	readonly reads: { id: string; seq: string }[] = [];
	readonly decisions = new Map<string, { winnerId: string; decision: unknown; key: string }>();
	/** Секретные запросы по разговорам: список отдаёт все состояния, новые первыми. */
	readonly secretRequestRows = new Map<string, Map<string, SecretRequestView>>();
	/** Тела ответов на секрет в порядке прихода: значение проверяют тесты хранилища. */
	readonly secretRequestAnswerBodies: SecretRequestAnswer[] = [];
	readonly secretRequestRevokes: string[] = [];
	/** Следующий ответ на секрет отказывает, как машина не на связи. */
	secretMachineOffline = false;
	/** Следующий ответ на секрет отказывает по лимиту. */
	secretAnswerLimit = false;
	readonly deleted = new Set<string>();
	readonly drafts = new Map<string, DraftRecord>();
	/** Забор пустого поля как `conversations.composer_draft_empty_revision`: живёт и без строки черновика. */
	readonly emptyFences = new Map<string, number>();
	/** Проверенные проекции подсказки по ключу «разговор:блок». */
	readonly inlineSuggestions = new Map<string, InlineSuggestionView>();
	readonly inlineSuggestionReads: { conversation: string; block: string; revision: number }[] = [];
	readonly inlineInsertCalls: { body: InsertSuggestion; key: string }[] = [];
	readonly inlineInsertReplies = new Map<string, InlineSuggestionInserted>();
	readonly attachments = new Map<string, { size: number; offset: number; key: string; name: string; mime: string; conversation_id: string }>();
	/** Готовые вложения с содержимым: `GET /attachments/{id}/content` отдаёт их с диапазонами. */
	readonly blobs = new Map<string, { bytes: Uint8Array; mime: string }>();
	/** Журнал запросов содержимого вложений: диапазон и код ответа. */
	readonly blobRequests: BlobRequest[] = [];
	draftRevision = 0;
	groups: ListSnapshot['groups'] = [];
	counts: Counts = { all: 0, pinned: 0, archived: 0, trashed: 0, groups: [] };
	limits: ProviderLimits[] = [];
	/** Реестр подписок и настройка показа лимитов на главном. */
	subscriptions: Subscription[] = structuredClone(BUILTIN_SUBSCRIPTIONS);
	limitDisplay: LimitDisplay = structuredClone(DEFAULT_DISPLAY);
	truncated = false;
	presets = new Map<string, FakePreset>();
	readonly nudgeRules = new Map<string, NudgeRuleView>();
	readonly nudgeEvents = new Map<string, NudgeEventView[]>();
	/** Задачи планов оркестраторов: снимок списка отдаёт их целиком. */
	readonly planTasks = new Map<string, PlanTask>();
	/** Посчитанное хабом при чтении: коммиты, файлы и отчёт исполнителя по задаче. */
	readonly planDetails = new Map<string, Pick<PlanTaskDetail, 'commits' | 'commits_truncated' | 'files_changed' | 'report_block_id' | 'report_seq'>>();
	/** Тела запросов `POST /api/v1/search` в порядке прихода. */
	readonly searchCalls: SearchBody[] = [];
	/** Следующие ответы поиска отказом: статус и код, как у хаба. */
	searchFailure: { status: number; code: string; message: string } | null = null;
	/** Закладки по ключу «вид:цель»: одна цель — одна запись на разговор. */
	readonly bookmarks = new Map<string, BookmarkView>();
	/** Запросы закладок в порядке прихода: тесты сверяют метод и цель. */
	readonly bookmarkCalls: { method: 'PUT' | 'DELETE'; conversation: string; kind: 'input' | 'block'; target: string }[] = [];
	/** Страницы общего избранного: курсор и размер, как их прислал клиент. */
	readonly bookmarkPages: { limit?: number; cursor?: string }[] = [];
	/** Следующий PUT закладки отказом. */
	bookmarkFailure: { status: number; code: string; message: string } | null = null;
	/** Запросы `GET /api/v1/plan`: какой оркестратор просили. */
	readonly planReads: string[] = [];
	/** Очередь запусков разговора: ожидающие и недавно завершённые элементы. */
	readonly spawnQueue = new Map<string, QueueItemView[]>();
	ownerOverview = {
		files: [
			{ kind: 'claude_user', harness: 'claude', path: '/home/owner/.claude/CLAUDE.md', present: true, size: 24, mtime: '2026-10-28T12:00:00.000Z', reason: '' },
			{ kind: 'claude_home', harness: 'claude', path: '/home/owner/CLAUDE.md', present: false, size: 0, mtime: null, reason: 'symlink' },
			{ kind: 'codex_global', harness: 'codex', path: '/home/owner/.codex/AGENTS.md', present: true, size: 18, mtime: '2026-10-28T12:00:00.000Z', reason: '' },
			{ kind: 'codex_override', harness: 'codex', path: '/home/owner/.codex/AGENTS.override.md', present: false, size: 0, mtime: null, reason: '' },
			{ kind: 'opencode_global', harness: 'opencode', path: '/home/owner/.config/opencode/AGENTS.md', present: true, size: 20, mtime: '2026-10-28T12:00:00.000Z', reason: '' }
		],
		memory_projects: [{ id: 'proj1', files: 2, has_index: true }]
	};
	ownerFiles = new Map<string, { kind: string; harness: string; path: string; present: boolean; size: number; mtime: string | null; truncated: boolean; content: string; files: { name: string; size: number; mtime: string | null }[] }>([
		['claude_user', { kind: 'claude_user', harness: 'claude', path: '/home/owner/.claude/CLAUDE.md', present: true, size: 24, mtime: '2026-10-28T12:00:00.000Z', truncated: false, content: '# Пользователь\n\nСтиль: кратко.', files: [] }],
		['codex_global', { kind: 'codex_global', harness: 'codex', path: '/home/owner/.codex/AGENTS.md', present: true, size: 18, mtime: '2026-10-28T12:00:00.000Z', truncated: false, content: '# Codex\n\nТесты перед коммитом.', files: [] }],
		['opencode_global', { kind: 'opencode_global', harness: 'opencode', path: '/home/owner/.config/opencode/AGENTS.md', present: true, size: 20, mtime: '2026-10-28T12:00:00.000Z', truncated: false, content: '# OpenCode\n\nПроверяй сборку.', files: [] }],
		['memory_index:proj1', { kind: 'memory_index', harness: 'claude', path: '/home/owner/.claude/projects/proj1/memory/MEMORY.md', present: true, size: 16, mtime: '2026-10-28T12:00:00.000Z', truncated: false, content: '- тема в a.md', files: [{ name: 'MEMORY.md', size: 16, mtime: '2026-10-28T12:00:00.000Z' }, { name: 'a.md', size: 5, mtime: '2026-10-28T12:00:00.000Z' }] }],
		['memory_file:proj1:a.md', { kind: 'memory_file', harness: 'claude', path: '/home/owner/.claude/projects/proj1/memory/a.md', present: true, size: 5, mtime: '2026-10-28T12:00:00.000Z', truncated: false, content: '# Тема', files: [] }]
	]);
	/** `null`: встроенный список по умолчанию, как у хаба. */
	spawnWhitelist: { harness: string; model: string }[] | null = null;
	/** `null`: встроенная политика по умолчанию, как у хаба. */
	routingPolicy: unknown | null = null;
	routingPolicyRevision = 0;
	readonly builtinRoutingPolicy = {
		task_types: {
			bugfix: {
				title: 'Исправление по ясному брифу',
				candidates: [
					{ harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', effort: 'high', nudge: { max_nudges: 2 }, watchdog_minutes: 90, exclude_workdirs: [] },
					{ harness: 'claude_code', model: 'opus[1m]', effort: 'high', nudge: false, exclude_workdirs: [] }
				],
				isolated: true,
				expected_minutes: 90
			},
			review: {
				title: 'Взгляд со стороны',
				candidates: [{ harness: 'codex', model: 'gpt-6.1-sol', effort: 'high', nudge: false, exclude_workdirs: [] }],
				isolated: false
			}
		},
		providers: { claude: { max_weekly_percent: 90 }, codex: { max_weekly_percent: 80 }, opencode: { max_weekly_percent: 95 } },
		unlimited_models: ['opencode-go/beam-free'],
		max_parallel: { 'codex/gpt-6.1-sol': 1 },
		unknown_limits: 'allow'
	};
	readonly spawnWhitelistKeys: string[] = [];
	/** `null`: пороги лимитов по умолчанию, как у хаба. */
	limitSettings: components['schemas']['LimitSettings'] | null = null;
	/** Чем «поставлен» хаб: поле `deployment` ответа `/api/v1/config`. */
	deployment: components['schemas']['DeploymentKind'] = 'manual';
	promptSuggestionsEnabled = true;
	claudeAutoMemory: 'on' | 'off' = 'on';
	/** Общая память владельца: записи обоих доменов, домен хранится в самой записи, как у хаба. */
	readonly memoryEntries = new Map<string, MemoryEntryView>();
	readonly memoryRevisionLog = new Map<string, MemoryRevisionView[]>();
	/** Обращения экрана к памяти по порядку: так тест видит, что домены не смешиваются. */
	readonly memoryCalls: { method: string; domain: string | null; id: string | null }[] = [];
	/** Query-параметры запросов списка: фильтры проекта и вида доходят до хаба. */
	readonly memoryQueries: Record<string, string>[] = [];
	hibernateIdleMinutes: number | null = 60;
	readonly promptSuggestions = new Map<string, components['schemas']['PromptSuggestionView']>();
	readonly limitSettingsKeys: string[] = [];
	/** Вызовы резерва в порядке прихода: вид, разговор, ключ и показанное доказательство. */
	readonly reserveCalls: { kind: 'get' | 'prepare' | 'spend'; conversation: string; key?: string; proof?: components['schemas']['ReserveHoldProof'] }[] = [];
	readonly reservePrepareKeys = new Map<string, components['schemas']['ReserveHoldView']>();
	readonly reserveSpendKeys = new Map<string, { proofKey: string; outcome: components['schemas']['SpendOutcome'] }>();
	readonly reserveEpisodes = new Map<string, string>();
	readonly reserveDeferredEmits = new Set<string>();
	/** Первый ответ на трату резерва теряется после применения: повтор тем же ключом возвращает исход. */
	reserveDropSpendResponseOnce = false;
	/** Сколько раз действие резерва реально применилось: повтор ключа не увеличивает счётчик. */
	reserveSpendApplied = 0;
	/** Источники лимитов: типизированный снимок, предпросмотр, сохранение и ожидающие ходы. */
	readonly limitSources: FakeLimitSources;
	/** Именованные подписки Go: обзор, права, стоимость хода и перевод пары. */
	readonly goAccounts = new FakeGoAccounts();
	readonly limitSourceWaits = new Map<string, FakeLimitSourceWait>();
	readonly limitSourcesGates: Record<'get' | 'preview' | 'put', Promise<void>[]> = { get: [], preview: [], put: [] };
	limitSourcesSaveApplied = 0;
	/** Первый ответ на сохранение привязки теряется после применения: повтор тем же ключом возвращает сохранённый вид. */
	limitSourcesDropPutResponseOnce = false;
	readonly machineManagementCalls: { machine: string; action: string; key: string; body: Record<string, unknown> }[] = [];
	machineManagementFailure: 'machine_busy' | 'version_conflict' | 'reauth_required' | null = null;
	/** Запросы выключателя удалённой работы: машина, значение и ключ идемпотентности. */
	readonly remoteWorkCalls: { machine: string; accepts: boolean; key: string }[] = [];
	/** Код отказа выключателя; `null` — запрос проходит. */
	remoteWorkFailStatus: number | null = null;
	/** Расписания владельца и история их запусков. */
	readonly schedules = new Map<string, Schedule>();
	readonly scheduleRuns = new Map<string, ScheduleRun[]>();
	/** Карточки рутин по разговорам: открытые, как их отдаёт снимок. */
	readonly routineReports = new Map<string, Map<string, RoutineReport>>();
	/** Закрытия карточек владельцем: разговор, карточка. */
	readonly routineDismissals: { conversation: string; report: string }[] = [];
	/** Ответ хаба на создание расписания: `details.field = target` вместе с текстом, как при отказе цели. */
	scheduleTargetError: string | null = null;
	/** Пояс владельца из настроек пушей: умолчание редактора расписаний. */
	scheduleOwnerTimezone = 'Europe/Moscow';
	readonly scheduleKeys: string[] = [];
	readonly scheduleRunKeys = new Map<string, ScheduleRun>();
	readonly defaultLimitSettings: components['schemas']['LimitSettings'] = {
		warn_remaining_pct: 20,
		danger_remaining_pct: 5,
		reserve_remaining_pct: 5
	};
	/** Вызовы приёма результата: ключ идемпотентности и `force`, как их прислал клиент. */
	readonly acceptCalls: { id: string; force: boolean; key: string }[] = [];
	/** Рабочая копия с правками: приём без `force` оставляет её и переводит в `dirty`. */
	acceptFindsDirtyCopy = false;
	readonly defaultSpawnWhitelist = [
		{ harness: 'claude', model: 'opus' },
		{ harness: 'claude', model: 'default' }
	];
	deletedPresets = new Map<string, FakePreset>();
	readonly messageSnippets = new Map<string, MessageSnippet>();
	decisionAutoProgress: boolean | 'transmitting' | 'saved' = true;
	#seq = 0;

	constructor(readonly hub: FakeHub) {
		this.limitSources = new FakeLimitSources({
			waitsFor: (id) => [...this.limitSourceWaits.values()].filter((wait) => wait.keyId === id),
			onApplied: (id) => this.applyLimitSourceWait(id)
		});
		this.hub.setSnapshot('conversations', () => this.listData());
		this.hub.setSnapshot('machines', () => ({ items: [...this.machines.values()] }));
	}

	/** Ожидающий ход для предпросмотра и сохранения привязки; после сохранения удержание снимается. */
	bindLimitSourceWait(key: components['schemas']['LimitSourceKeyView'], conversationId: string, opts: {
		title: string;
		model: string;
		queuedInputs?: number;
		wakesCancelled?: number;
		waitingLine?: string;
		reserve?: boolean;
		waiting?: boolean;
	}): void {
		this.limitSourceWaits.set(conversationId, {
			keyId: limitSourceKeyId(key),
			conversationId,
			title: opts.title,
			model: opts.model,
			queuedInputs: opts.queuedInputs ?? 0,
			wakesCancelled: opts.wakesCancelled ?? 0,
			waitingLine: opts.waitingLine ?? '',
			waiting: opts.waiting ?? true,
			reserve: opts.reserve ?? false
		});
	}

	private applyLimitSourceWait(keyId: string): void {
		for (const wait of this.limitSourceWaits.values()) {
			if (wait.keyId !== keyId || !wait.waiting) continue;
			wait.waiting = false;
			wait.waitingLine = '';
			wait.wakesCancelled = 0;
			wait.reserve = false;
			const detail = this.details.get(wait.conversationId) as
				| (Record<string, unknown> & { queue?: { hold_reasons?: unknown[] } })
				| undefined;
			const row = this.list.get(wait.conversationId);
			const filter = (holds: unknown[] | undefined) =>
				(holds ?? []).filter((item) => (item as { reason?: string })?.reason !== 'weekly_reserve');
			if (detail?.queue) detail.queue.hold_reasons = filter(detail.queue.hold_reasons);
			if (row?.queue) row.queue.hold_reasons = filter((row.queue.hold_reasons ?? []) as unknown[]);
			this.emitReserveQueueChange(wait.conversationId);
		}
	}

	limitSourcesView(record = true): components['schemas']['LimitSourcesView'] {
		if (record) this.limitSources.calls.push({ kind: 'get' });
		return this.limitSources.view();
	}

	previewLimitSource(body: Parameters<FakeLimitSources['preview']>[0]): components['schemas']['LimitSourcesPreviewView'] {
		this.limitSources.calls.push({ kind: 'preview', body: structuredClone(body) });
		return this.limitSources.preview(body);
	}

	putLimitSource(
		body: Parameters<FakeLimitSources['put']>[0],
		key: string
	): components['schemas']['LimitSourcesView'] {
		this.limitSources.calls.push({ kind: 'put', key, body: structuredClone(body) });
		const result = this.limitSources.put(body, key);
		if (result.applied) this.limitSourcesSaveApplied += 1;
		return result.view;
	}

	bumpLimitSourcesRevision(): void {
		this.limitSources.revision += 1;
	}

	async takeLimitSourceGate(kind: 'get' | 'preview' | 'put'): Promise<void> {
		const gate = this.limitSourcesGates[kind].shift();
		if (gate) await gate;
	}

	listMessageSnippets(scope: string, projectKey: string): MessageSnippet[] {
		return [...this.messageSnippets.values()]
			.filter((item) => item.scope === scope && item.project_key === projectKey)
			.sort((a, b) => a.position - b.position);
	}

	createMessageSnippet(body: { scope: string; project_key?: string; title: string; body: string; position?: number | null }): MessageSnippet {
		const id = crypto.randomUUID();
		const position = body.position ?? this.listMessageSnippets(body.scope, body.project_key ?? '').length;
		const snippet: MessageSnippet = {
			id, scope: body.scope, project_key: body.project_key ?? '', title: body.title, body: body.body,
			position, revision: 1, created_at: new Date().toISOString(), updated_at: new Date().toISOString()
		};
		this.messageSnippets.set(id, snippet);
		this.publishSnippet(snippet, false);
		return snippet;
	}

	patchMessageSnippet(id: string, patch: { title?: string | null; body?: string | null; position?: number | null; base_revision: number }): MessageSnippet | null {
		const current = this.messageSnippets.get(id);
		if (!current || patch.base_revision !== current.revision) return null;
		const next: MessageSnippet = {
			...current,
			title: patch.title ?? current.title,
			body: patch.body ?? current.body,
			position: patch.position ?? current.position,
			revision: current.revision + 1,
			updated_at: new Date().toISOString()
		};
		this.messageSnippets.set(id, next);
		this.publishSnippet(next, false);
		return next;
	}

	deleteMessageSnippet(id: string): boolean {
		const current = this.messageSnippets.get(id);
		if (!current) return false;
		this.messageSnippets.delete(id);
		this.publishSnippet(current, true);
		return true;
	}

	reorderMessageSnippets(body: { scope: string; project_key?: string; ids: string[] }): MessageSnippet[] {
		body.ids.forEach((id, position) => {
			const current = this.messageSnippets.get(id);
			if (!current) return;
			this.messageSnippets.set(id, { ...current, position, revision: current.revision + 1 });
		});
		const items = this.listMessageSnippets(body.scope, body.project_key ?? '');
		for (const item of items) this.publishSnippet(item, false);
		return items;
	}

	private publishSnippet(snippet: MessageSnippet, deleted: boolean): void {
		this.hub.append('conversations', {
			kind: 'message_snippet_changed',
			payload: { snippet: deleted ? null : snippet, deleted }
		});
		this.hub.flush();
	}

	spawnWhitelistView(): { entries: { harness: string; model: string }[]; is_default: boolean; default_entries: { harness: string; model: string }[] } {
		return {
			entries: this.spawnWhitelist ?? this.defaultSpawnWhitelist,
			is_default: this.spawnWhitelist === null,
			default_entries: this.defaultSpawnWhitelist
		};
	}

	routingPolicyView(): { policy: unknown | null; revision: number; builtin: unknown } {
		return { policy: this.routingPolicy, revision: this.routingPolicyRevision, builtin: this.builtinRoutingPolicy };
	}

	/** Пять следующих срабатываний: минутный шаг по тем же полям, что и у редактора. */
	scheduleNextFires(cron: string, count: number): string[] {
		const parsed = parseCron(cron);
		if (!parsed) return [];
		const at = new Date();
		at.setSeconds(0, 0);
		at.setMinutes(at.getMinutes() + 1);
		const out: string[] = [];
		for (let step = 0; step < 60 * 24 * 8 && out.length < count; step++) {
			if (parsed.minute.includes(at.getMinutes()) && parsed.hour.includes(at.getHours())
				&& parsed.dom.includes(at.getDate()) && parsed.month.includes(at.getMonth() + 1)
				&& parsed.dow.some((value) => value % 7 === at.getDay())) out.push(at.toISOString());
			at.setMinutes(at.getMinutes() + 1);
		}
		return out;
	}

	private emitSchedule(schedule: Schedule): void {
		this.hub.append('schedules', { kind: 'schedule_changed', payload: structuredClone(schedule) });
		this.hub.flush();
	}

	private emitRun(run: ScheduleRun): void {
		this.hub.append('schedules', { kind: 'schedule_run_changed', payload: structuredClone(run) });
		this.hub.flush();
	}

	makeSchedule(body: NewSchedule, id = this.id(), revision = 1): Schedule {
		const now = new Date().toISOString();
		const fires = this.scheduleNextFires(body.cron, 5);
		return {
			id,
			owner_id: '00000000-0000-4000-8000-0000000000d1',
			name: body.name,
			enabled: true,
			cron: body.cron,
			timezone: body.timezone ?? 'UTC',
			target: body.target,
			prompt: body.prompt,
			precheck: body.precheck ?? null,
			precheck_timeout_seconds: body.precheck_timeout_seconds ?? 60,
			catch_up_minutes: body.catch_up_minutes ?? 30,
			overlap: body.overlap ?? 'skip',
			title_template: body.title_template ?? '{name} · {date}',
			next_fire_at: fires[0] ?? new Date(Date.now() + 3_600_000).toISOString(),
			created_at: now,
			updated_at: now,
			revision
		};
	}

	createSchedule(body: NewSchedule, key: string): Schedule {
		this.scheduleKeys.push(key);
		const schedule = this.makeSchedule(body);
		this.schedules.set(schedule.id, schedule);
		this.scheduleRuns.set(schedule.id, []);
		this.emitSchedule(schedule);
		return schedule;
	}

	routineReportMap(conversationId: string): Map<string, RoutineReport> {
		let map = this.routineReports.get(conversationId);
		if (!map) { map = new Map(); this.routineReports.set(conversationId, map); }
		return map;
	}

	/** Создать или сменить карточку рутины и опубликовать `routine_report_changed`. */
	putRoutineReport(conversationId: string, patch: Partial<RoutineReport> & { id?: string } = {}): RoutineReport {
		const id = patch.id ?? this.id();
		const known = this.routineReportMap(conversationId).get(id);
		const report: RoutineReport = {
			id,
			conversation_id: conversationId,
			schedule_id: patch.schedule_id ?? known?.schedule_id ?? this.id(),
			run_id: patch.run_id ?? known?.run_id ?? null,
			title: patch.title ?? known?.title ?? 'Утренний стендап',
			state: patch.state ?? known?.state ?? 'pending',
			body: patch.body ?? known?.body ?? null,
			error: patch.error === undefined ? (known?.error ?? null) : patch.error,
			created_at: patch.created_at ?? known?.created_at ?? new Date().toISOString(),
			completed_at: patch.completed_at === undefined ? (known?.completed_at ?? null) : patch.completed_at
		};
		this.routineReportMap(conversationId).set(id, report);
		this.hub.append(`conversation:${conversationId}`, { kind: 'routine_report_changed', conversation_id: conversationId, payload: report });
		this.hub.flush();
		return report;
	}

	/** Закрыть карточку: событие уходит один раз, повтор безвреден. */
	dismissRoutineReport(conversationId: string, reportId: string, reason: 'owner' | 'replaced' | 'schedule_deleted' = 'owner'): boolean {
		const found = this.routineReportMap(conversationId).get(reportId);
		if (!found) return false;
		this.routineReportMap(conversationId).delete(reportId);
		this.hub.append(`conversation:${conversationId}`, {
			kind: 'routine_report_dismissed',
			conversation_id: conversationId,
			payload: { report_id: reportId, conversation_id: conversationId, schedule_id: found.schedule_id, reason }
		});
		this.hub.flush();
		return true;
	}

	/** Запись памяти с разумными умолчаниями; время растёт на секунду, чтобы порядок был устойчив. */
	seedMemory(entry: Partial<MemoryEntryView> & { domain: 'work' | 'personal'; subject: string }): MemoryEntryView {
		const at = new Date(Date.UTC(2026, 10, 1, 9, 0, this.memoryEntries.size)).toISOString();
		const row: MemoryEntryView = {
			id: `00000000-0000-4000-8000-${String(this.memoryEntries.size + 1).padStart(12, '0')}`,
			level: 'domain', project: null, project_label: null, kind: 'reference', body: `Текст записи «${entry.subject}»`,
			status: 'active', valid_until: null, expired: false, version: 1,
			created_by: { kind: 'owner' }, created_at: at, updated_by: { kind: 'owner' }, updated_at: at,
			usage: { reads: 0, last_read_at: null, hits: 0, last_hit_at: null },
			...entry
		};
		this.memoryEntries.set(row.id, row);
		return row;
	}

	memoryUsage(query: URLSearchParams): MemoryUsageView {
		const domain = query.get('domain');
		if (domain !== 'work' && domain !== 'personal') throw new FakeMemoryError(400, 'invalid_request', 'Некорректный запрос', { field: 'domain' });
		this.memoryCalls.push({ method: 'GET', domain, id: null });
		return { since: null, searches_7d: 0, empty_7d: 0, any_word_7d: 0, recent_empty: [], unread_30d: 0 };
	}

	private memoryRow(id: string, domain: string | null): MemoryEntryView {
		const row = this.memoryEntries.get(id);
		if (!domain || !row || row.domain !== domain) throw new FakeMemoryError(404, 'not_found', 'Не найдено');
		return row;
	}

	listMemory(query: URLSearchParams): { items: MemoryEntryView[]; next_cursor: string | null } {
		const domain = query.get('domain');
		this.memoryCalls.push({ method: 'GET', domain, id: null });
		if (domain !== 'work' && domain !== 'personal') throw new FakeMemoryError(400, 'invalid_request', 'Некорректный запрос', { field: 'domain' });
		const status = query.get('status') ?? 'active';
		const text = (query.get('q') ?? '').toLowerCase();
		const project = query.get('project');
		const kind = query.get('kind');
		this.memoryQueries.push(Object.fromEntries(query));
		const items = [...this.memoryEntries.values()]
			.filter((row) => row.domain === domain && row.status === status && (!project || row.project === project) && (!kind || row.kind === kind) && (!text || `${row.subject} ${row.body}`.toLowerCase().includes(text)))
			.sort((a, b) => b.updated_at.localeCompare(a.updated_at) || b.id.localeCompare(a.id));
		return { items, next_cursor: null };
	}

	private touchMemory(row: MemoryEntryView, action: string, patch: Partial<MemoryEntryView>): MemoryEntryView {
		const log = this.memoryRevisionLog.get(row.id) ?? [];
		log.unshift({ id: log.length + 1, version: row.version, action, project: row.project, kind: row.kind, subject: row.subject, body: row.body, status: row.status, valid_until: row.valid_until, actor: { kind: 'owner' }, at: new Date().toISOString() });
		this.memoryRevisionLog.set(row.id, log);
		const next = { ...row, ...patch, version: row.version + 1, updated_at: new Date().toISOString() };
		this.memoryEntries.set(row.id, next);
		return next;
	}

	private screenMemory(texts: (string | undefined)[], force: boolean | undefined): void {
		if (force) return;
		if (texts.some((text) => text && /\bsk-[A-Za-z0-9]{16,}/.test(text))) throw new FakeMemoryError(422, 'looks_like_secret', 'Текст похож на секрет', { class: 'token_prefix' });
	}

	createMemory(body: { domain: string; level: string; project?: string | null; kind: string; subject: string; body: string; valid_until?: string | null; force_secret_warning?: boolean | null }): MemoryEntryView {
		this.memoryCalls.push({ method: 'POST', domain: body.domain, id: null });
		if (body.domain !== 'work' && body.domain !== 'personal') throw new FakeMemoryError(400, 'invalid_request', 'Некорректный запрос', { field: 'domain' });
		this.screenMemory([body.subject, body.body], body.force_secret_warning ?? undefined);
		const same = [...this.memoryEntries.values()].find((row) => row.domain === body.domain && row.status === 'active' && row.subject.toLowerCase() === body.subject.toLowerCase());
		if (same) throw new FakeMemoryError(409, 'subject_exists', 'Запись с такой темой уже есть', { existing_id: same.id, existing_version: same.version });
		return this.seedMemory({ domain: body.domain, subject: body.subject, body: body.body, kind: body.kind, level: body.level, project: body.level === 'project' ? (body.project ?? null) : null, project_label: body.level === 'project' ? (body.project ?? '').split('/').at(-1) ?? null : null, valid_until: body.valid_until ?? null });
	}

	updateMemory(id: string, body: { domain: string; expected_version?: number | null; kind?: string | null; subject?: string | null; body?: string | null; level?: string | null; project?: string | null; valid_until?: string | null; force_secret_warning?: boolean | null }): MemoryEntryView {
		this.memoryCalls.push({ method: 'PUT', domain: body.domain, id });
		const row = this.memoryRow(id, body.domain);
		if (body.expected_version == null) throw new FakeMemoryError(400, 'invalid_request', 'Некорректный запрос', { field: 'expected_version' });
		if (body.expected_version !== row.version) throw new FakeMemoryError(409, 'version_conflict', 'Запись уже изменена, обновите её', { current_version: row.version });
		this.screenMemory([body.subject ?? undefined, body.body ?? undefined], body.force_secret_warning ?? undefined);
		let place: Partial<MemoryEntryView> = {};
		if (body.level === 'domain') place = { level: 'domain', project: null, project_label: null };
		if (body.level === 'project') {
			const project = body.project || row.project || null;
			if (!project) throw new FakeMemoryError(422, 'bad_level', 'Уровень проекта требует проект');
			place = { level: 'project', project, project_label: project.split('/').at(-1) ?? project };
		}
		return this.touchMemory(row, 'update', {
			...place,
			...(body.kind ? { kind: body.kind } : {}), ...(body.subject ? { subject: body.subject } : {}), ...(body.body ? { body: body.body } : {}),
			valid_until: body.valid_until ?? null
		});
	}

	archiveMemory(id: string, body: { domain: string; expected_version?: number | null }): MemoryEntryView {
		this.memoryCalls.push({ method: 'POST', domain: body.domain, id });
		const row = this.memoryRow(id, body.domain);
		if (body.expected_version !== row.version) throw new FakeMemoryError(409, 'version_conflict', 'Запись уже изменена, обновите её', { current_version: row.version });
		return this.touchMemory(row, 'archive', { status: 'archived' });
	}

	restoreMemory(id: string, body: { domain: string }): MemoryEntryView {
		this.memoryCalls.push({ method: 'POST', domain: body.domain, id });
		return this.touchMemory(this.memoryRow(id, body.domain), 'restore', { status: 'active' });
	}

	deleteMemory(id: string, domain: string | null): void {
		this.memoryCalls.push({ method: 'DELETE', domain, id });
		this.memoryRow(id, domain);
		this.memoryEntries.delete(id);
		this.memoryRevisionLog.delete(id);
	}

	getMemory(id: string, domain: string | null): MemoryEntryView {
		this.memoryCalls.push({ method: 'GET', domain, id });
		return this.memoryRow(id, domain);
	}

	memoryRevisions(id: string, domain: string | null): MemoryRevisionView[] {
		this.memoryRow(id, domain);
		return this.memoryRevisionLog.get(id) ?? [];
	}

	getSchedule(id: string): Schedule {
		const schedule = this.schedules.get(id);
		if (!schedule) throw new Error('not_found');
		return schedule;
	}

	getScheduleOrNull(id: string): Schedule | null {
		return this.schedules.get(id) ?? null;
	}

	patchSchedule(id: string, body: PatchSchedule, key: string): Schedule {
		this.scheduleKeys.push(key);
		const current = this.getSchedule(id);
		if (body.base_revision !== current.revision) throw new FakeScheduleConflict(current.revision);
		const next: Schedule = { ...current, updated_at: new Date().toISOString(), revision: current.revision + 1 };
		const fields = ['name', 'cron', 'timezone', 'target', 'prompt', 'precheck', 'precheck_timeout_seconds', 'catch_up_minutes', 'overlap', 'title_template'] as const;
		for (const field of fields) {
			const value = body[field];
			if (value !== undefined) (next as unknown as Record<string, unknown>)[field] = value;
		}
		if (body.cron !== undefined || body.timezone !== undefined) {
			next.next_fire_at = this.scheduleNextFires(next.cron, 5)[0] ?? next.next_fire_at;
		}
		this.schedules.set(id, next);
		this.emitSchedule(next);
		return next;
	}

	setScheduleEnabled(id: string, enabled: boolean, key: string): Schedule {
		this.scheduleKeys.push(key);
		const current = this.getSchedule(id);
		const next: Schedule = { ...current, enabled, revision: current.revision + 1, updated_at: new Date().toISOString() };
		this.schedules.set(id, next);
		this.emitSchedule(next);
		return next;
	}

	deleteSchedule(id: string, key: string): void {
		this.scheduleKeys.push(key);
		const current = this.getSchedule(id);
		this.schedules.delete(id);
		this.scheduleRuns.delete(id);
		this.emitSchedule(current);
	}

	runSchedule(id: string, key: string, runAnyway: boolean): ScheduleRun {
		const existing = this.scheduleRunKeys.get(key);
		if (existing) return existing;
		const schedule = this.getSchedule(id);
		const now = new Date().toISOString();
		const run: ScheduleRun = {
			id: this.id(),
			schedule_id: id,
			scheduled_at: now,
			claimed_revision: schedule.revision,
			state: 'started',
			created_at: now,
			started_at: now,
			delay_ms: 1200,
			session_id: this.id(),
			input_id: this.id(),
			manual: true,
			run_anyway: runAnyway,
			idempotency_key: key,
			detail: { run_anyway: runAnyway, ...(runAnyway ? { note: 'проверки обойдены' } : {}) }
		};
		this.scheduleRunKeys.set(key, run);
		this.scheduleRuns.set(id, [run, ...(this.scheduleRuns.get(id) ?? [])]);
		this.emitRun(run);
		return run;
	}

	scheduleRunPage(id: string, cursor?: string, limit = 100): { items: ScheduleRun[]; next_cursor: string | null } {
		this.getSchedule(id);
		const rows = this.scheduleRuns.get(id) ?? [];
		const offset = cursor ? Number(cursor) || 0 : 0;
		const items = rows.slice(offset, offset + limit);
		return { items: structuredClone(items), next_cursor: offset + limit < rows.length ? String(offset + limit) : null };
	}

	/** Проверка полей, которые хаб отклоняет с `routing_policy_invalid`: пока это `expected_minutes` (5..1440). */
	routingPolicyIssue(policy: unknown | null): string | null {
		const tasks = (policy as { task_types?: Record<string, { expected_minutes?: unknown }> } | null)?.task_types ?? {};
		for (const [key, task] of Object.entries(tasks)) {
			const minutes = task.expected_minutes;
			if (minutes === undefined) continue;
			if (typeof minutes !== 'number' || !Number.isInteger(minutes) || minutes < 5 || minutes > 1440) {
				return `task_types.${key}.expected_minutes must be 5..1440`;
			}
		}
		return null;
	}

	/** Сохранение политики: `false` — устаревшая ревизия, как `409` у хаба. */
	saveRoutingPolicy(policy: unknown | null, revision: number): boolean {
		if (revision !== this.routingPolicyRevision) return false;
		this.routingPolicy = policy;
		this.routingPolicyRevision += 1;
		this.hub.append('conversations', { kind: 'routing_policy_changed', payload: { revision: this.routingPolicyRevision } });
		return true;
	}

	/** Причины пропуска для предпросмотра: ключ `harness/model`, значение — вердикт и английская причина хаба. */
	readonly routingSkips = new Map<string, { verdict: string; reason: string }>();
	/** Вердикт стража в предпросмотре. */
	routingGuard: { stale: boolean; blocked: boolean; violations: string[]; detail: string | null } = { stale: false, blocked: false, violations: [], detail: null };
	/** Отказ `no_executor_available`: разбор по кандидатам и ближайший сброс в `details`, как у хаба. */
	routingRefusal: { candidates: { harness: string; model: string; verdict: string; reason: string }[]; nearest_reset: string | null } | null = null;
	readonly routingPreviews: { task_type: string; level?: string; workdir?: string }[] = [];

	/** Предпросмотр выбора: кандидаты по порядку, первый не пропущенный выбран, как у хаба. */
	previewRoutingPolicy(task_type: string, level?: string, workdir?: string): { decision: unknown; machine: unknown; guard: unknown; considered: unknown[] } {
		this.routingPreviews.push({ task_type, level, workdir });
		const policy = (this.routingPolicy ?? this.builtinRoutingPolicy) as {
			task_types: Record<string, { title: string; candidates: { harness: string; model: string; effort?: string | null; nudge?: unknown; watchdog_minutes?: number | null }[] }>;
		};
		const task = policy.task_types[task_type];
		if (!task) {
			throw { status: 404, code: 'task_type_unknown', message: `Unknown task type ${task_type}` };
		}
		if (this.routingRefusal) throw { status: 422, code: 'no_executor_available', message: 'No executor available', details: this.routingRefusal };
		const considered: { harness: string; model: string; verdict: string; reason: string }[] = [];
		let chosen: (typeof task.candidates)[number] | undefined;
		for (const candidate of task.candidates) {
			const skip = this.routingSkips.get(`${candidate.harness}/${candidate.model}`);
			if (skip) {
				considered.push({ harness: candidate.harness, model: candidate.model, ...skip });
				continue;
			}
			considered.push({ harness: candidate.harness, model: candidate.model, verdict: 'chosen', reason: '' });
			chosen = candidate;
			break;
		}
		if (!chosen) throw { status: 422, code: 'no_executor_available', message: 'No executor available', details: { candidates: considered, nearest_reset: null } };
		const decision = {
			policy_revision: this.routingPolicyRevision,
			task_type,
			level: level ?? null,
			harness: chosen.harness,
			model: chosen.model,
			effort: chosen.effort ?? level ?? 'medium',
			preset: null,
			nudge: chosen.nudge ?? false,
			watchdog_minutes: chosen.watchdog_minutes ?? null,
			considered
		};
		return {
			decision,
			machine: { free_disk_gb: 72, load_per_core: 0.6, mem_available_gb: 41, observed_at: '2026-11-05T12:00:00.000Z', stale: false },
			guard: this.routingGuard,
			considered
		};
	}

	/** Настройки показа в том виде, в каком их отдаёт хаб: лишние подписки убраны, новые встают в конец. */
	limitDisplayView(): LimitDisplay {
		return this.normaliseLimitDisplay(this.limitDisplay);
	}

	private normaliseLimitDisplay(display: LimitDisplay): LimitDisplay {
		const known = new Set(this.subscriptions.map((item) => item.id));
		const distinct = (ids: string[]) => ids.filter((id, index) => known.has(id) && ids.indexOf(id) === index);
		const order = distinct(display.order);
		for (const item of this.subscriptions) if (!order.includes(item.id)) order.push(item.id);
		const names = Object.fromEntries(
			Object.entries(display.names).flatMap(([id, name]) => (known.has(id) ? [[id, name.trim()]] : []))
		);
		return { ...display, order, hidden: distinct(display.hidden), names };
	}

	/** `PUT /limit-display`: повторяет проверки хаба — тело целиком и те же отказы с полем. */
	putLimitDisplay(body: unknown, key: string | null): LimitDisplay {
		if (!key) throw new FakeLimitDisplayError(400, 'invalid_request', 'Нужен Idempotency-Key');
		const badBody = () => new FakeLimitDisplayError(400, 'invalid_request', 'Некорректные настройки показа');
		const badField = (field: string) =>
			new FakeLimitDisplayError(400, 'invalid_request', 'Некорректные настройки показа', { field });

		if (!isRecord(body)) throw badBody();
		// `names` необязателен: без него (или с `null`) сохранённые названия остаются.
		const { names, ...rest } = body;
		if (!exactKeys(rest, ['view', 'order', 'hidden', 'notes'])) throw badBody();
		if (names != null && !(isRecord(names) && isStringList(Object.values(names)))) throw badBody();
		const view = body.view;
		if (view !== 'icons' && view !== 'line' && view !== 'cards' && view !== 'hidden') throw badBody();
		const order = body.order;
		const hidden = body.hidden;
		if (!isStringList(order) || !isStringList(hidden)) throw badBody();

		const notes = body.notes;
		if (!isRecord(notes) || !exactKeys(notes, ['payment', 'login', 'credits'])) throw badBody();
		for (const kind of ['payment', 'login'] as const) {
			const note = notes[kind];
			if (!isRecord(note) || !exactKeys(note, ['enabled', 'days'])) throw badBody();
			if (typeof note.enabled !== 'boolean' || !isByte(note.days)) throw badBody();
		}
		const credits = notes.credits;
		if (!isRecord(credits) || !exactKeys(credits, ['enabled']) || typeof credits.enabled !== 'boolean') throw badBody();

		const known = new Set(this.subscriptions.map((item) => item.id));
		if (!order.every((id) => known.has(id))) throw badField('order');
		if (!hidden.every((id) => known.has(id))) throw badField('hidden');
		const payment = notes.payment as { enabled: boolean; days: number };
		const login = notes.login as { enabled: boolean; days: number };
		if (payment.days < NOTE_DAY_RANGE.payment.min || payment.days > NOTE_DAY_RANGE.payment.max) {
			throw badField('notes.payment.days');
		}
		if (login.days < NOTE_DAY_RANGE.login.min || login.days > NOTE_DAY_RANGE.login.max) {
			throw badField('notes.login.days');
		}
		const renamed = names as Record<string, string> | null | undefined;
		const validName = (name: string) => {
			const length = [...name.trim()].length;
			return length >= 1 && length <= 40 && !/\p{Cc}/u.test(name.trim());
		};
		if (!Object.entries(renamed ?? {}).every(([id, name]) => known.has(id) && validName(name))) throw badField('names');

		this.limitDisplay = this.normaliseLimitDisplay({
			view: view as LimitDisplay['view'],
			order,
			hidden,
			notes: notes as LimitDisplay['notes'],
			names: renamed ?? this.limitDisplay.names
		});
		return this.limitDisplay;
	}

	private reserveWeeklyHold(id: string): Record<string, unknown> | undefined {
		const detail = this.details.get(id) as
			| (Record<string, unknown> & { queue?: { hold_reasons?: unknown[] } })
			| undefined;
		const holds = (detail?.queue?.hold_reasons ?? this.list.get(id)?.queue.hold_reasons ?? []) as {
			reason?: string;
			provider?: string;
			account?: string;
			resets_at?: string | null;
		}[];
		return holds.find((hold) => hold?.reason === 'weekly_reserve') as Record<string, unknown> | undefined;
	}

	private reserveProofKey(proof: components['schemas']['ReserveHoldProof']): string {
		return [
			proof.conversation_id,
			proof.subscription,
			proof.account,
			proof.episode_id,
			proof.conversation_generation,
			proof.hold_generation,
			proof.effective_model
		].join('|');
	}

	private reserveEpisodeId(id: string): string {
		let episode = this.reserveEpisodes.get(id);
		if (!episode) {
			episode = crypto.randomUUID();
			this.reserveEpisodes.set(id, episode);
		}
		return episode;
	}

	/** Ответ GET и prepare: текущее удержание и данные подтверждения, без записи в настоящем хабе. */
	reserveHoldView(id: string, record = true): components['schemas']['ReserveHoldView'] {
		if (record) this.reserveCalls.push({ kind: 'get', conversation: id });
		const detail = this.details.get(id) as
			| (Record<string, unknown> & {
					_reservePrepareRequired?: boolean;
					_reserveEpisodeId?: string;
					_reserveConversationGeneration?: number;
					_reserveHoldGeneration?: number;
					queue?: { hold_reasons?: unknown[]; pause_reasons?: unknown[]; run_slot?: string };
					settings?: {
						effective?: { model?: string };
						pending?: { model?: string | null };
					};
					model?: string;
			  })
			| undefined;
		if (!detail) throw new FakeReserveError(404, 'not_found', 'Не найдено');
		const hold = this.reserveWeeklyHold(id);
		if (!hold) {
			return { conversation_id: id, state: 'not_held', proof: null, details: null };
		}
		const provider = String(hold.provider ?? 'claude');
		const account = String(hold.account ?? 'owner');
		const subscription = this.subscriptions.find((item) => item.id === provider);
		const settings = this.limitSettings ?? this.defaultLimitSettings;
		const model = String(
			detail.settings?.effective?.model ?? detail.model ?? this.list.get(id)?.model ?? 'opus'
		);
		const pending = Boolean(detail.settings?.pending?.model);
		const limit = this.limits.find(
			(item) => item.provider === provider && (item.account ?? 'owner') === account
		);
		const weekly = limit?.weekly ?? null;
		const used = typeof weekly?.used_permille === 'number' ? weekly.used_permille : null;
		const resetsAt =
			weekly?.resets_at ?? (typeof hold.resets_at === 'string' ? hold.resets_at : null);
		const details: components['schemas']['ReserveHoldDetails'] = {
			subscription: provider,
			subscription_label: subscription?.label ?? provider,
			account,
			effective_model: model,
			pending,
			reserve_remaining_pct: settings.reserve_remaining_pct,
			reserve_used_pct: 100 - settings.reserve_remaining_pct,
			weekly_remaining_pct: used === null ? null : (1000 - used) / 10,
			weekly_used_permille: used,
			weekly_resets_at: resetsAt,
			weekly_observed_at: weekly?.observed_at ?? null
		};
		if (detail._reservePrepareRequired) {
			return { conversation_id: id, state: 'prepare_required', proof: null, details };
		}
		const episodeId = String(
			detail._reserveEpisodeId ?? this.reserveEpisodes.get(id) ?? this.reserveEpisodeId(id)
		);
		const proof: components['schemas']['ReserveHoldProof'] = {
			conversation_id: id,
			subscription: provider,
			account,
			episode_id: episodeId,
			conversation_generation: Number(detail._reserveConversationGeneration ?? 1),
			hold_generation: Number(detail._reserveHoldGeneration ?? 1),
			effective_model: model,
			pending
		};
		return { conversation_id: id, state: 'ready', proof, details };
	}

	/** Явная не-расходная подготовка старого резерва; повтор ключа возвращает прежний вид. */
	prepareReserve(id: string, key: string): components['schemas']['ReserveHoldView'] {
		this.reserveCalls.push({ kind: 'prepare', conversation: id, key });
		const stored = this.reservePrepareKeys.get(key);
		if (stored) return structuredClone(stored);
		const detail = this.details.get(id) as
			| (Record<string, unknown> & { _reservePrepareRequired?: boolean; _reserveEpisodeId?: string })
			| undefined;
		if (!detail) throw new FakeReserveError(404, 'not_found', 'Не найдено');
		if (!this.reserveWeeklyHold(id)) {
			throw new FakeReserveError(409, 'invalid_state', 'Резерв уже не ждёт подтверждения');
		}
		if (detail._reservePrepareRequired) {
			detail._reservePrepareRequired = false;
			if (!detail._reserveEpisodeId && !this.reserveEpisodes.has(id)) this.reserveEpisodeId(id);
		}
		const view = this.reserveHoldView(id, false);
		if (view.state !== 'ready') {
			throw new FakeReserveError(409, 'invalid_state', 'Резерв уже не ждёт подтверждения');
		}
		this.reservePrepareKeys.set(key, structuredClone(view));
		return structuredClone(view);
	}

	private removeReserveHold(id: string, provider: string, account: string): void {
		const detail = this.details.get(id) as
			| (Record<string, unknown> & {
					queue?: { hold_reasons?: unknown[]; pause_reasons?: unknown[]; run_slot?: string };
			  })
			| undefined;
		const row = this.list.get(id);
		const filter = (holds: unknown[] | undefined) =>
			(holds ?? []).filter((item) => {
				const hold = item as { reason?: string; provider?: string; account?: string };
				if (hold?.reason !== 'weekly_reserve') return true;
				return !(
					String(hold.provider ?? '') === provider &&
					String(hold.account ?? 'owner') === account
				);
			});
		if (detail?.queue) detail.queue.hold_reasons = filter(detail.queue.hold_reasons);
		if (row?.queue) row.queue.hold_reasons = filter(row.queue.hold_reasons);
	}

	private emitReserveQueueChange(id: string): void {
		const detail = this.details.get(id) as
			| (Record<string, unknown> & {
					queue?: { hold_reasons?: unknown[]; pause_reasons?: unknown[]; run_slot?: string };
			  })
			| undefined;
		const queue = detail?.queue ?? {};
		this.hub.append(`conversation:${id}`, {
			kind: 'queue_state_changed',
			conversation_id: id,
			payload: {
				pause_reasons: queue.pause_reasons ?? [],
				hold_reasons: queue.hold_reasons ?? [],
				run_slot: queue.run_slot ?? 'free'
			}
		});
		this.hub.flush();
	}

	/** Трата резерва по точному показанному доказательству; ключ повтора хранит исход. */
	spendReserve(
		id: string,
		proof: components['schemas']['ReserveHoldProof'],
		key: string
	): { outcome: components['schemas']['SpendOutcome']; dropResponse: boolean } {
		this.reserveCalls.push({
			kind: 'spend',
			conversation: id,
			key,
			proof: structuredClone(proof)
		});
		const proofKey = this.reserveProofKey(proof);
		const stored = this.reserveSpendKeys.get(key);
		if (stored) {
			if (stored.proofKey !== proofKey) {
				throw new FakeReserveError(
					409,
					'idempotency_conflict',
					'Ключ идемпотентности уже использован с другим запросом'
				);
			}
			if (this.reserveDeferredEmits.delete(id)) this.emitReserveQueueChange(id);
			return { outcome: stored.outcome, dropResponse: false };
		}
		const detail = this.details.get(id) as
			| (Record<string, unknown> & {
					_reservePrepareRequired?: boolean;
					_spendOutcome?: components['schemas']['SpendOutcome'];
			  })
			| undefined;
		if (!detail) throw new FakeReserveError(404, 'not_found', 'Не найдено');
		const current = this.reserveHoldView(id, false);
		if (current.state !== 'ready' || !current.proof) {
			throw new FakeReserveError(
				409,
				'invalid_state',
				'Действие недопустимо в текущем состоянии'
			);
		}
		if (this.reserveProofKey(current.proof) !== proofKey) {
			throw new FakeReserveError(
				409,
				'invalid_state',
				'Действие недопустимо в текущем состоянии'
			);
		}
		const outcome: components['schemas']['SpendOutcome'] = detail._spendOutcome ?? 'continued';
		if (!['continued', 'already_continued', 'not_held'].includes(outcome)) {
			throw new FakeReserveError(409, 'invalid_state', 'Действие недопустимо в текущем состоянии');
		}
		const dropResponse = this.reserveDropSpendResponseOnce;
		this.reserveDropSpendResponseOnce = false;
		if (outcome === 'continued') {
			this.reserveSpendApplied += 1;
			this.removeReserveHold(id, proof.subscription, proof.account);
			if (dropResponse) this.reserveDeferredEmits.add(id);
			else this.emitReserveQueueChange(id);
		}
		this.reserveSpendKeys.set(key, { proofKey, outcome });
		return { outcome, dropResponse };
	}

	limitSettingsView(): components['schemas']['LimitSettingsView'] {
		return {
			settings: this.limitSettings ?? this.defaultLimitSettings,
			is_default: this.limitSettings === null,
			default_settings: this.defaultLimitSettings
		};
	}

	/** `/api/v1/config` отдаёт действующие пороги вместе с устаревшими полями. */
	limitThresholds() {
		const settings = this.limitSettings ?? this.defaultLimitSettings;
		return {
			stale_after_secs: 2100,
			warn_pcts: [80, 95],
			weekly_reserve_pct: 100 - settings.reserve_remaining_pct,
			warn_remaining_pct: settings.warn_remaining_pct,
			danger_remaining_pct: settings.danger_remaining_pct,
			reserve_remaining_pct: settings.reserve_remaining_pct
		};
	}

	/** Как настоящий хаб: окончательная уборка убирает строки и шлёт `conversation_deleted`. */
	deleteConversation(id: string): void {
		const row = this.list.get(id);
		this.list.delete(id);
		// Задачи плана уходят вместе с оркестратором; исполнитель снимается с задачи явным событием.
		for (const task of [...this.planTasks.values()]) {
			if (task.orchestrator_id === id) this.planTasks.delete(task.id);
		}
		this.details.delete(id);
		this.histories.delete(id);
		this.deleted.add(id);
		this.counts = this.recount();
		if (!row) return;
		this.hub.append('conversations', {
			kind: 'conversation_deleted',
			conversation_id: id,
			payload: { id, counts: this.counts }
		});
		for (const task of [...this.planTasks.values()]) {
			if (task.executor_id === id) this.pushPlanTask({ ...task, executor_id: null, revision: task.revision + 1 });
		}
		this.hub.flush();
	}

	/** Ручное удаление владельца: строка остаётся, но переезжает во вкладку «Корзина». */
	trashConversation(id: string): void {
		const row = this.list.get(id);
		if (!row || row.trashed_at) return;
		row.trashed_at = new Date().toISOString();
		const detail = this.details.get(id);
		if (detail) detail.trashed_at = row.trashed_at;
		this.counts = this.recount();
		this.emitUpdated(id);
	}

	restoreConversation(id: string): void {
		const row = this.list.get(id);
		if (!row) return;
		row.trashed_at = null;
		const detail = this.details.get(id);
		if (detail) detail.trashed_at = null;
		this.counts = this.recount();
		this.emitUpdated(id);
	}

	purgeConversation(id: string): void {
		this.deleteConversation(id);
	}

	recount(): Counts {
		const rows = [...this.list.values()].filter((item) => !item.trashed_at);
		return {
			all: rows.filter((item) => !item.archived).length,
			pinned: rows.filter((item) => item.pinned && !item.archived).length,
			archived: rows.filter((item) => item.archived && !item.accepted).length,
			trashed: [...this.list.values()].filter((item) => item.trashed_at).length,
			groups: this.groups.map((group) => ({
				id: group.id,
				count: rows.filter((item) => item.groups.includes(group.id) && !item.archived).length
			}))
		};
	}

	private emitUpdated(id: string): void {
		const row = this.list.get(id);
		if (!row) return;
		const payload = {
			id: row.id,
			title: row.title,
			title_source: row.title_source === 'auto' ? 'auto' : 'user',
			color: row.color,
			pinned: row.pinned,
			archived: row.archived,
			accepted: Boolean(row.accepted),
			trashed: Boolean(row.trashed_at),
			trashed_at: row.trashed_at ?? null,
			groups: row.groups,
			group_pins: row.group_pins,
			machine: row.machine,
			harness: row.harness,
			workdir: row.workdir,
			created_at: row.created_at,
			parent_id: row.parent_id,
			spawn_depth: row.spawn_depth,
			counts: this.counts
		};
		this.hub.append('conversations', { kind: 'conversation_updated', conversation_id: id, payload });
		this.hub.append(`conversation:${id}`, { kind: 'conversation_updated', conversation_id: id, payload });
		this.hub.flush();
	}

	id(): string {
		this.#seq += 1;
		return `00000000-0000-4000-8000-${this.#seq.toString(16).padStart(12, '0')}`;
	}

	/** Состояние входа для карточки и листа; попытки ещё не было — пустое. */
	loginFor(machineId: string): components['schemas']['LoginView'] {
		return this.logins.get(machineId) ?? {
			supported: this.loginSupported,
			unavailable_reason: this.loginSupported ? null : this.loginUnavailableReason ?? 'capability_missing',
			state: null,
			url: null,
			user_code: null,
			expires_at: null,
			account_label: null,
			reason: null,
			resume: true,
			resumable_count: 0
		};
	}

	/** Новое состояние попытки: запоминает его и шлёт событие в область машин. */
	loginChanged(machineId: string, view: components['schemas']['LoginView']): components['schemas']['LoginView'] {
		this.logins.set(machineId, view);
		if (view.state) {
			const live = view.state === 'pending';
			this.hub.append('machines', {
				kind: 'harness_login_changed',
				payload: {
					machine_id: machineId,
					state: view.state,
					url: live ? view.url : null,
					user_code: live ? view.user_code : null,
					expires_at: live ? view.expires_at : null,
					account_label: view.account_label,
					reason: view.reason
				}
			});
			this.hub.flush();
		}
		return view;
	}

	/** Начать или вернуть идущую попытку; переключатель меняется отдельным вызовом. */
	startLogin(machineId: string): components['schemas']['LoginView'] {
		const current = this.loginFor(machineId);
		const base = { ...current, supported: this.loginSupported };
		if (current.state === 'pending' || current.state === 'complete') return this.loginChanged(machineId, base);
		const now = Date.now();
		return this.loginChanged(machineId, {
			...base,
			state: 'pending',
			url: 'https://opencode.ai/auth/device?code=ABCD-EFGH',
			user_code: 'ABCD-EFGH',
			expires_at: new Date(now + 600_000).toISOString(),
			account_label: null,
			reason: null,
			resumable_count: 2
		});
	}

	/** Переключатель «Продолжить упавшие сессии» — отдельный вызов. */
	setLoginResume(machineId: string, resume: boolean): components['schemas']['LoginView'] {
		return this.loginChanged(machineId, { ...this.loginFor(machineId), resume });
	}

	cancelLogin(machineId: string): components['schemas']['LoginView'] {
		const current = this.loginFor(machineId);
		if (current.state !== 'pending') return current;
		return this.loginChanged(machineId, {
			...current,
			state: 'cancelled',
			url: null,
			user_code: null,
			expires_at: null,
			reason: 'cancelled'
		});
	}

	/** Удачный вход: подпись аккаунта, число продолжений и снятая пометка на машине. */
	completeLogin(machineId: string, label = 'owner@example.com', resumable = 2): components['schemas']['LoginView'] {
		const current = this.loginFor(machineId);
		const machine = this.machines.get(machineId);
		if (machine) {
			machine.harnesses = machine.harnesses.map((harness) =>
				harness.id === 'opencode' ? { ...harness, auth: 'ok', auth_reason: null } : harness
			);
		}
		return this.loginChanged(machineId, {
			...current,
			supported: true,
			state: 'complete',
			url: null,
			user_code: null,
			expires_at: null,
			account_label: label,
			reason: null,
			resumable_count: resumable
		});
	}

	secretRequestMap(conversationId: string): Map<string, SecretRequestView> {
		let map = this.secretRequestRows.get(conversationId);
		if (!map) {
			map = new Map();
			this.secretRequestRows.set(conversationId, map);
		}
		return map;
	}

	secretRequest(id: string): SecretRequestView | undefined {
		for (const rows of this.secretRequestRows.values()) {
			const found = rows.get(id);
			if (found) return found;
		}
		return undefined;
	}

	secretRequestList(conversationId: string): SecretRequestView[] {
		return [...this.secretRequestMap(conversationId).values()].sort(
			(a, b) => b.created_at.localeCompare(a.created_at) || b.id.localeCompare(a.id)
		);
	}

	/** Открыть запрос так, как это делает агент: событие в разговоре и ожидание в списке. */
	openSecretRequest(
		conversationId: string,
		patch: Partial<SecretRequestView> = {}
	): SecretRequestView {
		const now = new Date().toISOString();
		const view: SecretRequestView = {
			id: patch.id ?? this.id(),
			conversation_id: conversationId,
			name: patch.name ?? 'Секрет',
			purpose: patch.purpose ?? '',
			state: patch.state ?? 'open',
			path: patch.path,
			expires_at: patch.expires_at,
			note: patch.note,
			created_at: patch.created_at ?? now,
			updated_at: patch.updated_at ?? now,
			revision: patch.revision ?? 0
		};
		this.secretRequestMap(conversationId).set(view.id, view);
		this.hub.append(`conversation:${conversationId}`, {
			kind: 'secret_request_changed',
			conversation_id: conversationId,
			payload: view
		});
		this.hub.flush();
		this.#secretActivity(conversationId, view);
		return view;
	}

	/** Смена состояния без ответа владельца: доставка, отзыв, истечение, потеря. */
	setSecretRequest(id: string, patch: Partial<SecretRequestView>): SecretRequestView {
		const found = this.secretRequest(id);
		if (!found) throw { status: 404, code: 'not_found', message: 'Секретный запрос не найден' };
		const next: SecretRequestView = {
			...found,
			...patch,
			revision: found.revision + 1,
			updated_at: new Date().toISOString()
		};
		this.secretRequestMap(next.conversation_id).set(next.id, next);
		this.hub.append(`conversation:${next.conversation_id}`, {
			kind: 'secret_request_changed',
			conversation_id: next.conversation_id,
			payload: next
		});
		this.hub.flush();
		this.#secretActivity(next.conversation_id, next);
		return next;
	}

	answerSecretRequest(id: string, body: SecretRequestAnswer): SecretRequestView {
		const found = this.secretRequest(id);
		if (!found) throw { status: 404, code: 'not_found', message: 'Секретный запрос не найден' };
		if (this.secretMachineOffline) throw { status: 409, code: 'machine_offline', message: 'Машина не на связи' };
		if (this.secretAnswerLimit) throw { status: 409, code: 'limit', message: 'Слишком часто' };
		if (found.state !== 'open' && found.state !== 'lost')
			throw { status: 409, code: 'not_open', message: 'Запрос уже закрыт' };
		if ('value' in body) {
			if (typeof body.value !== 'string') throw { status: 400, code: 'invalid_request', message: 'Нет значения' };
			if (new TextEncoder().encode(body.value).length > 16 * 1024)
				throw { status: 413, code: 'too_large', message: 'Значение слишком большое' };
		}
		this.secretRequestAnswerBodies.push(body);
		return this.setSecretRequest(
			id,
			'decline' in body
				? { state: 'declined', path: undefined, expires_at: undefined }
				: { state: 'sending', path: undefined, expires_at: undefined }
		);
	}

	revokeSecretRequest(id: string): SecretRequestView {
		const found = this.secretRequest(id);
		if (!found) throw { status: 404, code: 'not_found', message: 'Секретный запрос не найден' };
		if (found.state !== 'delivered')
			throw { status: 409, code: 'not_delivered', message: 'Значение ещё не доставлено' };
		this.secretRequestRevokes.push(id);
		return this.setSecretRequest(id, { state: 'revoking', path: undefined, expires_at: undefined });
	}

	/** Открытый и потерянный запрос держат сессию в «Ждут вас», остальные её отпускают. */
	#secretActivity(conversationId: string, view: SecretRequestView): void {
		const waiting = view.state === 'open' || view.state === 'lost';
		const row = this.list.get(conversationId);
		const detail = this.details.get(conversationId);
		const activity = waiting
			? {
					state: 'waiting_for_user' as const,
					evidence: { kind: 'secret_request', request_id: view.id, question: view.name },
					since: view.created_at
				}
			: { state: 'idle' as const, evidence: {}, since: view.updated_at };
		if (row) row.activity = activity as ListRow['activity'];
		if (detail) detail.activity = activity;
		this.hub.append('conversations', {
			kind: 'derived_changed',
			conversation_id: conversationId,
			payload: {
				conversation_id: conversationId,
				activity,
				unread_count: row?.unread_count ?? 0,
				queue: row?.queue ?? { queued: 0, pause_reasons: [], hold_reasons: [] },
				last_activity_at: row?.last_activity_at ?? null,
				settings: {
					model: row?.model ?? 'opus',
					effort: row?.effort ?? 'medium',
					permission_mode: row?.permission_mode ?? 'owner'
				},
				crunch: { enabled: row?.crunch?.enabled ?? false }
			}
		});
		this.hub.flush();
	}

	bindConversation(id: string): void {
		this.hub.setSnapshot(`conversation:${id}`, () => this.conversationData(id));
	}

	/** Запросы разговора по журналу: снимок берёт незавершённые, история все, каждый со своим местом. */
	private requestRows(id: string): Map<string, Record<string, unknown>> {
		const requestsMap = new Map<string, Record<string, unknown>>();

		const rawDetail = this.details.get(id) as Record<string, unknown> | undefined;
		if (Array.isArray(rawDetail?.open_requests)) {
			for (const r of rawDetail.open_requests as Record<string, unknown>[]) {
				const reqId = String(r.id ?? r.request_id ?? '');
				if (reqId) requestsMap.set(reqId, { ...r, id: reqId, request_id: reqId });
			}
		}

		for (const ev of this.hub.log(`conversation:${id}`)) {
			const p = ev.payload as Record<string, unknown>;
			const reqId = String(p?.request_id ?? p?.id ?? '');
			if (!reqId) continue;
			if (ev.kind === 'request_opened') {
				const existing = requestsMap.get(reqId);
				if (!existing) {
					requestsMap.set(reqId, {
						id: reqId,
						request_id: reqId,
						conversation_id: id,
						kind: p.kind ?? 'question',
						state: 'open',
						request_payload: p.payload ?? p,
						payload: p.payload ?? p,
						created_seq: ev.scope_seq,
						created_at: ev.committed_at
					});
				} else {
					existing.created_seq ??= ev.scope_seq;
					existing.created_at ??= ev.committed_at;
				}
			} else if (ev.kind === 'request_decided') {
				const req = requestsMap.get(reqId);
				if (req) {
					req.state = 'decision_saved';
					req.decision_payload = p.decision ?? p.winner_decision;
					req.winner_decision = p.decision ?? p.winner_decision;
				}
			} else if (ev.kind === 'request_transmitting') {
				const req = requestsMap.get(reqId);
				if (req && (req.state === 'open' || req.state === 'decision_saved')) {
					req.state = 'decision_transmitting';
				}
			} else if (ev.kind === 'request_closed') {
				const req = requestsMap.get(reqId);
				if (req) {
					const reason = String(p.reason ?? 'closed');
					req.state = reason === 'applied' ? 'decision_applied' : (reason === 'not_applied' ? 'decision_not_applied' : 'closed_without_decision');
					req.reason = reason;
				}
			}
		}

		return requestsMap;
	}

	draft(id: string): DraftRecord {
		return this.drafts.get(id) ?? { text: '', attachment_ids: [], revision: 0, updated_at: null };
	}

	/** Номер последней успешной очистки, даже если строки черновика уже нет. */
	emptyFence(id: string): number {
		return this.emptyFences.get(id) ?? 0;
	}

	putDraft(
		id: string,
		body: { text: string; attachment_ids?: string[]; device_id?: string | null; base_revision?: number }
	): DraftRecord {
		const current = this.drafts.get(id);
		const attachment_ids = body.attachment_ids ?? [];
		const empty = body.text === '' && attachment_ids.length === 0;
		const base = body.base_revision ?? 0;
		if (current && base !== current.revision && !(empty && base === 0)) {
			throw new FakeDraftConflict(current);
		}
		const revision = ++this.draftRevision;
		if (empty) {
			this.drafts.delete(id);
			this.emptyFences.set(id, revision);
			const record: DraftRecord = { text: '', attachment_ids: [], revision, updated_at: null };
			this.hub.append(`conversation:${id}`, {
				kind: 'draft_changed',
				conversation_id: id,
				payload: {
					conversation_id: id,
					revision,
					text: '',
					attachment_ids: [],
					device_id: body.device_id ?? null
				}
			});
			this.hub.flush();
			return record;
		}
		const record: DraftRecord = {
			text: body.text,
			attachment_ids,
			revision,
			updated_at: new Date().toISOString(),
			device_id: body.device_id ?? null
		};
		this.drafts.set(id, record);
		this.hub.append(`conversation:${id}`, {
			kind: 'draft_changed',
			conversation_id: id,
			payload: {
				conversation_id: id,
				revision,
				text: record.text,
				attachment_ids: record.attachment_ids,
				device_id: record.device_id ?? null
			}
		});
		this.hub.flush();
		return record;
	}

	/** Кладёт проверенную проекцию подсказки; тест задаёт её вместе с живой привязкой. */
	setInlineSuggestion(conversation: string, view: InlineSuggestionView): void {
		this.inlineSuggestions.set(`${conversation}:${view.block_id}`, structuredClone(view));
	}

	/** Проекция как у хаба: устаревшая ревизия и отсутствие записи дают пустой ответ. */
	inlineSuggestion(conversation: string, block: string, revision: number): InlineSuggestionView {
		this.inlineSuggestionReads.push({ conversation, block, revision });
		const view = this.inlineSuggestions.get(`${conversation}:${block}`);
		if (!view || view.revision !== revision) {
			return { block_id: block, revision, suggestion: null, insert: null };
		}
		return structuredClone(view);
	}

	/**
	 * Подстановка в пустое поле: одноразовый ключ, закрытое тело без текста, тот же
	 * источник и привязка; успех — обычная ревизия черновика и одно `draft_changed`.
	 */
	insertSuggestion(conversation: string, body: InsertSuggestion, key: string): InlineSuggestionInserted {
		const prior = this.inlineInsertReplies.get(key);
		if (prior) return structuredClone(prior);
		this.inlineInsertCalls.push({ body: structuredClone(body), key });
		if (!/^[0-9a-f]{64}$/.test(body.binding)) {
			throw new FakeInlineSuggestionError(400, 'invalid_request');
		}
		const view = this.inlineSuggestions.get(`${conversation}:${body.block_id}`);
		const live = view?.insert;
		if (!view?.suggestion || !live) throw new FakeInlineSuggestionError(409, 'invalid_state');
		const source = live.source;
		const same =
			source.block_id === body.block_id &&
			source.block_revision === body.block_revision &&
			source.execution_id === body.execution_id &&
			source.execution_generation === body.execution_generation &&
			source.input_command_id === body.input_command_id &&
			source.input_id === body.input_id &&
			source.consent_revision === body.consent_revision;
		if (!same || live.binding !== body.binding || live.empty_revision !== body.empty_revision) {
			throw new FakeInlineSuggestionError(409, 'invalid_state');
		}
		const current = this.drafts.get(conversation);
		if (current) throw new FakeInlineSuggestionError(409, 'invalid_state');
		// Забор пустого поля — отдельный номер последней очистки, не ревизия GET.
		if (body.empty_revision !== this.emptyFence(conversation)) {
			throw new FakeInlineSuggestionError(409, 'invalid_state');
		}
		const record = this.putDraft(conversation, {
			text: view.suggestion.text,
			attachment_ids: [],
			device_id: body.device_id ?? null,
			base_revision: 0
		});
		const reply: InlineSuggestionInserted = {
			draft_revision: record.revision,
			draft_updated_at: record.updated_at ?? null,
			binding: body.binding,
			source: structuredClone(source)
		};
		this.inlineInsertReplies.set(key, reply);
		return structuredClone(reply);
	}

	/** Согласие меняется в области владельца: остальные устройства сразу снимают живое предложение. */
	setSuggestionConsent(harness: string, enabled: boolean, revision: number): void {
		this.hub.append('conversations', {
			kind: 'suggestion_consent_changed',
			payload: { harness, enabled, revision }
		});
		this.hub.flush();
	}

	/** Подсказка следующего сообщения, как её пишет хаб: `null` стирает и тоже шлёт событие. */
	setPromptSuggestion(id: string, text: string | null): void {		const had = this.promptSuggestions.has(id);
		if (text === null) {
			if (!had) return;
			this.promptSuggestions.delete(id);
		} else {
			if (!this.promptSuggestionsEnabled) return;
			this.promptSuggestions.set(id, { text, execution_id: crypto.randomUUID(), created_at: new Date().toISOString() });
		}
		const suggestion = this.promptSuggestions.get(id) ?? null;
		this.hub.append(`conversation:${id}`, {
			kind: 'prompt_suggestion_changed',
			conversation_id: id,
			...(suggestion ? { execution_id: suggestion.execution_id } : {}),
			payload: { conversation_id: id, suggestion }
		});
		this.hub.flush();
	}

	setPromptSuggestionsEnabled(enabled: boolean): void {
		this.promptSuggestionsEnabled = enabled;
		if (enabled) return;
		for (const id of [...this.promptSuggestions.keys()]) this.setPromptSuggestion(id, null);
	}

	setHibernateIdleMinutes(minutes: number | null): void {
		this.hibernateIdleMinutes = minutes;
	}

	/** Боковые чаты: строка родителя и его копия живут только в памяти фейка. */
	readonly sideChats = new Map<string, string>();

	createSideChat(parent: string): { conversation_id: string; created: boolean } {
		const existing = this.sideChats.get(parent);
		if (existing && this.details.has(existing)) {
			return { conversation_id: existing, created: false };
		}
		const parentRow = this.list.get(parent);
		const id = this.id();
		this.sideChats.set(parent, id);
		const row: Record<string, unknown> = {
			...(parentRow ?? { title: 'Сессия', harness: { id: 'claude', title: 'Claude', provider: 'anthropic' } }),
			id,
			title: `${parentRow?.title ?? 'Сессия'} · в стороне`,
			side_of: parent,
			permission_mode: 'read_only'
		};
		this.details.set(id, { ...row, turn_recorded: true, execution: null });
		this.histories.set(id, []);
		this.bindConversation(id);
		return { conversation_id: id, created: true };
	}

	deleteSideChat(parent: string): boolean {
		const id = this.sideChats.get(parent);
		if (!id) return false;
		this.sideChats.delete(parent);
		this.details.delete(id);
		this.histories.delete(id);
		return true;
	}

	conversationData(id: string): SnapshotData {
		const open_requests = [...this.requestRows(id).values()].filter((r) =>
			r.state === 'open' || r.state === 'decision_saved' || r.state === 'decision_transmitting'
		);
		const background = new Map<string, BackgroundTask>();
		for (const ev of this.hub.log(`conversation:${id}`)) {
			if (ev.kind !== 'background_work_changed') continue;
			for (const task of (ev.payload as { tasks: BackgroundTask[] }).tasks) background.set(task.task_id, task);
		}
		const todos = new Map<string | null, TodoList>();
		const todoSeqs = new Map<string | null, string>();
		const alarms = new Map<string, AlarmView>();
		for (const ev of this.hub.log(`conversation:${id}`)) {
			if (ev.kind === 'alarm_changed') {
				const alarm = ev.payload as AlarmView;
				if (alarm.state === 'cancelled') alarms.delete(alarm.alarm_id);
				else alarms.set(alarm.alarm_id, alarm);
				continue;
			}
			if (ev.kind !== 'todo_updated') continue;
			const list = ev.payload as TodoList;
			const lane = list.lane_block_id ?? null;
			todos.set(lane, list);
			todoSeqs.set(lane, ev.scope_seq);
		}
		let goal: GoalView | null = null;
		let goalSeq = '0';
		for (const ev of this.hub.log(`conversation:${id}`)) {
			if (ev.kind === 'goal_changed') {
				goal = (ev.payload as { goal: GoalView | null }).goal;
				goalSeq = ev.scope_seq;
			}
		}
		// У заглушки нет поколений исполнений: запись до строки отката считается прежней,
		// после неё — свежей. Это сохраняет различие и при явном `rewound_by: null` в событии.
		// Как хаб: отметку даёт старейший из накрывающих откатов.
		const fences = this.rewindRows(id).filter((row) => row.state !== 'undone').sort((a, b) => cmp(a.created_seq, b.created_seq));
		for (const [lane, list] of todos) {
			const fence = fences.find((row) => cmp(todoSeqs.get(lane) ?? '0', row.created_seq) < 0);
			todos.set(lane, { ...list, rewound_by: fence?.id ?? list.rewound_by ?? null });
		}
		if (goal) {
			const fence = fences.find((row) => cmp(goalSeq, row.created_seq) < 0);
			goal = { ...goal, rewound_by: fence?.id ?? goal.rewound_by ?? null };
		}
		const active = this.rewindRows(id).find((row) => row.state === 'pending' || row.state === 'dispatched');
		const held = this.details.get(id)?.queue as Partial<Record<keyof QueueSnapshot, unknown>> | undefined;
		let context: SnapshotData['context'];
		for (const ev of this.hub.log(`conversation:${id}`)) {
			if (ev.kind !== 'context_changed') continue;
			const p = ev.payload as { tokens: unknown; window_tokens: unknown };
			context =
				typeof p.tokens === 'number'
					? { tokens: p.tokens, window_tokens: typeof p.window_tokens === 'number' ? p.window_tokens : null }
					: null;
		}

		return {
			detail: {
				...(this.details.get(id) ?? { id, title: 'Сессия' }),
				active_rewind: active ? { id: active.id, state: active.state } : null
			},
			goal,
			queue: {
				pause_reasons: (held?.pause_reasons ?? []) as QueueSnapshot['pause_reasons'],
				hold_reasons: (held?.hold_reasons ?? []) as QueueSnapshot['hold_reasons'],
				run_slot: (held?.run_slot ?? 'free') as QueueSnapshot['run_slot'],
				queued: this.queuedInputs(id)
			},
			history: this.page(id, {}),
			scheduled: [],
			draft: this.drafts.get(id) ?? null,
			prompt_suggestion: this.promptSuggestions.get(id) ?? null,
			alarms: [...alarms.values()],
			spawn_queue: this.spawnQueue.get(id) ?? [],
			nudge: this.nudgeRules.get(id) ?? null,
			nudge_events: this.nudgeEvents.get(id) ?? [],
			open_requests,
			todos: [...todos.values()].sort((a, b) => Number(a.lane_block_id !== null) - Number(b.lane_block_id !== null)),
			background: [...background.values()],
			jobs: sessionJobs(this, id),
			routine_reports: [...(this.routineReports.get(id)?.values() ?? [])],
			context
		};
	}

	/** Элемент очереди запусков для снимка и HTTP владельца. */
	queueItem(id: string, input: Partial<QueueItemView> = {}): QueueItemView {
		const now = new Date().toISOString();
		const item: QueueItemView = {
			id: input.id ?? crypto.randomUUID(),
			parent_id: id,
			title: input.title ?? null,
			task_type: input.task_type ?? null,
			level: input.level ?? null,
			harness: input.harness ?? null,
			model: input.model ?? null,
			reason: input.reason ?? 'rate',
			detail: input.detail ?? { detail: '10 spawns in the last hour' },
			state: input.state ?? 'queued',
			not_before: input.not_before ?? now,
			expires_at: input.expires_at ?? new Date(Date.now() + 86_400_000).toISOString(),
			attempts: input.attempts ?? 0,
			child_id: input.child_id ?? null,
			result: input.result ?? null,
			created_at: input.created_at ?? now,
			updated_at: input.updated_at ?? now,
			position: input.position ?? 1
		};
		this.pushQueueItem(id, item);
		return item;
	}

	private pushQueueItem(conversation: string, item: QueueItemView): void {
		const list = this.spawnQueue.get(conversation) ?? [];
		const index = list.findIndex((known) => known.id === item.id);
		if (index >= 0) list[index] = item;
		else list.push(item);
		this.spawnQueue.set(conversation, list);
		this.hub.append(`conversation:${conversation}`, {
			kind: 'spawn_queue_changed',
			conversation_id: conversation,
			payload: item
		});
	}

	spawnQueueView(id: string): { items: QueueItemView[] } {
		return { items: this.spawnQueue.get(id) ?? [] };
	}

	cancelSpawnQueue(id: string, queueId: string): { status: string; queue_id: string; session_id: string | null } {
		const item = (this.spawnQueue.get(id) ?? []).find((known) => known.id === queueId);
		if (!item) return { status: 'already_cancelled', queue_id: queueId, session_id: null };
		if (item.state === 'started') return { status: 'already_started', queue_id: queueId, session_id: item.child_id ?? null };
		if (item.state !== 'queued') return { status: 'already_cancelled', queue_id: queueId, session_id: null };
		this.pushQueueItem(id, { ...item, state: 'cancelled', updated_at: new Date().toISOString() });
		return { status: 'cancelled', queue_id: queueId, session_id: null };
	}

	/** Отказ «Запустить сейчас»: хаб записывает исход и отвечает `409 invalid_state` со структурой. */
	startNowRefusal: components['schemas']['SpawnRefusal'] | null = null;

	startSpawnQueueNow(id: string, queueId: string): components['schemas']['SpawnQueueActionView'] {
		const item = (this.spawnQueue.get(id) ?? []).find((known) => known.id === queueId);
		if (!item) return { status: 'already_cancelled', queue_id: queueId, session_id: null };
		if (item.state === 'queued' && this.startNowRefusal) {
			// Исход уже записан хабом: событие не публикуется, клиент перечитывает очередь сам.
			const list = this.spawnQueue.get(id) ?? [];
			list[list.indexOf(item)] = { ...item, attempts: item.attempts + 1, not_before: new Date(Date.now() + 60_000).toISOString(), updated_at: new Date().toISOString() };
			throw {
				status: 409,
				code: 'invalid_state',
				message: 'Элемент не запущен',
				details: { reason: 'spawn_refused', spawn_refusal: this.startNowRefusal }
			};
		}
		if (item.state === 'queued') {
			const child = crypto.randomUUID();
			this.pushQueueItem(id, {
				...item,
				state: 'started',
				child_id: child,
				updated_at: new Date().toISOString()
			});
			return { status: 'started', queue_id: queueId, session_id: child, title: 'Очередной запуск', harness: 'opencode', model: 'opencode-go/beam-free' };
		}
		return { status: item.state, queue_id: queueId, session_id: item.child_id ?? null };
	}

	/** Как `todo_updated` хаба: список целиком, ревизия дорожки растёт с каждым обновлением. */
	pushTodo(id: string, items: TodoList['items'], lane: string | null = null, omitted = 0): HubEvent {
		const known = this.hub
			.log(`conversation:${id}`)
			.filter((ev) => ev.kind === 'todo_updated' && (ev.payload as TodoList).lane_block_id === lane).length;
		return this.hub.append(`conversation:${id}`, {
			kind: 'todo_updated',
			conversation_id: id,
			payload: {
				lane_block_id: lane,
				revision: known + 1,
				items,
				omitted,
				rewound_by: null
			}
		});
	}

	/** Как `context_changed` хаба: последнее значение — расход индикатора. */
	pushContext(id: string, tokens: number | null, window: number | null): HubEvent {
		return this.hub.append(`conversation:${id}`, {
			kind: 'context_changed',
			conversation_id: id,
			payload: { tokens, window_tokens: window }
		});
	}

	/** Как эпизод сжатия хаба: строка встаёт в ленту номером события старта, тихая строка финишем. */
	pushCompaction(
		id: string,
		opts: { trigger?: string; ok?: boolean | null; pre_tokens?: number | null } = {}
	): HubEvent {
		const items = this.histories.get(id) ?? [];
		const scope = `conversation:${id}`;
		for (const item of items) {
			const at = item.kind === 'input' ? item.feed_seq || item.created_seq : item.created_seq;
			if (at && /^\d+$/.test(at)) this.hub.reach(scope, at);
		}
		const compactionId = this.id();
		const trigger = opts.trigger ?? 'auto';
		const started = this.hub.append(scope, {
			kind: 'compaction_started',
			conversation_id: id,
			payload: { id: compactionId, trigger }
		});
		const row = {
			kind: 'compaction',
			id: compactionId,
			trigger,
			pre_tokens: opts.pre_tokens ?? null,
			ok: null as boolean | null,
			created_seq: started.scope_seq,
			created_at: started.committed_at,
			finished_at: null as string | null
		} as const;
		items.push({ ...row });
		this.histories.set(id, items);
		if (opts.ok !== undefined && opts.ok !== null) return this.finishCompaction(id, compactionId, opts.ok);
		return started;
	}

	/** Закрывает уже начатый эпизод сжатия: так хаб присылает финиш. */
	finishCompaction(id: string, compactionId: string, ok = true): HubEvent {
		const items = this.histories.get(id) ?? [];
		const row = items.find((item) => item.kind === 'compaction' && item.id === compactionId);
		if (!row || row.kind !== 'compaction') throw new Error(`unknown compaction ${compactionId}`);
		row.ok = ok;
		row.finished_at = new Date().toISOString();
		return this.hub.append(`conversation:${id}`, {
			kind: 'compaction_finished',
			conversation_id: id,
			payload: { id: compactionId, trigger: row.trigger, ok }
		});
	}

	/** Как хаб в конце хода или при смерти исполнения: открытые эпизоды закрываются отказом. */
	closeOpenCompactions(id: string): HubEvent[] {
		const open = (this.histories.get(id) ?? []).filter((item) => item.kind === 'compaction' && item.ok === null);
		return open.map((row) => this.finishCompaction(id, row.id, false));
	}

	/** Как `background_work_changed` хаба: только изменившиеся задачи. */
	pushBackground(id: string, tasks: BackgroundTask[]): HubEvent {
		return this.hub.append(`conversation:${id}`, {
			kind: 'background_work_changed',
			conversation_id: id,
			payload: { tasks }
		});
	}

	/** Как `queued` снимка хаба: вводы без места в ленте целиком, а не их число. */
	queuedInputs(id: string): QueueSnapshot['queued'] {
		const held = new Map<string, QueueSnapshot['queued'][number]>();
		for (const item of this.histories.get(id) ?? []) {
			if (waiting(item)) held.set(item.id, { ...item, feed_seq: null } as QueueSnapshot['queued'][number]);
		}
		for (const ev of this.hub.log(`conversation:${id}`)) {
			const p = ev.payload as Record<string, unknown>;
			if (ev.kind === 'input_queued') {
				held.set(String(p.input_id), {
					id: String(p.input_id),
					idempotency_key: String(p.idempotency_key),
					state: String(p.state ?? 'queued'),
					revision: typeof p.revision === 'number' ? p.revision : 1,
					content: (p.content ?? []) as QueueSnapshot['queued'][number]['content'],
					attachments: [],
					created_seq: String(p.input_seq ?? ev.scope_seq),
					feed_seq: null,
					created_at: ev.committed_at,
					retry_of: null
				});
			} else if (ev.kind === 'input_state_changed') {
				const view = held.get(String(p.input_id));
				if (!view) continue;
				if (typeof p.revision === 'number') view.revision = p.revision;
				if (p.cause === 'edited' && Array.isArray(p.content)) {
					view.content = p.content as QueueSnapshot['queued'][number]['content'];
				}
				if (WAITING.has(String(p.state))) view.state = String(p.state);
				else held.delete(String(p.input_id));
			}
		}
		return [...held.values()];
	}

	listData(): ListSnapshot {
		return {
			counts: this.counts,
			groups: this.groups,
			items: [...this.list.values()].map((item) => ({ ...item, jobs: sessionJobs(this, item.id) })),
			limits: this.limits,
			truncated: this.truncated,
			presets: this.presetList(),
			plan_tasks: [...this.planTasks.values()].filter((task) => !task.archived),
			cloud_cards: [...this.cloudCards.values()]
		};
	}

	/**
	 * Как `plan_task_changed` хаба: задача целиком, ревизия растёт с каждой правкой.
	 * Номер, время и ревизия заполняются сами, если их не передали.
	 */
	pushPlanTask(task: Partial<PlanTask> & Pick<PlanTask, 'orchestrator_id' | 'title'>): PlanTask {
		const known = task.id ? this.planTasks.get(task.id) : undefined;
		const siblings = [...this.planTasks.values()].filter((item) => item.orchestrator_id === task.orchestrator_id);
		const now = new Date().toISOString();
		const next: PlanTask = {
			id: this.id(),
			number: siblings.reduce((max, item) => Math.max(max, item.number), 0) + 1,
			note: null,
			blocker: null,
			findings: [],
			state: 'waiting',
			archived: false,
			executor_id: null,
			attempts: 0,
			created_at: now,
			...known,
			...task,
			updated_at: task.updated_at ?? now,
			revision: Math.max(task.revision ?? 0, (known?.revision ?? 0) + 1)
		};
		this.planTasks.set(next.id, next);
		this.hub.append('conversations', { kind: 'plan_task_changed', conversation_id: next.orchestrator_id, payload: { task: next } });
		this.hub.flush();
		return next;
	}

	/** Ответ `GET /api/v1/plan?orchestrator=`: задачи по номерам с посчитанными полями. */
	planView(orchestrator: string): { tasks: PlanTaskDetail[] } {
		this.planReads.push(orchestrator);
		const tasks = [...this.planTasks.values()]
			.filter((task) => task.orchestrator_id === orchestrator)
			.sort((a, b) => a.number - b.number)
			.map((task) => ({
				...task,
				commits: [],
				commits_truncated: false,
				files_changed: 0,
				report_block_id: null,
				report_seq: null,
				...this.planDetails.get(task.id)
			}));
		return { tasks };
	}


	bookmarkKey(kind: 'input' | 'block', target: string): string {
		return `${kind}:${target}`;
	}

	hasBookmark(conversation: string, kind: 'input' | 'block', target: string): boolean {
		return this.bookmarks.has(`${conversation}:${this.bookmarkKey(kind, target)}`);
	}

	/** Ответ каталога навыков проекта: задаёт тест (готовность, занятость, недоступность). */
	sessionCatalogView: components['schemas']['SessionCatalogView'] = {
		status: 'ready',
		skills: [{ name: 'Проверка' }]
	};
	/** Запросы каталога навыков в порядке прихода: тест отличает явный запрос от фонового. */
	readonly sessionCatalogCalls: string[] = [];

	/** Каталог навыков проекта разговора; ответ теста, а не хранимое состояние. */
	sessionCatalog(conversation: string): components['schemas']['SessionCatalogView'] {
		this.sessionCatalogCalls.push(conversation);
		return structuredClone(this.sessionCatalogView);
	}

	/** Все закладки разговора в порядке ленты. */
	conversationBookmarks(conversation: string): BookmarkView[] {
		return [...this.bookmarks.values()]
			.filter((item) => item.conversation_id === conversation)
			.sort((a, b) => a.seq - b.seq || a.id.localeCompare(b.id));
	}

	/** Избранное владельца: новые первыми, курсор — смещение. */
	bookmarksPage(query: { limit?: number; cursor?: string } = {}): BookmarkPage {
		this.bookmarkPages.push(query);
		const limit = Math.min(Math.max(query.limit ?? 50, 1), 100);
		const visible = [...this.bookmarks.values()]
			.filter((item) => {
				const row = this.list.get(item.conversation_id);
				return row && !row.trashed_at && !this.deleted.has(item.conversation_id);
			})
			.sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at) || b.id.localeCompare(a.id));
		const offset = query.cursor ? Number(query.cursor.replace(/^b:/, '')) || 0 : 0;
		const page = visible.slice(offset, offset + limit);
		return { bookmarks: page, next_cursor: offset + limit < visible.length ? `b:${offset + limit}` : null };
	}

	/** Ответ PUT: существующая запись или новая с событием в область списка. */
	putBookmark(
		conversation: string,
		kind: 'input' | 'block',
		target: string,
		options: { at?: string; emit?: boolean; record?: boolean } = {}
	): { entry: BookmarkView; created: boolean } {
		if (options.record) this.bookmarkCalls.push({ method: 'PUT', conversation, kind, target });
		if (this.bookmarkFailure) throw this.bookmarkFailure;
		const key = `${conversation}:${this.bookmarkKey(kind, target)}`;
		const existing = this.bookmarks.get(key);
		if (existing) return { entry: existing, created: false };
		const entry = this.buildBookmark(conversation, kind, target, options.at);
		this.bookmarks.set(key, entry);
		if (options.emit !== false) this.emitBookmark(entry, true);
		return { entry, created: true };
	}

	/** Ответ DELETE: 204 в любом случае, событие только если запись была. */
	deleteBookmark(
		conversation: string,
		kind: 'input' | 'block',
		target: string,
		options: { emit?: boolean; record?: boolean } = {}
	): boolean {
		if (options.record) this.bookmarkCalls.push({ method: 'DELETE', conversation, kind, target });
		const key = `${conversation}:${this.bookmarkKey(kind, target)}`;
		const entry = this.bookmarks.get(key);
		if (!entry) return false;
		this.bookmarks.delete(key);
		if (options.emit !== false) this.emitBookmark(entry, false);
		return true;
	}

	private buildBookmark(
		conversation: string,
		kind: 'input' | 'block',
		target: string,
		at?: string
	): BookmarkView {
		const row = this.list.get(conversation);
		if (!row || row.trashed_at || this.deleted.has(conversation)) {
			throw { status: 404, code: 'not_found', message: 'Разговор не найден' };
		}
		const item = (this.histories.get(conversation) ?? []).find((entry) => entry.id === target);
		if (!item) throw { status: 404, code: 'not_found', message: 'Цель закладки не найдена' };
		if (kind === 'input' && item.kind !== 'input') throw { status: 404, code: 'not_found', message: 'Цель закладки не найдена' };
		if (kind === 'block' && (item.kind !== 'block' || item.parent_block_id)) {
			throw { status: 404, code: 'not_found', message: 'Цель закладки не найдена' };
		}
		if (item.kind !== 'block' && item.kind !== 'input') {
			throw { status: 404, code: 'not_found', message: 'Цель закладки не найдена' };
		}
		const text =
			item.kind === 'input'
				? item.content.filter((part) => part.type === 'text').map((part) => part.text ?? '').join('\n')
				: this.blocks.get(item.id)?.text ?? item.content;
		const origin = item.kind === 'input' ? (item.origin as { kind?: string } | null | undefined) : null;
		const originKind =
			item.kind === 'input'
				? origin?.kind === undefined || origin.kind === null || origin.kind === 'owner'
					? 'owner'
					: origin.kind === 'event'
						? 'result'
						: origin.kind === 'spawn'
							? 'spawn'
							: 'message'
				: null;
		const seq = Number(seqOf(item));
		return {
			id: this.id(),
			conversation_id: conversation,
			conversation_title: row.title,
			target_kind: kind,
			target_id: target,
			created_at: at ?? new Date().toISOString(),
			target_created_at: item.created_at,
			kind: kind === 'block' ? 'answer' : 'message',
			origin_kind: originKind,
			block_id: kind === 'block' ? target : null,
			input_id: kind === 'input' ? target : null,
			seq,
			jump_seq: seq,
			harness: row.harness.id,
			model: row.model,
			archived: row.archived,
			role: kind === 'block' ? 'agent' : 'owner',
			agent: item.kind === 'block' ? item.agent || null : null,
			excerpt: text.replace(/\s+/g, ' ').trim().slice(0, 300)
		};
	}

	private emitBookmark(entry: BookmarkView, bookmarked: boolean): void {
		this.hub.append('conversations', {
			kind: 'bookmark_changed',
			conversation_id: entry.conversation_id,
			payload: {
				conversation_id: entry.conversation_id,
				target_kind: entry.target_kind,
				target_id: entry.target_id,
				bookmarked,
				...(bookmarked
					? { bookmark: { ...entry, seq: String(entry.seq), jump_seq: String(entry.jump_seq) } }
					: {})
			}
		});
		this.hub.flush();
	}

	/** Ответ `POST /api/v1/search`: свежие первыми, курсор — смещение, итог обрезан на 200. */
	search(body: SearchBody): SearchPage {
		this.searchCalls.push(body);
		if (this.searchFailure) throw this.searchFailure;
		const q = body.q.trim();
		if (!q || q.length > 200) throw { status: 400, code: 'invalid_request', message: 'Некорректный запрос' };
		const terms = searchTerms(q);
		const limit = Math.min(Math.max(body.limit ?? 20, 1), 50);
		const since = body.since ? Date.parse(body.since) : null;
		const until = body.until ? Date.parse(body.until) : null;
		const found: SearchHit[] = [];
		for (const [conversationId, items] of this.histories) {
			const row = this.list.get(conversationId);
			if (!row || row.trashed_at || this.deleted.has(conversationId)) continue;
			if (body.conversation_id && body.conversation_id !== conversationId) continue;
			if (body.harness && body.harness !== row.harness.id) continue;
			const byId = new Map(items.map((item) => [item.id, item]));
			for (const item of items) {
				let text = '';
				let hit: Omit<SearchHit, 'snippet'> | null = null;
				const base = { conversation_id: conversationId, conversation_title: row.title, harness: row.harness.id, model: row.model, archived: row.archived, created_at: item.created_at };
				if (item.kind === 'block') {
					if (item.block_kind !== 'text' || item.state === 'streaming' || body.kind === 'messages') continue;
					text = this.blocks.get(item.id)?.text ?? item.content;
					let top: HistoryItem = item;
					for (let depth = 0; depth < 32 && top.kind === 'block' && top.parent_block_id; depth++) {
						const parent = byId.get(top.parent_block_id);
						if (!parent) break;
						top = parent;
					}
					const seq = Number(item.created_seq);
					hit = { ...base, kind: 'answer', origin_kind: null, block_id: item.id, input_id: null, seq, jump_seq: Number(seqOf(top)) };
				} else if (item.kind === 'input') {
					if (!item.feed_seq || waiting(item) || body.kind === 'answers') continue;
					const origin = item.origin as { kind?: string; from?: unknown } | null | undefined;
					const kind = origin?.kind ?? null;
					if (kind === 'alarm' || kind === 'nudge' || kind === 'note' || (kind === 'event' && !origin?.from)) continue;
					text = item.content.filter((block) => block.type === 'text').map((block) => block.text ?? '').join('\n');
					const originKind = kind === null ? 'owner' : kind === 'event' ? 'result' : kind === 'spawn' ? 'spawn' : 'message';
					const seq = Number(item.feed_seq);
					hit = { ...base, kind: 'message', origin_kind: originKind, block_id: null, input_id: item.id, seq, jump_seq: seq };
				} else continue;
				const at = Date.parse(item.created_at);
				if ((since !== null && at < since) || (until !== null && at >= until)) continue;
				const lower = text.toLowerCase();
				if (terms.include.length === 0) continue;
				if (!terms.include.every((term) => { term.lastIndex = 0; return term.test(lower); })) continue;
				if (terms.exclude.some((term) => { term.lastIndex = 0; return term.test(lower); })) continue;
				found.push({ ...hit, snippet: snippetOf(text.replace(/\s+/g, ' '), terms.include) });
			}
		}
		found.sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at) || a.kind.localeCompare(b.kind) || b.seq - a.seq);
		const offset = body.cursor ? Number(body.cursor.replace(/^o:/, '')) || 0 : 0;
		const page = found.slice(offset, offset + limit);
		const next = offset + limit < found.length ? `o:${offset + limit}` : null;
		return { hits: page, next_cursor: next, total: Math.min(found.length, SEARCH_CAP), total_capped: found.length > SEARCH_CAP };
	}

	presetSummary(preset: FakePreset): PresetSummary {
		return {
			id: preset.id,
			kind: preset.kind,
			purpose: preset.purpose,
			title: preset.title,
			description: preset.description,
			revision: preset.revision,
			text_bytes: preset.text_bytes,
			created: preset.created,
			last_edit: preset.last_edit,
			used_by: preset.used_by
		};
	}

	presetList(purpose: 'instructions' | 'nudge' = 'instructions'): PresetSummary[] {
		const rank = (kind: string): number => kind === 'clean' ? 0 : kind === 'owner' ? 1 : kind === 'nudge' ? 0 : 2;
		const builtinNudge: FakePreset = {
			id: 'nudge_default',
			kind: 'nudge',
			purpose: 'nudge',
			title: 'Продолжай (английский)',
			description: 'Автоматический толчок исполнителю, который закончил ход без строки готовности.',
			revision: null,
			text_bytes: null,
			text: NUDGE_BUILTIN_TEXT,
			created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null },
			last_edit: null,
			used_by: 0
		};
		const items = [...this.presets.values()].filter((preset) => preset.purpose === purpose);
		if (purpose === 'nudge' && !items.some((preset) => preset.id === 'nudge_default')) items.push(builtinNudge);
		return items
			.sort((a, b) => rank(a.kind) - rank(b.kind) || a.title.localeCompare(b.title, 'ru'))
			.map((preset) => this.presetSummary(preset));
	}

	nudgeState(id: string): { rule: NudgeRuleView | null; events: NudgeEventView[] } {
		return {
			rule: this.nudgeRules.get(id) ?? null,
			events: [...(this.nudgeEvents.get(id) ?? [])].sort((a, b) => b.at.localeCompare(a.at)).slice(0, 5)
		};
	}

	putNudge(id: string, body: Partial<NudgeRuleView> & { paused?: boolean }): NudgeRuleView {
		const current = this.nudgeRules.get(id) ?? null;
		const paused = body.paused === true;
		const resumed = body.paused === false;
		const rule: NudgeRuleView = {
			session_id: id,
			enabled: body.enabled ?? current?.enabled ?? true,
			state: paused ? 'paused' : resumed ? 'watching' : current?.state ?? 'watching',
			idle_minutes: body.idle_minutes ?? current?.idle_minutes ?? 3,
			background_minutes: current?.background_minutes ?? 10,
			max_consecutive: body.max_consecutive ?? current?.max_consecutive ?? 3,
			max_total: current?.max_total ?? 20,
			done_markers: body.done_markers ?? current?.done_markers ?? ['STATUS: DONE', 'STATUS: BLOCKED'],
			context_warn_percent: body.context_warn_percent ?? current?.context_warn_percent ?? 80,
			set_by: current?.set_by ?? 'owner',
			set_by_session: current?.set_by_session ?? null,
			notify_session_id: current?.notify_session_id ?? null,
			consecutive: resumed ? 0 : current?.consecutive ?? 0,
			total: current?.total ?? 0,
			held: paused ? false : current?.held ?? false
		};
		this.nudgeRules.set(id, rule);
		this.hub.append(`conversation:${id}`, { kind: 'nudge_changed', conversation_id: id, payload: { ...rule, detail: 'owner' } });
		return rule;
	}

	clearNudge(id: string): void {
		const rule = this.nudgeRules.get(id);
		if (!rule) return;
		this.nudgeRules.delete(id);
		this.hub.append(`conversation:${id}`, { kind: 'nudge_changed', conversation_id: id, payload: { ...rule, state: 'exhausted', held: false, detail: 'cleared' } });
	}

	pushNudgeEvent(id: string, event: NudgeEventView, rule: NudgeRuleView): void {
		const list = this.nudgeEvents.get(id) ?? [];
		list.push(event);
		this.nudgeEvents.set(id, list);
		this.nudgeRules.set(id, rule);
		this.hub.append(`conversation:${id}`, { kind: 'nudge_changed', conversation_id: id, payload: { ...rule, detail: 'nudged' } });
	}

	bumpPresetRevision(id: string, text: string): void {
		const preset = this.presets.get(id);
		if (!preset || preset.revision == null) return;
		preset.revision += 1;
		preset.text = text;
		preset.text_bytes = new TextEncoder().encode(text).length;
		this.hub.append('conversations', { kind: 'instruction_preset_changed', payload: { preset: this.presetSummary(preset), deleted: false } });
		this.hub.flush();
	}

	applyPresetDeletion(id: string): boolean {
		const preset = this.presets.get(id);
		if (!preset) return false;
		this.presets.delete(id);
		this.deletedPresets.set(id, preset);
		this.hub.append('conversations', { kind: 'instruction_preset_changed', payload: { preset: this.presetSummary(preset), deleted: true } });
		for (const [conversationId, detail] of this.details) {
			const settings = (detail as Record<string, unknown>).settings as {
				effective?: unknown;
				pending?: { instruction_profile?: string | null };
				rev?: number;
			} | undefined;
			if (settings?.pending?.instruction_profile === id) {
				const pending = { ...(settings.pending as Record<string, unknown>), instruction_profile: null };
				(detail as Record<string, unknown>).settings = { ...settings, pending };
				this.hub.append(`conversation:${conversationId}`, {
					kind: 'conversation_settings_changed',
					conversation_id: conversationId,
					payload: { effective: settings.effective, pending, rev: (settings.rev ?? 0) + 1, rejected: { keys: ['instruction_profile'], reason: 'preset_deleted' } }
				});
			}
		}
		this.hub.flush();
		return true;
	}

	async conversationSnapshot(id: string): Promise<{ cursor: string; data: SnapshotData }> {
		const snap = this.hub.snapshot(`conversation:${id}`);
		return { cursor: snap.cursor, data: (snap.data as SnapshotData | null) ?? this.conversationData(id) };
	}

	async history(id: string, query: { before?: string; after?: string; around?: string; limit?: number } = {}): Promise<HistoryPage> {
		return this.page(id, query);
	}

	/** Все картинки разговора в порядке ленты, как их собирает хаб. */
	imageRows(id: string): FakeImageRow[] {
		const rows: FakeImageRow[] = [];
		for (const entry of this.histories.get(id) ?? []) {
			if (waiting(entry)) continue;
			if (entry.kind === 'input') {
				if (!entry.feed_seq) continue;
				entry.attachments.forEach((file, position) => {
					if (!isImageFile(file)) return;
					rows.push({
						rank: position,
						item: {
							id: `input_attachment:${file.attachment_id}`,
							kind: 'input_attachment',
							media_id: null,
							attachment_id: file.attachment_id,
							name: file.name,
							mime: file.mime,
							size: file.size,
							width: null,
							height: null,
							created_at: entry.created_at,
							seq: entry.feed_seq!,
							input_id: entry.id,
							block_id: null
						}
					});
				});
			} else if (entry.kind === 'block') {
				(entry.media ?? []).forEach((media, position) => {
					if (media.ready === false) return;
					rows.push({
						rank: position,
						item: {
							id: `block_media:${media.media_id}`,
							kind: 'block_media',
							media_id: media.media_id,
							attachment_id: null,
							name: null,
							mime: media.mime,
							size: 0,
							width: media.width ?? null,
							height: media.height ?? null,
							created_at: entry.created_at,
							seq: entry.created_seq,
							input_id: null,
							block_id: entry.id
						}
					});
				});
				(entry.files ?? []).forEach((file, position) => {
					if (!isImageFile(file)) return;
					rows.push({
						rank: position,
						item: {
							id: `block_file:${file.attachment_id}`,
							kind: 'block_file',
							media_id: null,
							attachment_id: file.attachment_id,
							name: file.name,
							mime: file.mime,
							size: file.size,
							width: file.width ?? null,
							height: file.height ?? null,
							created_at: entry.created_at,
							seq: entry.created_seq,
							input_id: null,
							block_id: entry.id
						}
					});
				});
			}
		}
		return rows.sort((a, b) => imageOrder(a, b));
	}

	async images(id: string, query: { before?: string; after?: string; around?: string; limit?: number } = {}): Promise<ImagesPage> {
		const rows = this.imageRows(id);
		const limit = query.limit ?? 60;
		const cursor = (row: FakeImageRow): string => `${row.item.seq}:${row.rank}:${row.item.id.split(':')[1]}`;
		const parse = (value: string) => {
			const [seq, rank, item] = value.split(':');
			return { seq: seq ?? '0', rank: Number(rank ?? 0), item: item ?? '' };
		};
		let start: number;
		if (query.around) {
			const at = rows.findIndex((row) => row.item.id === query.around);
			if (at < 0) throw new Error('not_found');
			const older = limit <= 2 ? 1 : Math.max(1, Math.floor(limit / 4));
			start = Math.max(0, at - older + 1);
		} else if (query.before) {
			const key = parse(query.before);
			const older = rows.filter((row) => imageCompare(row, key) < 0);
			start = Math.max(0, older.length - limit);
		} else if (query.after) {
			const key = parse(query.after);
			start = rows.findIndex((row) => imageCompare(row, key) > 0);
			if (start < 0) start = rows.length;
		} else {
			start = Math.max(0, rows.length - limit);
		}
		const slice = rows.slice(start, start + limit);
		const before = start > 0 ? cursor(slice[0]!) : null;
		const end = start + slice.length;
		const after = end < rows.length ? cursor(slice[slice.length - 1]!) : null;
		return {
			items: slice.map((row) => row.item),
			total: rows.length,
			offset: start,
			next_before: before ?? null,
			next_after: after ?? null
		};
	}

	async inputs(id: string, query: { before?: string; limit?: number } = {}): Promise<components['schemas']['OwnerInputsPage']> {
		const all = (this.histories.get(id) ?? [])
			.filter((item): item is HistoryInput => item.kind === 'input' && Boolean(item.feed_seq) && !waiting(item))
			.filter((item) => !['event', 'alarm', 'nudge'].includes((item.origin as { kind?: string } | null | undefined)?.kind ?? ''))
			.sort((a, b) => cmp(seqOf(a), seqOf(b)));
		const limit = query.limit ?? 500;
		const older = query.before ? all.filter((item) => cmp(seqOf(item), query.before!) < 0) : all;
		const slice = older.slice(-limit);
		const oldest = slice[0];
		const items = slice.map((item) => {
			const text = item.content.filter((block) => block.type === 'text').map((block) => block.text ?? '').join('');
			return {
				id: item.id,
				seq: seqOf(item),
				created_at: item.created_at,
				preview: [...text].slice(0, 200).join(''),
				attachments_count: item.content.filter((block) => block.type === 'attachment').length,
				origin: item.origin ?? null,
				rewound_by: rewoundBy(item) ?? null
			};
		});
		return {
			items,
			next_before: oldest && older.length > slice.length ? seqOf(oldest) : null
		};
	}

	/** «Ветка отсюда»: откуда создана каждая ветка, по id новой сессии. */
	readonly branches = new Map<string, components['schemas']['BranchFrom']>();

	/** Сессии, чей каталог не под git: предпросмотр ветки отвечает источником `no_git`. */
	readonly noGit = new Set<string>();

	/** Проверочный крючок: заставить предпросмотр ветки отдать любую причину текстового пути. */
	readonly branchReasons = new Map<string, components['schemas']['BranchStartReason']>();

	forceBranchReason(id: string, reason: components['schemas']['BranchStartReason'] | null): void {
		if (reason) this.branchReasons.set(id, reason);
		else this.branchReasons.delete(id);
	}

	/** Упрощённый предпросмотр ветки: история строго до сообщения владельца. */
	branchPreview(
		id: string,
		at: string,
		harness?: string | null,
		model?: string | null
	): components['schemas']['BranchPreview'] {
		const history = this.histories.get(id) ?? [];
		const target = history.find((item): item is HistoryInput => item.kind === 'input' && item.id === at);
		const refuse = (status: number, code: string, reason?: string) => ({ status, code, reason });
		const detail = this.details.get(id) as Record<string, unknown> | undefined;
		if (!detail || !target) throw refuse(404, 'not_found');
		if (detail.side_of) throw refuse(409, 'invalid_state', 'branch_side_chat');
		if (target.origin) throw refuse(409, 'invalid_state', 'branch_not_owner_input');
		if (!target.feed_seq) throw refuse(409, 'invalid_state', 'branch_input_not_delivered');
		const words = (item: HistoryInput) => item.content.flatMap((block) => (block.type === 'text' ? [block.text ?? ''] : [])).join('\n');
		const excerpt = history
			.filter((item) => cmp(seqOf(item), seqOf(target)) < 0)
			.sort((a, b) => cmp(seqOf(a), seqOf(b)))
			.flatMap((item) => {
				if (item.kind === 'input') return item.origin || !item.feed_seq ? [] : [`**Владелец:**\n${words(item)}`];
				if (item.kind !== 'block') return [];
				if (item.block_kind === 'text') return [`**Агент:**\n${item.content}`];
				return item.block_kind === 'tool_call' ? [`- \`${item.tool_name ?? 'tool'}\` ${item.summary ?? ''}`] : [];
			})
			.join('\n\n');
		const attachments = target.content.flatMap((block) => (block.type === 'attachment' ? [block] : []));
		const sourceHarness = (detail.harness as { id: string }).id;
		const sourceModel = String(detail.model ?? '');
		const requestedHarness = harness || sourceHarness;
		const requestedModel = model || sourceModel;
		// Как хаб: неподдерживаемый целевой агент проверяется раньше отличия от источника,
		// а причина объясняет, почему нативный форк не годится.
		let start_path: components['schemas']['BranchStartPath'] = 'text';
		let start_reason: components['schemas']['BranchStartReason'] | null = 'no_cut_point';
		const machine = this.machines.get(String((detail.machine as { id: string }).id));
		const targetHarness = machine?.harnesses.find((item) => item.id === requestedHarness);
		const forced = this.branchReasons.get(id);
		if (forced) {
			start_reason = forced;
		} else if (requestedHarness !== 'claude_code' && requestedHarness !== 'codex') {
			start_reason = 'harness_unsupported';
		} else if (requestedHarness !== sourceHarness) {
			start_reason = 'harness_differs';
		} else if (!targetHarness?.models.some((item) => item.id === requestedModel)) {
			start_reason = 'model_unknown';
		} else {
			start_path = 'native';
			start_reason = null;
		}
		return {
			conversation_id: id,
			input_id: at,
			title: String(detail.title ?? ''),
			machine_id: (detail.machine as { id: string }).id,
			harness: sourceHarness,
			model: sourceModel,
			effort: String(detail.effort ?? ''),
			permission_mode: String(detail.permission_mode ?? 'bypass'),
			workdir: String(detail.workdir ?? '/'),
			base: this.noGit.has(id)
				? { commit: null, source: 'no_git', branch: null }
				: { commit: null, source: 'current_head', branch: null },
			message: {
				text: words(target),
				attachment_ids: attachments.map((file) => String(file.attachment_id)),
				attachments: attachments as unknown as components['schemas']['BranchMessage']['attachments']
			},
			excerpt,
			excerpt_bytes: utf8Length(excerpt),
			truncated: false,
			start_path,
			start_reason
		};
	}

	/**
	 * Как хаб: новая сессия начинается строкой о происхождении и первым вводом из двух блоков —
	 * предисловие с историей и сообщение. Ввод уже принят, чтобы лента показывала его сразу.
	 */
	createBranch(id: string, from: components['schemas']['BranchFrom']): void {
		const preview = this.branchPreview(from.conversation_id, from.input_id);
		this.branches.set(id, from);
		const inputId = this.id();
		const at = new Date().toISOString();
		const preface =
			`Это ветка разговора из сессии «${preview.title}». Ниже история до точки ветвления, дальше — ` +
			`сообщение, с которого ветка начинается.\n\n${preview.excerpt || '_До точки ветвления сообщений не было._'}` +
			'\n\n---\n\nСообщение, с которого начинается ветка:\n';
		const attachments = preview.message.attachments.filter((file) => from.attachment_ids?.includes(file.attachment_id));
		this.histories.set(id, [
			{
				kind: 'branch',
				id: this.id(),
				source_conversation_id: from.conversation_id,
				source_input_id: from.input_id,
				source_title: preview.title,
				input_id: inputId,
				base_commit: preview.base.commit ?? null,
				base_source: preview.base.source,
				created_seq: '1',
				created_at: at
			},
			{
				kind: 'input',
				id: inputId,
				idempotency_key: `branch-${id}`,
				state: 'accepted',
				content: [
					{ type: 'text', text: preface },
					{ type: 'text', text: from.text },
					...attachments.map((file) => ({ type: 'attachment', ...file }))
				],
				attachments,
				created_seq: '2',
				feed_seq: '3',
				created_at: at,
				origin: null,
				revision: 1
			}
		]);
	}

	/** Факты git предпросмотра отката по сессиям; без записи коммитов и файлов нет. */
	readonly rewindGit = new Map<string, components['schemas']['GitSummary']>();

	/** «Откатить сюда», упрощённо: разрез по самому сообщению, без вливаний и состояний сессии. */
	rewindPreview(id: string, at: string): components['schemas']['RewindPreview'] {
		const history = this.histories.get(id) ?? [];
		const target = history.find((item): item is HistoryInput => item.kind === 'input' && item.id === at);
		const detail = this.details.get(id) as Record<string, unknown> | undefined;
		if (!detail || !target) throw { status: 404, code: 'not_found' };
		const unresolved = this.rewindRows(id).some((row) => !row.rewound_by && (row.state === 'pending' || row.state === 'dispatched'));
		const reason: components['schemas']['RewindRefusal'] | null = detail.side_of
			? 'side_chat'
			: target.origin
				? 'not_owner_input'
				: !target.feed_seq || target.state !== 'accepted'
					? 'not_delivered'
					: rewoundBy(target)
						? 'input_rewound'
						: unresolved
							? 'rewind_unresolved'
							: null;
		const words = (item: HistoryInput) => item.content.flatMap((block) => (block.type === 'text' ? [block.text ?? ''] : [])).join('\n');
		const hidden = history.filter(
			(item) =>
				!rewoundBy(item) &&
				cmp(seqOf(item), seqOf(target)) >= 0 &&
				((item.kind === 'input' && item.state !== 'cancelled') ||
					(item.kind === 'block' && item.block_kind === 'text' && !item.parent_block_id))
		);
		const excerpt = rewindExcerpt(history, seqOf(target));
		const files = target.attachments.map((file) => ({ ...file, owned: true }));
		return {
			cut_input_id: reason ? null : at,
			snapped: false,
			restore_text: reason ? '' : words(target),
			restore_attachments: reason ? [] : files,
			hidden_items: reason ? 0 : hidden.length,
			git: this.rewindGit.get(id) ?? { commits: [], files_count: 0, partial: false },
			excerpt_bytes: reason ? 0 : utf8Length(excerpt),
			truncated: false,
			head_seq: this.hub.snapshot(`conversation:${id}`).cursor,
			available: !reason,
			unavailable_reason: reason
		};
	}

	/** Откаты по id: история и текст, которых нет в строке ленты. */
	readonly rewinds = new Map<string, { excerpt: string; restore_text: string }>();

	private rewindRows(id: string): FakeRewindRow[] {
		return (this.histories.get(id) ?? []).filter((item) => item.kind === 'rewind') as unknown as FakeRewindRow[];
	}

	private rewindRow(id: string, rewindId: string): FakeRewindRow {
		const row = this.rewindRows(id).find((item) => item.id === rewindId);
		if (!row) throw { status: 404, code: 'not_found' };
		return row;
	}

	/** Как хаб: строка отката в конце ленты, всё от сообщения до неё помечено. Перезапуска нет. */
	createRewind(id: string, body: components['schemas']['CreateRewind']): components['schemas']['RewindDetail'] {
		const preview = this.rewindPreview(id, body.input_id);
		if (!preview.available) throw { status: 409, code: 'invalid_state', reason: preview.unavailable_reason };
		if (preview.head_seq !== body.expected_head_seq) throw { status: 409, code: 'invalid_state', reason: 'rewind_stale' };
		const history = this.histories.get(id) ?? [];
		const target = history.find((item): item is HistoryInput => item.kind === 'input' && item.id === body.input_id) as HistoryInput;
		const rewindId = this.id();
		const scope = `conversation:${id}`;
		for (const item of history) this.hub.reach(scope, seqOf(item));
		const payload = {
			id: rewindId,
			input_id: body.input_id,
			cut_input_id: body.input_id,
			from_seq: seqOf(target),
			state: 'pending' as const,
			hidden_items: preview.hidden_items,
			excerpt_bytes: preview.excerpt_bytes,
			truncated: false,
			git_summary: preview.git,
			restore_text_bytes: utf8Length(preview.restore_text),
			restore_attachments: preview.restore_attachments
		};
		const event = this.hub.append(scope, { kind: 'session_rewound', conversation_id: id, payload });
		const excerpt = rewindExcerpt(history, payload.from_seq);
		for (const item of history) {
			if (cmp(seqOf(item), payload.from_seq) >= 0) (item as { rewound_by?: string }).rewound_by = rewindId;
		}
		const row = { ...payload, kind: 'rewind', created_seq: event.scope_seq, created_at: event.committed_at };
		this.histories.set(id, [...history, row as unknown as HistoryItem]);
		this.rewinds.set(rewindId, { excerpt, restore_text: preview.restore_text });
		this.setTurnRecorded(id, false);
		return this.rewindDetail(id, rewindId);
	}

	rewindDetail(id: string, rewindId: string): components['schemas']['RewindDetail'] {
		// Подробности — поля строки ленты без её вида.
		const row: Partial<FakeRewindRow> = { ...this.rewindRow(id, rewindId) };
		delete row.kind;
		return { ...(row as components['schemas']['RewindView']), ...this.rewinds.get(rewindId)! };
	}

	/** Как хаб: отмена только из `pending`, повтор отменённого — тот же ответ. */
	undoRewind(id: string, rewindId: string): components['schemas']['RewindDetail'] {
		const row = this.rewindRow(id, rewindId);
		if (row.state === 'undone') return this.rewindDetail(id, rewindId);
		if (row.state !== 'pending') throw { status: 409, code: 'invalid_state', reason: 'rewind_dispatched' };
		row.state = 'undone';
		const others = this.rewindRows(id).filter((other) => other.state !== 'undone');
		for (const item of this.histories.get(id) ?? []) {
			const marked = item as { rewound_by?: string };
			if (marked.rewound_by !== rewindId) continue;
			// Из пересекающихся откатов действует новейший оставшийся.
			marked.rewound_by = others
				.filter((other) => cmp(seqOf(item), other.from_seq) >= 0 && cmp(seqOf(item), other.created_seq) < 0)
				.sort((a, b) => cmp(b.created_seq, a.created_seq))[0]?.id;
		}
		this.hub.append(`conversation:${id}`, { kind: 'rewind_updated', conversation_id: id, payload: { id: rewindId, state: 'undone' } });
		this.setTurnRecorded(id, true);
		return this.rewindDetail(id, rewindId);
	}

	/** Хаб отдал историю свежему процессу (`dispatched`), затем тот её принял (`seeded`). */
	advanceRewind(id: string, rewindId: string, state: 'dispatched' | 'seeded'): void {
		const row = this.rewindRow(id, rewindId);
		row.state = state;
		if (state === 'seeded') this.setTurnRecorded(id, true);
		this.hub.append(`conversation:${id}`, {
			kind: 'rewind_updated',
			conversation_id: id,
			payload:
				state === 'seeded'
					? { id: rewindId, state, seeded_execution_id: this.id(), excerpt_bytes: row.excerpt_bytes, truncated: row.truncated }
					: { id: rewindId, state }
		});
	}

	private setTurnRecorded(id: string, value: boolean): void {
		const detail = this.details.get(id) as Record<string, unknown> | undefined;
		if (detail) detail.turn_recorded = value;
	}

	/** Как хаб: цены ходов страницы едут с историей. Ход без цен в сидах (нет `cost_micro_usd`) строки не получает. */
	page(id: string, query: { before?: string; after?: string; around?: string; limit?: number }): HistoryPage {
		const raw = this.pageItems(id, query);
		const runIds = new Set(raw.items.flatMap((item) => (item.kind === 'block' && item.input_command_id ? [String(item.input_command_id)] : [])));
		const runs = [...runIds].flatMap((runId) => {
			const info = this.runs.get(runId);
			if (!info || !info.usage.some((line) => line.cost_micro_usd !== undefined)) return [];
			return [
				{
					run_id: runId,
					usage: info.usage.map((line) => ({
						model: line.model ?? '',
						agent: line.agent ?? '',
						input_tokens: line.input_tokens ?? 0,
						output_tokens: line.output_tokens ?? 0,
						cache_read_tokens: line.cache_read_tokens ?? 0,
						cache_write_tokens: line.cache_write_tokens ?? 0,
						cost_micro_usd: line.cost_micro_usd ?? null,
						cost_source: line.cost_source ?? null
					})),
					limit: info.limit ? { weekly_delta_permille: info.limit.weekly_delta_permille } : null,
					cache_hint: info.cache_hint ?? null
				}
			];
		});
		return { ...raw, runs };
	}

	private pageItems(id: string, query: { before?: string; after?: string; around?: string; limit?: number }): HistoryPage {
		const placed = [...this.requestRows(id).values()].flatMap((row): HistoryItem[] =>
			row.created_seq
				? [
						{
							kind: 'request',
							id: String(row.id),
							request_kind: String(row.kind),
							state: String(row.state),
							request_payload: row.request_payload,
							decision_payload: row.decision_payload,
							created_seq: String(row.created_seq),
							created_at: String(row.created_at)
						}
					]
				: []
		);
		const seeded = this.histories.get(id) ?? [];
		const known = new Set(seeded.map((item) => item.id));
		const all = [...seeded, ...placed.filter((item) => !known.has(item.id))]
			.filter((item) => !waiting(item))
			.sort((a, b) => cmp(seqOf(a), seqOf(b)));
		let filtered = all;
		if (query.before) filtered = filtered.filter((item) => cmp(seqOf(item), query.before!) < 0);
		if (query.after) filtered = filtered.filter((item) => cmp(seqOf(item), query.after!) > 0);
		const limit = query.limit ?? 100;
		if (query.around) {
			const older = all.filter((item) => cmp(seqOf(item), query.around!) <= 0);
			const newer = all.filter((item) => cmp(seqOf(item), query.around!) > 0);
			const olderLimit = limit <= 2 ? 1 : Math.max(1, Math.floor(limit / 4));
			const keptOlder = older.slice(-olderLimit);
			const keptNewer = newer.slice(0, Math.max(1, limit - keptOlder.length));
			const oldest = keptOlder[0];
			const newest = keptNewer[keptNewer.length - 1];
			return {
				items: [...keptOlder, ...keptNewer],
				next_before: oldest && older.length > keptOlder.length ? seqOf(oldest) : null,
				next_after: newest && newer.length > keptNewer.length ? seqOf(newest) : null
			};
		}
		const slice = query.after ? filtered.slice(0, limit) : filtered.slice(-limit);
		const oldest = slice[0];
		const newest = slice[slice.length - 1];
		const nextBefore = oldest && all.some((item) => cmp(seqOf(item), seqOf(oldest)) < 0) ? seqOf(oldest) : null;
		const nextAfter = newest && all.some((item) => cmp(seqOf(item), seqOf(newest)) > 0) ? seqOf(newest) : null;
		return { items: [...slice].reverse(), next_before: nextBefore, next_after: nextAfter };
	}

	async block(id: string, blockId: string, offset: number): Promise<BlockPage> {
		void id;
		const record = this.blocks.get(blockId);
		if (!record) throw new Error('not_found');
		const tail = utf8Slice(record.text, offset);
		const total = utf8Length(record.text);
		let content = tail;
		let next = total;
		if (utf8Length(tail) > PAGE) {
			content = takeBytes(tail, PAGE);
			next = offset + utf8Length(content);
		}
		return {
			content,
			offset,
			next_offset: next >= total ? null : next,
			rev: record.rev,
			state: record.state,
			total_bytes: total,
			checksum: null
		};
	}

	async markRead(id: string, seq: string): Promise<void> {
		this.reads.push({ id, seq });
	}

	async events(scope: string, after: string, limit: number): Promise<RangeResult> {
		return this.hub.range(scope, after, limit);
	}

	async listSnapshot(): Promise<{ cursor: string; data: ListSnapshot }> {
		const snap = this.hub.snapshot('conversations');
		return { cursor: snap.cursor, data: (snap.data as ListSnapshot | null) ?? this.listData() };
	}

	/** Те же правила, что у воркера: только каталоги родителя, скрытые по префиксу с точкой. */
	suggestWorkdirs(path: string): { workdirs: string[] } {
		const cut = path.lastIndexOf('/') + 1;
		const [parent, prefix] = [path.slice(0, cut), path.slice(cut)];
		const workdirs = this.directories.filter((dir) => {
			if (!dir.startsWith(path)) return false;
			const name = dir.slice(parent.length);
			return !name.includes('/') && (prefix.startsWith('.') || !name.startsWith('.'));
		});
		return { workdirs: workdirs.sort().slice(0, 30) };
	}

	diagnosticsFor(machineId: string): MachineDiagnosticsView {
		const existing = this.diagnostics.get(machineId);
		if (existing) return existing;
		const now = new Date().toISOString();
		const role = this.machines.get(machineId)?.role ?? 'worker';
		const checks = ['diagnostics', 'mcp_servers', 'jobs_inplace', 'resource_lease', 'remote_work'].map((check) => ({
			check,
			status: 'unknown',
			reason: 'capabilities_unknown',
			required: [],
			missing: [],
			source: 'none',
			explanation: 'no data'
		}));
		return {
			generated_at: now,
			machine: { id: machineId, role },
			versions: {
				hub: '1.83.0',
				worker: { value: null, source: 'none', reported_at: null, explanation: 'no report' },
				components: [],
				components_source: 'none'
			},
			capabilities: {
				source: 'none',
				reported_at: null,
				items: [],
				explicit_empty: false,
				filtered: false,
				explanation: 'no data'
			},
			connection: {
				role,
				availability: 'unknown',
				availability_source: 'hub_database',
				availability_at: null,
				live_presence: 'unknown',
				live_source: 'none',
				observed_opens: 0,
				observed_closes: 0,
				coverage_lost: 0,
				open_episodes: 0,
				last_observed_disconnect_at: null,
				explanation: 'no data'
			},
			journals: {
				cj: { state: 'unknown', committed_seq: null, updated_at: null, source: 'hub_database', explanation: 'no data' },
				sessions: { open: 0, closed: 0, discarded: 0 },
				stops: [],
				stops_truncated: false
			},
			metrics: {
				state: 'missing',
				source: 'hub_database',
				stale_after_ms: 90_000,
				observed_at: null,
				received_at: null,
				observed_age_ms: null,
				received_age_ms: null,
				stale: true,
				invalidated: false,
				explanation: 'no data'
			},
			heartbeat: { age_ms: null, source: 'none', certainty: 'unknown', explanation: 'no data' },
			sync: {
				source: 'hub_database',
				window_days: 7,
				sources: [],
				sources_truncated: false,
				lost_total: 0,
				lost_current: 0,
				explanation: 'no data'
			},
			excerpts: [],
			chronology: { items: [], next_cursor: null, source: 'hub_database' },
			configuration: {
				source: 'hub_metadata',
				generated_at: now,
				report: 'not_reported',
				read_only: true,
				checks,
				harnesses: []
			}
		};
	}

	async machinesSnapshot(): Promise<{ cursor: string; data: { items: MachineRecord[] } }> {
		const snap = this.hub.snapshot('machines');
		return { cursor: snap.cursor, data: (snap.data as { items: MachineRecord[] } | null) ?? { items: [...this.machines.values()] } };
	}

	/** Как хаб: потомки корня любой глубины страницами от нового к старому, корень отдельно. */
	async lane(id: string, blockId: string, query: { before?: string; limit?: number } = {}): Promise<LanePage> {
		const blocks = (this.histories.get(id) ?? []).filter((item): item is HistoryBlock => item.kind === 'block');
		const root = blocks.find((block) => block.id === blockId);
		if (!root) throw new Error('not_found');
		const keep = new Set<string>([blockId]);
		for (let grew = true; grew; ) {
			grew = false;
			for (const block of blocks) {
				if (block.parent_block_id && keep.has(block.parent_block_id) && !keep.has(block.id)) {
					keep.add(block.id);
					grew = true;
				}
			}
		}
		const below = blocks
			.filter((block) => block.id !== blockId && keep.has(block.id) && (!query.before || cmp(block.created_seq, query.before) < 0))
			.sort((a, b) => cmp(a.created_seq, b.created_seq));
		const page = below.slice(-(query.limit ?? 100));
		const strip = (block: HistoryBlock): Omit<HistoryBlock, 'kind'> => {
			const rest: Partial<HistoryBlock> = { ...block };
			delete rest.kind;
			return rest as Omit<HistoryBlock, 'kind'>;
		};
		return {
			root: strip(root),
			items: page.map(strip),
			next_before: below.length > page.length ? (page[0]?.created_seq ?? null) : null
		};
	}

	async delegation(conversationId: string): Promise<DelegationNode[]> {
		return this.delegations.get(conversationId) ?? [];
	}

	async run(runId: string): Promise<RunInfo> {
		const info = this.runs.get(runId);
		if (!info) throw new Error('not_found');
		return info;
	}

	async sessionUsage(id: string): Promise<components['schemas']['SessionUsageView']> {
		const empty = {
			turns: 0,
			unknown_cost_turns: 0,
			cost_micro_usd: 0,
			input_tokens: 0,
			output_tokens: 0,
			cache_read_tokens: 0,
			cache_write_tokens: 0,
			models: []
		};
		return this.usage.get(id) ?? { session: empty, delegates: { ...empty } };
	}
}

type BackgroundTask = components['schemas']['BackgroundTaskView'];

function seqOf(item: HistoryItem): string {
	return item.kind === 'input' ? item.feed_seq || item.created_seq : item.created_seq;
}

export interface FakeImageRow {
	rank: number;
	item: ImageItem;
}

const IMAGE_MIMES = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);

/** Как `attachmentKind` в PWA: тип картинки или общий тип с картинным расширением. */
export function isImageFile(file: { name: string; mime: string }): boolean {
	if (IMAGE_MIMES.has(file.mime)) return true;
	return (file.mime === '' || file.mime === 'application/octet-stream') && /\.(png|jpe?g|gif|webp)$/i.test(file.name);
}

function imageCompare(row: FakeImageRow, key: { seq: string; rank: number; item: string }): number {
	const seq = cmp(row.item.seq, key.seq);
	return seq !== 0 ? seq : row.rank - key.rank || row.item.id.split(':')[1]!.localeCompare(key.item);
}

function imageOrder(a: FakeImageRow, b: FakeImageRow): number {
	const seq = cmp(a.item.seq, b.item.seq);
	return seq !== 0 ? seq : a.rank - b.rank || a.item.id.localeCompare(b.item.id);
}

function cmp(a: string, b: string): number {
	const left = BigInt(a);
	const right = BigInt(b);
	return left < right ? -1 : left > right ? 1 : 0;
}

function takeBytes(value: string, max: number): string {
	let low = 0;
	let high = value.length;
	while (low < high) {
		const mid = Math.ceil((low + high) / 2);
		if (utf8Length(value.slice(0, mid)) <= max) low = mid;
		else high = mid - 1;
	}
	return value.slice(0, low);
}
