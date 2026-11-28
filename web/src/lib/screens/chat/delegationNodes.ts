import { executionLive, type ChatStore } from '#lib/stores/chat.svelte.js';
import { buildDelegation, type DelegationNode } from '#lib/stores/delegation.js';

/** У этих CLI вызов субагента финален сразу, а состояние идёт от результата. */
const TRACKED = new Set(['claude_code', 'codex']);

const tracked = (chat: ChatStore): boolean => TRACKED.has((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');

const TASK_STATE: Record<string, string> = { completed: 'done' };

/**
 * Субагенты из зеркала фоновых задач хаба, чей блок вызова не загружен: окно ленты в долгой
 * сессии давно ушло вперёд, а субагент ещё работает. Остальное о нём знает снимок `/delegation`.
 */
function mirrorNodes(chat: ChatStore): DelegationNode[] {
	const nodes: DelegationNode[] = [];
	for (const [blockId, fact] of chat.backgroundFacts) {
		if (fact.kind !== 'agent' || chat.blocks.has(blockId)) continue;
		const running = fact.state === 'running';
		nodes.push({
			block_id: blockId,
			parent_block_id: null,
			started_at: new Date(fact.startedAt ?? fact.endedAt ?? 0).toISOString(),
			finished_at: running || fact.endedAt === null ? null : new Date(fact.endedAt).toISOString(),
			state: running ? 'running' : (TASK_STATE[fact.state] ?? fact.state),
			tool_name: 'Agent',
			task: fact.description ?? null,
			subagent: null
		});
	}
	return nodes;
}

/** Хаб знает субагента этой сессии по фоновой задаче, загружен его вызов или нет. */
export function hasMirroredSubagent(chat: ChatStore): boolean {
	if (!tracked(chat)) return false;
	for (const fact of chat.backgroundFacts.values()) if (fact.kind === 'agent') return true;
	return false;
}

/** Узлы делегирования по блокам ленты и зеркалу фоновых задач; читать только внутри $derived. */
export function liveNodes(chat: ChatStore): DelegationNode[] {
	if (!tracked(chat)) return buildDelegation(chat.blocks.values());
	return [...buildDelegation(chat.blocks.values(), { background: chat.backgroundFacts, live: executionLive(chat.execution) }), ...mirrorNodes(chat)];
}
