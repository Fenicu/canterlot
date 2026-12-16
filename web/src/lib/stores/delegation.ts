import type { BackgroundFact } from './background.svelte';
import type { BlockModel } from './blocks';

export interface DelegationNode {
	block_id: string;
	parent_block_id: string | null;
	started_at: string;
	finished_at: string | null;
	state: string;
	tool_name: string | null;
	task: string | null;
	subagent: { name: string; model: string } | null;
}

function iso(ms: number | null): string | null {
	if (ms === null) return null;
	return new Date(ms).toISOString();
}

const DELEGATING = new Set(['agent', 'task', 'spawn_agent', 'subagent', 'delegate']);

const hubState = (state: string): string => (state === 'streaming' ? 'running' : state === 'final' ? 'done' : 'incomplete');

/** Как у хаба: вызов субагента финален сразу, его состояние читается отсюда. */
export interface SubagentFacts {
	background: ReadonlyMap<string, BackgroundFact>;
	/** Потеря исполнения отменяет признак живой работы, но не сообщает итог. */
	live: boolean;
}

const SUBAGENT_CALLS = new Set(['agent', 'task', 'spawn_agent', 'subagent']);

/** У OpenCode даже финальный ответ инструмента подтверждает только вызов, а не конец работы. */
export function observedState(
	block: BlockModel | undefined,
	result: BlockModel | null | undefined,
	task: BackgroundFact | null | undefined,
	live: boolean
): { state: string; finishedAt: number | null } {
	const unknown = { state: 'unknown', finishedAt: null };
	const running = { state: 'running', finishedAt: null };
	const launch = block?.toolName?.toLowerCase() === 'subagent';
	if (task?.kind === 'agent') {
		if (task.state === 'completed' || task.state === 'failed')
			return { state: task.state === 'completed' ? 'done' : 'failed', finishedAt: task.endedAt };
		// В старом зеркале stopped бывает и после пропуска в списке или потери исполнения.
		if (task.state === 'running') return live ? running : unknown;
	}
	if (result?.state === 'final' && result.summary !== 'async_launched') {
		const finishedAt = result.finishedAt;
		if (result.summary === 'error') return { state: launch ? 'launch_failed' : 'failed', finishedAt };
		if (launch) return unknown;
		return { state: result.summary === 'interrupted' ? 'stopped' : 'done', finishedAt };
	}
	if (task || !live || launch) return unknown;
	// Живой процесс родителя мог начать уже другой ход.
	return (result ?? block)?.state === 'streaming' ? running : unknown;
}

export function agentResult(block: BlockModel, children: readonly BlockModel[]): BlockModel | undefined {
	return children.findLast((child) =>
		child.kind === 'tool_result' && child.parentId === block.id && child.agent === block.agent &&
		(child.state === 'streaming' || child.summary !== 'async_launched')
	);
}

/**
 * Вызовы субагентов по блокам ленты, как их отдаёт хаб: вызов делегирования, имя и модель
 * берутся у первого дочернего блока другого агента. Без `facts` состояние вызова приводится к running / done /
 * incomplete, с ними у вызовов Agent и Task идёт от фоновой задачи и настоящего результата.
 */
export function buildDelegation(blocks: Iterable<BlockModel>, facts?: SubagentFacts): DelegationNode[] {
	const list = [...blocks];
	const children = new Map<string, BlockModel[]>();
	for (const block of list) {
		if (block.parentId === null) continue;
		const bucket = children.get(block.parentId) ?? [];
		bucket.push(block);
		children.set(block.parentId, bucket);
	}
	const order = (a: BlockModel, b: BlockModel): number => {
		const left = BigInt(a.createdSeq);
		const right = BigInt(b.createdSeq);
		return left < right ? -1 : left > right ? 1 : a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
	};
	return list
		.filter(
			(block) =>
				block.kind === 'tool_call' &&
				(DELEGATING.has((block.toolName ?? '').toLowerCase()) || (children.get(block.id) ?? []).some((child) => child.agent !== block.agent))
		)
		.sort(order)
		.map((block) => {
			const own = (children.get(block.id) ?? []).toSorted(order);
			// Первым идёт результат запуска основного агента: субагента называют его собственные блоки.
			const first = own.find((child) => child.agent !== block.agent);
			const name = block.toolName?.toLowerCase() ?? '';
			const tracked = name === 'subagent' || (facts && SUBAGENT_CALLS.has(name));
			const end = tracked
				? observedState(block, agentResult(block, own), facts?.background.get(block.id), facts?.live ?? false)
				: { state: hubState(block.state), finishedAt: block.finishedAt };
			return {
				block_id: block.id,
				parent_block_id: block.parentId,
				started_at: iso(block.startedAt) ?? new Date(block.createdAt).toISOString(),
				finished_at: iso(end.finishedAt),
				state: end.state,
				tool_name: block.toolName,
				task: block.summary,
				subagent: first ? { name: first.agent, model: first.model } : null
			};
		});
}

