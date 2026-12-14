import { projectSkills } from '#lib/api/client.js';
import type { components } from '#lib/api/generated/openapi.js';

export type ProjectSkillsState =
	| { kind: 'loading' }
	| { kind: 'ready'; names: string[] }
	| { kind: 'empty' }
	| { kind: 'busy' }
	| { kind: 'unavailable' };

type CatalogView = components['schemas']['SessionCatalogView'];

/**
 * Снимок чата, к которому привязан показ: разговор, активность, исполнение
 * с поколением, модель и факт записанного хода. Любое изменение после
 * открытия листа отменяет запрос и гасит имена — заново читает только
 * следующее явное открытие, фонового чтения здесь нет.
 */
export interface ProjectSkillsFingerprintSource {
	id: string;
	activityState: string;
	executionId: string;
	executionGeneration: string;
	executionState: string;
	model: string;
	turnRecorded: boolean;
}

export function projectSkillsFingerprint(source: ProjectSkillsFingerprintSource): string {
	return [
		source.id,
		source.activityState,
		source.executionId,
		source.executionGeneration,
		source.executionState,
		source.model,
		source.turnRecorded ? '1' : '0'
	].join('|');
}

export function projectSkillsState(view: CatalogView): ProjectSkillsState {
	if (view.status === 'ready') {
		const names = view.skills
			.map((skill) => skill?.name)
			.filter((name): name is string => typeof name === 'string' && name.length > 0);
		return names.length > 0 ? { kind: 'ready', names } : { kind: 'empty' };
	}
	return view.status === 'busy' ? { kind: 'busy' } : { kind: 'unavailable' };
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
