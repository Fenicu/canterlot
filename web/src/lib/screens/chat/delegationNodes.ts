import { executionLive, type ChatStore } from '#lib/stores/chat.svelte.js';
import { isDocked } from '#lib/stores/requests.svelte.js';
import { sessionJobsTotal } from '#lib/screens/sessions/sessionJobs.js';
import { toolId } from '#lib/timeline/cards/toolId.js';
import { buildDelegation, mergeNodes, observedState, type DelegationNode } from '#lib/stores/delegation.js';

/** У этих CLI есть наблюдения о субагенте помимо самого вызова. */
const TRACKED = new Set(['claude_code', 'codex', 'opencode']);

const tracked = (chat: ChatStore): boolean => TRACKED.has((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');

/**
 * Субагенты из зеркала фоновых задач хаба, чей блок вызова не загружен: окно ленты в долгой
 * сессии давно ушло вперёд, а субагент ещё работает. Остальное о нём знает снимок `/delegation`.
 */
function mirrorNodes(chat: ChatStore): DelegationNode[] {
	const nodes: DelegationNode[] = [];
	for (const [blockId, fact] of chat.backgroundFacts) {
		if (fact.kind !== 'agent' || chat.blocks.has(blockId)) continue;
		const { state, finishedAt } = observedState(undefined, null, fact, executionLive(chat.execution));
		nodes.push({
			block_id: blockId,
			parent_block_id: null,
			started_at: new Date(fact.startedAt ?? fact.endedAt ?? 0).toISOString(),
			finished_at: finishedAt === null ? null : new Date(finishedAt).toISOString(),
			state,
			tool_name: 'Agent',
			task: fact.description ?? null,
			subagent: null
		});
	}
	return nodes;
}

export function managedAvailable(chat: ChatStore): boolean {
	return !!chat.detail && !chat.detail.side_of && !chat.trashed && !chat.gone;
}

export function pendingLaunches(chat: ChatStore) {
	return [...chat.requests.items.values()].filter((item) =>
		item.conversationId === chat.id && item.kind === 'spawn_approval' && !item.rewoundBy && isDocked(item)
	);
}

const JOB_TOOLS = new Set(['canterlot.job_run', 'canterlot.job_status', 'canterlot.job_cancel', 'canterlot.job_log', 'canterlot.jobs_list']);

export function hasJobReference(chat: ChatStore): boolean {
	for (const block of chat.blocks.values()) {
		if (block.kind === 'tool_call' && block.toolName?.includes('job') && !block.rewoundBy && JOB_TOOLS.has(toolId(block.toolName))) return true;
	}
	return false;
}

/** Дополнительные поводы показать дерево в шапке. Вызов даёт только точку входа:
 * идентификаторы и состояния задач дерево получает у хаба по этому разговору. */
export function hasMirroredSubagent(chat: ChatStore): boolean {
	const managed = managedAvailable(chat);
	if (managed && (sessionJobsTotal(chat.jobs) || pendingLaunches(chat).length ||
		chat.spawnQueue.some((item) => item.parent_id === chat.id) || hasJobReference(chat))) return true;
	if (tracked(chat)) {
		for (const fact of chat.backgroundFacts.values()) if (fact.kind === 'agent') return true;
	}
	for (const block of chat.blocks.values()) if (block.kind === 'tool_call' && block.toolName === 'subagent') return true;
	return false;
}

/** Узлы делегирования по блокам ленты и зеркалу фоновых задач; читать только внутри $derived. */
export function liveNodes(chat: ChatStore): DelegationNode[] {
	// Неизвестный харнесс не подтверждает фоновую работу. По-прежнему можно
	// показать настоящий результат, но не считать сам финал вызова результатом.
	if (!tracked(chat)) return buildDelegation(chat.blocks.values(), { background: new Map(), live: false });
	return [...buildDelegation(chat.blocks.values(), { background: chat.backgroundFacts, live: executionLive(chat.execution) }), ...mirrorNodes(chat)];
}

/** Старый хаб мог вернуть done по одному вызову OpenCode или running по живому процессу родителя. */
export function recoveredNodes(chat: ChatStore, history: readonly DelegationNode[]): DelegationNode[] {
	const snapshot = history.map((node) => {
		if (node.tool_name?.toLowerCase() === 'subagent') {
			if (node.state === 'failed' && !chat.backgroundFacts.has(node.block_id)) return node;
			return { ...node, state: 'unknown', finished_at: null };
		}
		// В старой проекции и прерывание, и исчезновение из зеркала назывались
		// stopped. Явное прерывание из блока результата добавит живая лента.
		if (node.state === 'stopped' && chat.backgroundFacts.get(node.block_id)?.state === 'stopped')
			return { ...node, state: 'unknown', finished_at: null };
		if (node.state === 'running' && !executionLive(chat.execution))
			return { ...node, state: 'unknown', finished_at: null };
		return node;
	});
	return mergeNodes(snapshot, liveNodes(chat));
}
