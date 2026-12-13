<script lang="ts">
	import { getRuntime, type Runtime } from '#lib/app/runtime.js';
	import { planStrip } from '#lib/screens/plan/planText.js';
	import { pendingCountLabel, pendingSummary } from '#lib/timeline/pendingSummary.js';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import { TODO_STATUS_LABEL, todoView } from './todo';

	let {
		chat,
		onopenTodo,
		onopenPlan,
		onopenQueue
	}: {
		chat: ChatStore;
		onopenTodo: () => void;
		onopenPlan: () => void;
		onopenQueue: () => void;
	} = $props();

	let runtime: Runtime | null = null;
	try {
		runtime = getRuntime();
	} catch {
		runtime = null;
	}

	// Источники те же, что у обычных полос: задачи хода, полоса плана и очередь сообщений.
	const todos = $derived(chat.todos.lane(null));
	const todo = $derived(todos && todos.items.length > 0 ? todoView(todos) : null);
	const plan = $derived(planStrip(runtime?.list.plan.of(chat.id) ?? []));
	const queue = $derived(pendingSummary(chat, runtime?.journal.ops));

	const queueLabel = $derived.by(() => {
		const base = `Очередь сообщений: ${pendingCountLabel(queue.total)}`;
		return queue.problem ? `${base}. ${queue.problem[0]!.toUpperCase()}${queue.problem.slice(1)}` : base;
	});
	const todoLabel = $derived(
		todo
			? `Задачи агента: готово ${todo.done} из ${todo.total}. ${TODO_STATUS_LABEL[todo.headlineStatus]}: ${todo.headline}`
			: ''
	);
	const planLabel = $derived(
		plan
			? `${plan.text}. Готово ${plan.done} из ${plan.total}. ${plan.current.word}: #${plan.current.number} ${plan.current.title}`
			: ''
	);
</script>

{#if todo || plan || queue.total > 0}
	<!-- Один ряд над полем ввода: у каждого раздела своя зона касания, пустой раздел места не занимает. -->
	<div class="dock" data-role="mobile-chat-dock">
		{#if todo}
			<button
				type="button"
				class="seg"
				data-dock="todo"
				aria-label={todoLabel}
				onclick={onopenTodo}
			>
				<Icon name="list" />
				<span class="word">Задачи</span>
				<span class="count">{todo.done}/{todo.total}</span>
			</button>
		{/if}
		{#if plan}
			<button
				type="button"
				class="seg"
				data-dock="plan"
				data-tone={plan.tone}
				aria-label={planLabel}
				title={plan.text}
				onclick={onopenPlan}
			>
				{#if plan.tone === 'warning'}<span class="warn" aria-hidden="true"><Icon name="warning" /></span>{/if}
				<span class="word">План</span>
				<span class="count">{plan.done}/{plan.total}</span>
			</button>
		{/if}
		{#if queue.total > 0}
			<button
				type="button"
				class="seg"
				data-dock="queue"
				data-problem={queue.problem ? 'true' : undefined}
				aria-label={queueLabel}
				onclick={onopenQueue}
			>
				{#if queue.problem}<span class="warn" aria-hidden="true"><Icon name="warning" /></span>{/if}
				<span class="word">Очередь</span>
				<span class="badge">{queue.total}</span>
			</button>
		{/if}
	</div>
{/if}

<style>
	/* Высота цели касания, строки не переносятся: счётчики не должны стоить ленте высоту. */
	.dock {
		display: flex;
		flex-wrap: nowrap;
		white-space: nowrap;
		align-items: stretch;
		gap: var(--s2);
		margin: var(--s2) var(--gutter) var(--s0);
		padding: var(--s0);
		border-radius: var(--radius-pill);
		background: var(--surface);
		box-sizing: border-box;
	}
	.seg {
		display: flex;
		flex: 1 1 auto;
		align-items: center;
		justify-content: center;
		gap: var(--s3);
		min-width: var(--s0);
		min-height: var(--target);
		padding-inline: var(--s3);
		border: var(--s0);
		border-radius: var(--radius-pill);
		background: var(--transparent);
		color: var(--secondary);
		font-size: var(--fs-sm);
		white-space: nowrap;
	}
	.seg:focus-visible {
		outline: var(--focus-width) solid var(--accent);
		outline-offset: calc(var(--focus-width) * -1);
	}
	@media (hover: hover) and (pointer: fine) {
		.seg:hover {
			background: var(--hover);
		}
	}
	.seg :global(svg) {
		width: var(--icon-small);
		height: var(--icon-small);
		flex: none;
	}
	.word {
		min-width: var(--s0);
		overflow: hidden;
		text-overflow: ellipsis;
		color: var(--text);
	}
	.count {
		flex: none;
		color: var(--accent-link);
		font-variant-numeric: tabular-nums;
	}
	.seg[data-tone='warning'] .count {
		color: var(--warning);
	}
	.warn {
		display: inline-flex;
		flex: none;
		color: var(--warning);
	}
	.warn :global(svg) {
		width: var(--icon-small);
		height: var(--icon-small);
	}
	.badge {
		flex: none;
		min-width: calc(var(--target) - var(--s6));
		padding-inline: var(--s3);
		border-radius: var(--radius-pill);
		background: var(--accent-soft);
		color: var(--accent-link);
		font-weight: var(--weight-medium);
		font-variant-numeric: tabular-nums;
		text-align: center;
		white-space: nowrap;
	}
	.seg[data-problem='true'] .badge {
		background: var(--danger-soft);
		color: var(--danger);
	}
	.seg[data-problem='true'] .warn {
		color: var(--danger);
	}
</style>