const FINISHED = new Set(['done', 'final', 'completed', 'failed', 'error', 'aborted', 'stopped', 'launch_failed']);
const INTERRUPTED = new Set(['failed', 'error', 'aborted', 'stopped', 'launch_failed']);

export function isRunning(node: DelegationNode): boolean {
	return node.state === 'running' || node.state === 'waiting';
}

export function unknownOutcome(node: DelegationNode): boolean {
	return !isRunning(node) && !FINISHED.has(node.state);
}

export function runningCount(nodes: readonly DelegationNode[]): number {
	return nodes.filter(isRunning).length;
}

export function interruptedCount(nodes: readonly DelegationNode[]): number {
	return nodes.filter((node) => INTERRUPTED.has(node.state)).length;
}

/**
 * Неполное окно ленты не открывает заново уже законченный вызов. Живой узел из зеркала
 * фоновых задач не знает ни имени субагента, ни родителя, их оставляет снимок.
 */
export function mergeNodes(server: readonly DelegationNode[], live: readonly DelegationNode[]): DelegationNode[] {
	const map = new Map<string, DelegationNode>();
	for (const node of server) map.set(node.block_id, node);
	for (const node of live) {
		const known = map.get(node.block_id);
		if (known && FINISHED.has(known.state) && !FINISHED.has(node.state)) continue;
		map.set(
			node.block_id,
			known ? { ...node, parent_block_id: node.parent_block_id ?? known.parent_block_id, subagent: node.subagent ?? known.subagent } : node
		);
	}
	return [...map.values()];
}

/**
 * Начало последнего хода: хода (`inputCommandId`) у самого нового блока, от первого блока этого хода.
 * Фоновая работа, разбудившая сессию, получает ход последней команды, так что границы хода едины для всех.
 */
export function latestTurnStart(blocks: Iterable<BlockModel>): number | null {
	let newest: BlockModel | null = null;
	const list: BlockModel[] = [];
	for (const block of blocks) {
		if (block.inputCommandId === null) continue;
		list.push(block);
		if (!newest || BigInt(block.createdSeq) > BigInt(newest.createdSeq)) newest = block;
	}
	if (!newest) return null;
	const run = newest.inputCommandId;
	let start = Infinity;
	for (const block of list) if (block.inputCommandId === run) start = Math.min(start, block.startedAt ?? block.createdAt);
	return start;
}

export interface DelegationGroups {
	/** Работающие, затем остальные из последнего хода. */
	shown: DelegationNode[];
	/** Более ранние, в том числе без известного итога, новые сверху. */
	older: DelegationNode[];
	/** Сколько из `older` оборвано или упало. */
	interrupted: number;
}

const stamp = (value: string | null): number => (value ? Date.parse(value) : 0);
const endOf = (node: DelegationNode): number => stamp(node.finished_at ?? node.started_at);

export function groupDelegation(nodes: readonly DelegationNode[], turnStart: number | null): DelegationGroups {
	const running = nodes.filter(isRunning).sort((a, b) => stamp(a.started_at) - stamp(b.started_at));
	const done = nodes.filter((node) => !isRunning(node));
	const fresh = (node: DelegationNode): boolean => turnStart !== null && endOf(node) >= turnStart;
	const recent = done.filter(fresh).sort((a, b) => stamp(a.started_at) - stamp(b.started_at));
	const older = done.filter((node) => !fresh(node)).sort((a, b) => endOf(b) - endOf(a));
	return { shown: [...running, ...recent], older, interrupted: interruptedCount(older) };
}

export function laneBlocks(blocks: Iterable<BlockModel>, rootBlockId: string): BlockModel[] {
	const list = [...blocks];
	const children = new Map<string, BlockModel[]>();
	for (const block of list) {
		if (!block.parentId) continue;
		const bucket = children.get(block.parentId) ?? [];
		bucket.push(block);
		children.set(block.parentId, bucket);
	}
	const root = list.find((block) => block.id === rootBlockId);
	if (!root) return [];
	const out: BlockModel[] = [];
	const walk = (block: BlockModel): void => {
		out.push(block);
		for (const child of children.get(block.id) ?? []) walk(child);
	};
	walk(root);
	return out;
}

const VERBS: Record<string, string> = {
	Read: 'Читает',
	Grep: 'Ищет',
	Glob: 'Ищет',
	Bash: 'Выполняет',
	Edit: 'Правит',
	Write: 'Правит',
	Agent: 'Делегирует'
};

export function subagentVerb(toolName: string | null): string {
	if (!toolName) return 'Работает';
	return VERBS[toolName] ?? 'Работает';
}
