<script lang="ts">
	import { onMount } from 'svelte';
	import { resolve } from '$app/paths';
	import { delegation } from '#lib/api/client.js';
	import { catalogModelName } from '#lib/format/modelResolution.js';
	import { fmt } from '#lib/format/ru.js';
	import type { Runtime } from '#lib/app/runtime.js';
	import { getRuntime } from '#lib/app/runtime.js';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';
	import { browserRuntime } from '#lib/app/browser.js';
	import { readListPage } from '#lib/screens/sessions/listPage.js';
	import { activityLine, type Activity } from '#lib/screens/sessions/activityText.js';
	import type { ListRow } from '#lib/stores/list.svelte.js';
	import { groupDelegation, latestTurnStart, subagentVerb, unknownOutcome, type DelegationNode } from '#lib/stores/delegation.js';
	import { isMainAgent, nodeStatus, STATUS_TONE, STATUS_WORD, toolTitle } from '#lib/timeline/present.js';
	import Icon from '#lib/ui/Icon.svelte';
	import { branchGrow } from '#lib/ui/fold.js';
	import { managedAvailable, pendingLaunches, recoveredNodes } from './delegationNodes';
	import DelegationAnswer from './DelegationAnswer.svelte';
	import DelegationJobs from './DelegationJobs.svelte';
	import { spawnApprovalSummary, spawnApprovalView } from '#lib/requests/spawnApprovalView.js';
	import StageTrack from '#lib/ui/StageTrack.svelte';
	import { QUEUE_STAGES, endedLabel, itemGoLine, itemReason, itemTarget, itemTitle, stageIndex, type QueueItem } from '#lib/routing/queue.js';
	import { catalogTitles } from '#lib/routing/decision.js';
	import { routingTitles } from '#lib/routing/titles.svelte.js';

	let {
		chat,
		selected = null,
		onselect,
		onnavigate,
		href
	}: {
		chat: ChatStore;
		selected?: string | null;
		onnavigate?: () => void;
		/** Выбор узла на месте: панель стола раскрывает его линию рядом. */
		onselect?: (blockId: string) => void;
		/** Ссылка на линию узла: на телефоне линия открывается отдельным экраном. */
		href?: (blockId: string) => string;
	} = $props();

	let serverNodes = $state<DelegationNode[]>([]);
	// Дерево, собранное при открытии, стоит сразу; ветки, пришедшие после, вырастают из своей связи.
	let loaded = $state(false);
	let historyFailed = $state(false);
	let expanded = $state(false);
	let sessionsExpanded = $state(false);
	const listId = $props.id();

	let runtime = $state<Runtime | null>(null);
	try {
		runtime = getRuntime();
	} catch {
		runtime = null;
	}

	const nodes = $derived(recoveredNodes(chat, serverNodes));
	const groups = $derived(groupDelegation(nodes, latestTurnStart(chat.blocks.values())));
	const sessionTitle = $derived((chat.detail?.title as string) || 'Сессия');
	const olderLabel = $derived(`Ранее · ${groups.older.length}${groups.interrupted > 0 ? `, прервано ${groups.interrupted}` : ''}`);

	// Делегированные сессии живут в общем списке и обновляются его событиями.
	const managed = $derived(managedAvailable(chat));
	const approvals = $derived(managed ? pendingLaunches(chat) : []);
	const sessions = $derived(
		managed && runtime ? [...runtime.list.items.values()].filter((row) =>
			row.parent_id === chat.id && !row.side_of && !row.trashed_at
		) : []
	);
	const moreChildren = $derived(managed && runtime?.list.truncated && runtime.list.needsPage({ children: chat.id }));
	let loadingChildren = $state(false);
	let childrenFailed = $state(false);
	async function loadChildren() {
		if (!runtime || loadingChildren) return;
		loadingChildren = true;
		childrenFailed = false;
		try {
			await runtime.list.loadMore({ children: chat.id }, readListPage);
		} catch {
			childrenFailed = true;
		} finally {
			loadingChildren = false;
		}
	}
	const sessionDone = (row: ListRow): boolean =>
		row.activity.state === 'stopped' || row.activity.state === 'failed';
	const shownSessions = $derived(
		sessions.filter((row) => !sessionDone(row)).sort((a, b) => a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id))
	);
	const olderSessions = $derived(
		sessions
			.filter(sessionDone)
			.sort((a, b) => (b.last_activity_at ?? b.created_at).localeCompare(a.last_activity_at ?? a.created_at))
	);
	const sessionsLabel = $derived(`Завершённые сессии · ${olderSessions.length}`);
	const modelTitles = $derived(catalogTitles(runtime?.machines.items.values() ?? []));
	// Модели называет каталог той машины, на которой идёт сессия: у каждой он свой.
	const chatMachineId = $derived((chat.detail as { machine?: { id?: string } } | null)?.machine?.id ?? '');
	const chatMachine = $derived(runtime && chatMachineId ? (runtime.machines.items.get(chatMachineId) ?? null) : null);
	const chatHarness = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
	const sessionModel = (row: ListRow): string =>
		catalogModelName(row.harness.id, row.model, runtime?.machines.items.get(row.machine.id));
	$effect(() => {
		if (managed && chat.spawnQueue.some((item) => item.parent_id === chat.id && item.task_type)) routingTitles.ensure(runtime?.list.routingRevision ?? null);
	});
	// Элемент очереди — бледный узел, пока не появилась его сессия: тогда вырастает настоящий узел.
	const queued = $derived(
		managed ? chat.spawnQueue.filter((item) => item.parent_id === chat.id && (
			item.state === 'queued' || item.state === 'starting' || endedLabel(item) ||
			(item.state === 'started' && !sessions.some((row) => row.id === item.child_id))
		)) : []
	);

	onMount(async () => {
		try {
			runtime ??= await browserRuntime();
		} catch {
			// список недоступен: остаются узлы живой ленты
		}
	});

	// После разрыва мог прийти итог вызова, которого уже нет в окне ленты.
	const connected = $derived(chat.status === 'live');
	$effect(() => {
		void connected;
		const id = chat.id;
		let current = true;
		void delegation(id).then(({ data }) => {
			if (!current) return;
			serverNodes = data.map((node) => ({
				...node,
				tool_name: node.tool_name ?? null,
				task: node.task ?? null,
				subagent: node.subagent ?? null,
				parent_block_id: node.parent_block_id ?? null,
				finished_at: node.finished_at ?? null
			}));
			historyFailed = false;
		}).catch(() => {
			if (current) historyFailed = true;
		}).finally(() => {
			if (current) loaded = true;
		});
		return () => { current = false; };
	});

	function verb(node: DelegationNode): string {
		if (node.state === 'launch_failed') return 'Ошибка запуска';
		if (unknownOutcome(node)) return 'Итог неизвестен';
		const status = nodeStatus(node.state);
		if (status === 'running' && node.tool_name && node.tool_name !== 'Agent' && node.tool_name !== 'Task') return subagentVerb(node.tool_name);
		return STATUS_WORD[status];
	}

	const tone = (node: DelegationNode): string =>
		unknownOutcome(node) ? 'muted' : node.state === 'launch_failed' ? 'danger' : STATUS_TONE[nodeStatus(node.state)];

	function sessionLine(row: ListRow): { text: string; tone: string } {
		if (row.activity.state === 'idle' && row.queue?.queued > 0) return { text: 'Ввод в очереди', tone: 'muted' };
		const line = activityLine(row.activity as Activity, { now: Date.now() });
		return { text: line.text, tone: line.tone === 'default' ? 'muted' : line.tone };
	}

	function workedMs(node: DelegationNode): number | null {
		if (!node.finished_at) return null;
		const start = Date.parse(node.started_at);
		const end = Date.parse(node.finished_at);
		return Number.isFinite(start) && Number.isFinite(end) && end >= start ? end - start : null;
	}

	function workedSession(row: ListRow): string | null {
		return row.working_ms && row.working_ms > 0 ? `работала ${fmt.durationCoarse(row.working_ms)}` : null;
	}
