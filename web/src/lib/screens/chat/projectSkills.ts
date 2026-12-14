import { projectSkills } from '#lib/api/client.js';
import type { components } from '#lib/api/generated/openapi.js';
import { PROJECT_SKILLS_CATALOG_ENABLED } from '#lib/release.js';

export type ProjectSkillsState =
	| { kind: 'loading' }
	| { kind: 'ready'; names: string[] }
	| { kind: 'empty' }
	| { kind: 'busy' }
	| { kind: 'unavailable' };

type CatalogView = components['schemas']['SessionCatalogView'];

/**
 * Снимок контекста, к которому привязан показ, и ничто из него не уходит
 * ни в сеть сверх идентификатора разговора, ни в хранилище: связь (фаза,
 * момент смены фазы, попытки, число пересинхронизаций), активность с моментом
 * перехода и последнего хода, исполнение с поколением и родным тредом,
 * живые настройки с ревизией, очередь и признаки основного чата. Любое
 * изменение после открытия отменяет запрос и гасит имена; повторно читает
 * только следующее явное открытие, фонового чтения здесь нет.
 */
export interface ProjectSkillsFingerprintSource {
	id: string;
	connectionPhase: string;
	connectionSince: string;
	connectionAttempt: string;
	connectionResyncs: string;
	activityState: string;
	activitySince: string;
	lastTurnAt: string;
	executionId: string;
	executionGeneration: string;
	executionState: string;
	nativeThreadId: string;
	settingsRev: string;
	effectiveModel: string;
	effectiveEffort: string;
	effectivePermissionMode: string;
	runSlot: string;
	sideOf: string;
	spawnDepth: string;
}

export interface ProjectSkillsEligibility {
	harness: string;
	sideOf: boolean;
	systemChat: boolean;
	spawnDepth: number;
	parentId: string | null | undefined;
	permissionMode: string;
	executionState: string | undefined;
}

/**
 * Пункт меню существует только у основного живого чата Codex, Pi или OpenCode
 * и только когда выпускной рубильник открыт. Второй аргумент — тестовый шов:
 * выпускная сборка всегда берёт значение рубильника и включить его снаружи нельзя.
 */
export function projectSkillsEligible(
	source: ProjectSkillsEligibility,
	released = PROJECT_SKILLS_CATALOG_ENABLED
): boolean {
	return (
		released &&
		(source.harness === 'codex' || source.harness === 'pi' || source.harness === 'opencode') &&
		!source.sideOf &&
		!source.systemChat &&
		source.spawnDepth === 0 &&
		!source.parentId &&
		source.permissionMode !== 'read_only' &&
		source.executionState === 'running'
	);
}

const encoder = new TextEncoder();

/** Кодировка с длинами: разделитель внутри значения коллизию не создаёт. */
export function projectSkillsFingerprint(source: ProjectSkillsFingerprintSource): string {
	const parts = [
		source.id,
		source.connectionPhase,
		source.connectionSince,
		source.connectionAttempt,
		source.connectionResyncs,
		source.activityState,
		source.activitySince,
		source.lastTurnAt,
		source.executionId,
		source.executionGeneration,
		source.executionState,
		source.nativeThreadId,
		source.settingsRev,
		source.effectiveModel,
		source.effectiveEffort,
		source.effectivePermissionMode,
		source.runSlot,
		source.sideOf,
		source.spawnDepth
	];
	return parts.map((part) => `${part.length}:${part}`).join('');
}

// Зеркало правил хаба к имени навыка (canterlot_proto::valid_session_catalog_name):
// клиент не ослабляет ответ, а перепроверяет его целиком.
const ALPHANUMERIC = /^[\p{Letter}\p{Number}]$/u;

function visuallyUnsafe(code: number): boolean {
	return (
		code === 0x00ad ||
		(code >= 0x0300 && code <= 0x036f) ||
		(code >= 0x0483 && code <= 0x0489) ||
		(code >= 0x115f && code <= 0x1160) ||
		(code >= 0x17b4 && code <= 0x17b5) ||
		(code >= 0x180e && code <= 0x180e) ||
		(code >= 0x200b && code <= 0x200f) ||
		(code >= 0x202a && code <= 0x202e) ||
		(code >= 0x2060 && code <= 0x2064) ||
		(code >= 0x20d0 && code <= 0x20f0) ||
		code === 0x3164 ||
		(code >= 0xfe00 && code <= 0xfe0f) ||
		code === 0xfeff ||
		(code >= 0xfff9 && code <= 0xfffb) ||
		(code >= 0xfdd0 && code <= 0xfdef) ||
		(code >= 0x1bca0 && code <= 0x1bcaf) ||
		(code & 0xfffe) === 0xfffe
	);
}

export function validProjectSkillName(name: unknown): name is string {
	if (typeof name !== 'string' || name.length === 0) return false;
	if (encoder.encode(name).length > 64 || name.includes('..')) return false;
	const chars = [...name];
	const alphanumeric = (ch: string) => ALPHANUMERIC.test(ch) && !visuallyUnsafe(ch.codePointAt(0) ?? 0);
	const first = chars[0];
	const last = chars[chars.length - 1];
	if (first === undefined || last === undefined || !alphanumeric(first) || !alphanumeric(last))
		return false;
	return chars.every(
		(ch) => alphanumeric(ch) || ch === '-' || ch === '_' || ch === '.'
	);
}

/**
 * Целиком годный ответ становится списком; любая прореха — недоступность,
 * а не частичный или пустой вид. Дубли (с точностью до регистра, как их
 * отсекает хаб) тоже недоступность: показывать нечего достоверно.
 */
export function projectSkillsState(view: CatalogView): ProjectSkillsState {
	if (!view || typeof view !== 'object') return { kind: 'unavailable' };
	if (view.status === 'busy') return { kind: 'busy' };
	if (view.status !== 'ready' || !Array.isArray(view.skills)) return { kind: 'unavailable' };
	const names: string[] = [];
	const seen = new Set<string>();
	for (const skill of view.skills) {
		const name = (skill as { name?: unknown } | null)?.name;
		if (!validProjectSkillName(name)) return { kind: 'unavailable' };
		const key = name.toLowerCase();
		if (seen.has(key)) return { kind: 'unavailable' };
		seen.add(key);
		names.push(name);
	}
	return names.length > 0 ? { kind: 'ready', names } : { kind: 'empty' };
}

/** Один явный запрос при открытии; отмена — снятие ожидания на клиенте. */
export async function fetchProjectSkills(
	conversationId: string,
	signal: AbortSignal
): Promise<ProjectSkillsState> {
	try {
		const { data } = await projectSkills(conversationId, { signal });
		return projectSkillsState(data);
	} catch {
		return { kind: 'unavailable' };
	}
}
