/** Тексты ленты обновлений CLI и моделей: одна строка на запись, без сырых идентификаторов. */

import { modelLabel } from '#lib/format/labels.js';
import { fmt } from '#lib/format/ru.js';

export type UpdateKind =
	| 'version_available'
	| 'below_minimum'
	| 'cli_updated'
	| 'models_added'
	| 'models_removed';

export interface UpdatePayload {
	installed_version?: string;
	latest_version?: string;
	min_version?: string;
	from?: string;
	to?: string;
	models?: string[];
	update_command?: string;
}

export interface UpdateItem {
	id: string;
	kind: string;
	machine: string;
	harness: string;
	created_at: string;
	payload: UpdatePayload;
	update_command?: string | null;
}

const HARNESS_NAMES: Record<string, string> = {
	claude: 'Claude Code',
	claude_code: 'Claude Code',
	codex: 'Codex',
	opencode: 'OpenCode',
	pi: 'Pi'
};

const VERSION_KINDS = new Set<string>(['version_available', 'below_minimum', 'cli_updated']);

/** Имя инструмента в ленте совпадает с тем, как PWA называет его в других местах. */
export function updateHarness(harness: string): string {
	return HARNESS_NAMES[harness] ?? harness;
}

/** Длинный список моделей сворачивается до пяти имён и счётчика остатка. */
export function foldModels(models: string[] | undefined, limit = 5): string {
	const list = (Array.isArray(models) ? models : []).filter(
		(value): value is string => typeof value === 'string' && value.trim().length > 0
	);
	if (list.length === 0) return '—';
	const shown = list.slice(0, limit).join(', ');
	return list.length > limit ? `${shown} и ещё ${list.length - limit}` : shown;
}

const NAMED_MODELS_MAX = 5;
const NO_PROVIDER = 'без провайдера';
const MODEL_FORMS: [string, string, string] = ['модель', 'модели', 'моделей'];
const REMOVED_FORMS: [string, string, string] = ['Убрана', 'Убраны', 'Убрано'];

function cleanModels(models: string[] | undefined): string[] {
	return (Array.isArray(models) ? models : []).filter(
		(value): value is string => typeof value === 'string' && value.trim().length > 0
	);
}

function providerOf(id: string): string {
	return id.includes('/') ? id.slice(0, id.indexOf('/')) : NO_PROVIDER;
}

/** Несколько моделей называют по подписи; одинаковые подписи остаются полными идентификаторами. */
function namedModels(list: string[]): string {
	const labels = list.map((id) => modelLabel(id) || id);
	const seen = new Map<string, number>();
	for (const label of labels) seen.set(label, (seen.get(label) ?? 0) + 1);
	return list.map((id, index) => (seen.get(labels[index]!)! > 1 ? id : labels[index]!)).join(', ');
}

/**
 * Текст изменения каталога: до пяти моделей — именами, дальше — числом моделей по провайдерам.
 * Полный список остаётся в ленте обновлений.
 */
export function modelsChangeText(kind: 'models_added' | 'models_removed', models: string[] | undefined): string {
	const list = cleanModels(models);
	const prefix = kind === 'models_added' ? 'Добавлены модели' : 'Убраны модели';
	if (list.length === 0) return `${prefix}: —`;
	if (list.length <= NAMED_MODELS_MAX) return `${prefix}: ${namedModels(list)}`;

	const byProvider = new Map<string, number>();
	for (const id of list) {
		const provider = providerOf(id);
		byProvider.set(provider, (byProvider.get(provider) ?? 0) + 1);
	}
	const total = list.length;
	const countText = `${total} ${fmt.plural(total, MODEL_FORMS)}`;
	if (byProvider.size === 1) {
		const [provider, count] = [...byProvider][0]!;
		if (kind === 'models_added') return `Добавлено ${count} ${fmt.plural(count, MODEL_FORMS)} ${provider}`;
		return `${fmt.plural(count, REMOVED_FORMS)} ${count} ${fmt.plural(count, MODEL_FORMS)} ${provider}`;
	}
	const providers = [...byProvider]
		.sort(([a, countA], [b, countB]) => countB - countA || a.localeCompare(b))
		.map(([provider, count]) => `${provider} ${count}`)
		.join(', ');
	if (kind === 'models_added') return `Добавлено ${countText}: ${providers}`;
	return `${fmt.plural(total, REMOVED_FORMS)} ${countText}: ${providers}`;
}

export function isVersionKind(kind: string): boolean {
	return VERSION_KINDS.has(kind);
}

/** Приводит запись ленты и полезную нагрузку живого события к одному виду. */
export function toUpdateItem(raw: Record<string, unknown>): UpdateItem {
	const payload = (raw.payload && typeof raw.payload === 'object' && !Array.isArray(raw.payload)
		? raw.payload
		: {}) as UpdatePayload;
	const command = typeof raw.update_command === 'string' ? raw.update_command : payload.update_command;
	return {
		id: String(raw.id ?? ''),
		kind: String(raw.kind ?? ''),
		machine: String(raw.machine ?? ''),
		harness: String(raw.harness ?? ''),
		created_at: String(raw.created_at ?? ''),
		payload,
		update_command: typeof command === 'string' ? command : null
	};
}

/** Ниже поддерживаемой версии — тревога, остальные записи нейтральны. */
export function updateTone(kind: string): 'warning' | 'neutral' {
	return kind === 'below_minimum' ? 'warning' : 'neutral';
}

/** Команда приходит полем ответа ленты или внутри полезной нагрузки живого события. */
export function updateCommand(item: UpdateItem): string {
	return item.update_command ?? item.payload.update_command ?? '';
}

export function updateText(item: UpdateItem): string {
	const harness = updateHarness(item.harness);
	const installed = item.payload.installed_version ?? '';
	switch (item.kind) {
		case 'version_available':
			return `Доступна ${harness} ${item.payload.latest_version || 'новая версия'}${installed ? ` (установлена ${installed})` : ''}`;
		case 'below_minimum':
			return `Ниже поддерживаемой версии: ${harness} ${installed || 'неизвестная'}, нужна ${item.payload.min_version || 'поддерживаемая'}`;
		case 'cli_updated':
			return `${harness} обновился сам: ${item.payload.from || 'неизвестная'} → ${item.payload.to || 'неизвестная'}`;
		case 'models_added':
			return modelsChangeText('models_added', item.payload.models);
		case 'models_removed':
			return modelsChangeText('models_removed', item.payload.models);
		default:
			return 'Новое обновление';
	}
}