</script>

{#snippet row(node: DelegationNode)}
	{#snippet body()}
		{@const active = workedMs(node)}
		<span class="branch">└</span>
		<span class="grow node-info">
			<span class="subagent-name">{node.subagent && !isMainAgent(node.subagent.name) ? node.subagent.name : 'Субагент'}</span>
			{#if node.subagent?.model}
				<span class="subagent-model">· {catalogModelName(chatHarness, node.subagent.model, chatMachine)}</span>
			{/if}
			{#if node.task}
				<small class="node-task"> · {toolTitle({ toolName: node.tool_name, summary: node.task }).argument}</small>
			{/if}
		</span>
		{#if active !== null}
			<span class="worked" data-worked={node.block_id} title="Активное время">{fmt.durationCoarse(active)}</span>
		{/if}
		<span class={tone(node)}>{verb(node)}</span>
	{/snippet}
	{#if href}
		<!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
		<a class="tree-node" href={href(node.block_id)}>{@render body()}</a>
	{:else}
		<button type="button" class="tree-node" class:active={selected === node.block_id} onclick={() => onselect?.(node.block_id)}>{@render body()}</button>
	{/if}
{/snippet}

{#snippet sessionRow(row: ListRow)}
	<!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
	<a class="tree-node" href={resolve(`/c/${row.id}` as '/')} onclick={onnavigate}>
		<span class="branch">└</span>
		<span class="grow node-info session-info">
			<span class="session-name">{row.title || 'Сессия'}</span>
			{#if row.preview}<small class="node-task">Последний ответ: {row.preview}</small>{/if}
			<small class="node-task">{[sessionModel(row), workedSession(row)].filter(Boolean).join(' · ')}</small>
		</span>
		<span class={sessionLine(row).tone}>{sessionLine(row).text}</span>
	</a>
	{#if row.activity.state === 'idle' || sessionDone(row)}
		{#key row.last_activity_at}
			<DelegationAnswer childId={row.id} {onnavigate} />
		{/key}
	{/if}
{/snippet}

{#snippet queueRow(item: QueueItem)}
	<div class="tree-node queue-node">
		<span class="branch">└</span>
		<span class="grow node-info session-info">
			<span class="session-name">{itemTitle(item)}</span>
			{#if endedLabel(item)}
				<small class="warning">{endedLabel(item)}</small>
			{:else if item.state === 'started'}
				<small class="muted">Создана · сессии нет в списке</small>
			{:else}
				<small class="node-task queue-reason">{[QUEUE_STAGES[stageIndex(item)]?.label, itemTarget(item, (key) => routingTitles.title(key), modelTitles), itemGoLine(item), itemReason(item)].filter(Boolean).join(' · ')}</small>
				<StageTrack stages={QUEUE_STAGES} index={stageIndex(item)} form="compact" label="Запуск из очереди" />
			{/if}
		</span>
	</div>
{/snippet}

<div class="tree">
	<div class="tree-root">{sessionTitle}</div>

	{#if historyFailed}
		<span class="muted" role="status">Не удалось обновить историю субагентов</span>
	{/if}
	{#if nodes.length > 0}
		<div class="tree-root">Субагенты · только наблюдение</div>
	{/if}
	{#key loaded}
	{#each groups.shown as node (node.block_id)}
		<div class="sprout" data-node={node.block_id} in:branchGrow>{@render row(node)}</div>
	{/each}
	{/key}

	{#if groups.older.length > 0}
		<button type="button" class="tree-node older-toggle" aria-expanded={expanded} aria-controls={listId} onclick={() => (expanded = !expanded)}>
			<span class="grow" class:warning={groups.interrupted > 0}>{olderLabel}</span>
			<span class="chevron"><Icon name="chevron" /></span>
		</button>
		{#if expanded}
			<div class="older" id={listId}>
				{#each groups.older as node (node.block_id)}
					{@render row(node)}
				{/each}
			</div>
		{/if}
	{/if}

	{#if sessions.length > 0 || queued.length > 0 || approvals.length > 0}
		<div class="tree-root sessions-title">Дочерние сессии</div>
		{#each approvals as approval (approval.id)}
			<div class="tree-node queue-node" data-approval={approval.id}>
				<span class="grow session-info">
					<span class="warning">{approval.state === 'sending' ? 'Решение отправляется' : 'Ждёт одобрения запуска'}</span>
					<small class="muted">{spawnApprovalSummary(spawnApprovalView(approval.payload))} · Решение в чате</small>
				</span>
			</div>
		{/each}
		{#each shownSessions as row (row.id)}
			<div class="sprout" data-node={row.id} in:branchGrow>{@render sessionRow(row)}</div>
		{/each}
		{#each queued as item (item.id)}
			<div class="sprout" data-queue-node={item.id} data-state={item.state} in:branchGrow out:branchGrow>{@render queueRow(item)}</div>
		{/each}
		{#if olderSessions.length > 0}
			<button type="button" class="tree-node older-toggle" aria-expanded={sessionsExpanded} onclick={() => (sessionsExpanded = !sessionsExpanded)}>
				<span class="grow">{sessionsLabel}</span>
				<span class="chevron"><Icon name="chevron" /></span>
			</button>
			{#if sessionsExpanded}
				<div class="older">
					{#each olderSessions as row (row.id)}
						{@render sessionRow(row)}
					{/each}
				</div>
			{/if}
		{/if}
	{/if}
	{#if moreChildren}
		{#if childrenFailed}<span class="muted" role="alert">Не удалось загрузить дочерние сессии</span>{/if}
		<button type="button" class="tree-node" aria-busy={loadingChildren} onclick={() => void loadChildren()}>
			{loadingChildren ? 'Загружаю…' : 'Показать ещё сессии'}
		</button>
	{/if}
	{#if managed && runtime}
		<DelegationJobs {runtime} {chat} {onnavigate} />
	{/if}
</div>

<style>
	.tree {
		display: flex;
		flex-direction: column;
		gap: var(--s2);
		padding: var(--s4) var(--s3);
		border-radius: var(--radius-card);
		background: var(--surface);
	}
	.sprout {
		display: flex;
		flex-direction: column;
	}
	.tree-root {
		padding: var(--s1) var(--s3);
		font-size: var(--fs-meta);
		font-weight: var(--weight-medium);
	}
	.sessions-title {
		margin-top: var(--s2);
	}
	.tree-node {
		display: flex;
		align-items: center;
		gap: var(--s3);
		min-height: var(--target);
		padding: var(--s2) var(--s5);
		border-radius: var(--radius-pill);
		background: var(--transparent);
		color: var(--text);
		font-size: var(--fs-meta);
		text-align: left;
		text-decoration: none;
	}
	.tree-node.active {
		background: var(--selected);
	}
	.older-toggle {
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	.older-toggle .warning {
		font-size: var(--fs-sm);
	}
	.chevron {
		display: flex;
		color: var(--muted);
		transition: transform var(--duration-fast) var(--ease);
	}
	.chevron :global(svg) {
		width: var(--icon-small);
		height: var(--icon-small);
	}
	.older-toggle[aria-expanded='true'] .chevron {
		transform: rotate(90deg);
	}
	.older {
		display: flex;
		flex-direction: column;
		gap: var(--s2);
		animation: older-enter var(--duration-enter) var(--ease-enter);
	}
	@keyframes older-enter {
		from {
			opacity: 0;
			transform: translateY(calc(-1 * var(--shift-enter)));
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	.grow {
		flex: 1;
		min-width: 0;
	}
	.branch {
		color: var(--accent-link);
		font-family: var(--font-mono);
	}
	.node-info {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.subagent-model,
	.node-task {
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	.worked {
		color: var(--muted);
		font-size: var(--fs-sm);
		font-variant-numeric: tabular-nums;
		white-space: nowrap;
	}
	.session-info {
		display: flex;
		flex-direction: column;
		gap: var(--s1);
		white-space: normal;
	}
	/* Узел очереди бледный: приглушённый текст и дорожка этапов, сессии ещё нет. */
	.queue-node {
		color: var(--secondary);
	}
	.queue-node .branch {
		color: var(--muted);
	}
	.queue-reason {
		white-space: normal;
		overflow-wrap: anywhere;
	}
	.session-name,
	.session-info .node-task:not(.queue-reason) {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.accent {
		color: var(--accent-link);
		font-size: var(--fs-sm);
	}
	.warning {
		color: var(--warning);
		font-size: var(--fs-sm);
	}
	.danger {
		color: var(--danger);
		font-size: var(--fs-sm);
	}
	.muted {
		color: var(--muted);
		font-size: var(--fs-sm);
	}
</style>
