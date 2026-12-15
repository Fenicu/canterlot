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
		onopenQueue,
		onpressstart = undefined,
		// Локальные отказы полосы очереди одной фразой-счётчиком: ряд показывает предупреждение,
		// не зная ни текстов сообщений, ни самих пометок.
		localProblem = null
	}: {
		chat: ChatStore;
		onopenTodo: () => void;
		onopenPlan: () => void;
		onopenQueue: () => void;
		// Начало нажатия по ряду: экран чата держит поле развёрнутым до отпускания,
		// иначе потеря фокуса складывает поле под пальцем (см. ChatScreen).
		onpressstart?: () => void;
		localProblem?: string | null;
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

	const queueProblem = $derived([queue.problem, localProblem].filter((part): part is string => Boolean(part)).join(' · ') || null);
	const queueLabel = $derived.by(() => {
		const base = `Очередь сообщений: ${pendingCountLabel(queue.total)}`;
		return queueProblem ? `${base}. ${queueProblem[0]!.toUpperCase()}${queueProblem.slice(1)}` : base;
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
	<!-- Один ряд над полем ввода: у каждого раздела своя зона касания, пустой раздел места не занимает.
	     Отступ по краям держит внешняя обёртка: правило ширины экрана чата шире полей ряда.
	     Обработчик нажатия на обёртке только держит размер поля до отпускания: интерактивны кнопки внутри. -->
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div class="dock" data-role="mobile-chat-dock" onpointerdown={onpressstart}>
		<div class="dock-surface">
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
				<span class="seg-icon plan-icon" aria-hidden="true"><Icon name="doc" /></span>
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
				data-problem={queueProblem ? 'true' : undefined}
				aria-label={queueLabel}
				onclick={onopenQueue}
			>
				<span class="seg-icon queue-icon" aria-hidden="true"><Icon name="clock" /></span>
				{#if queueProblem}<span class="warn" aria-hidden="true"><Icon name="warning" /></span>{/if}
				<span class="word">Очередь</span>
				<span class="badge">{queue.total}</span>
			</button>
		{/if}
		</div>
	</div>
{/if}

<style>
	/* Геометрия ряда: поля экрана — обёртке, поверхность пилюли — вложенному ряду. */
	.dock {
		padding: var(--s2) var(--gutter) var(--s0);
		box-sizing: border-box;
		container-type: inline-size;
	}
	/* Иконки плана и очереди — различители узкого ряда: на нормальной ширине их нет, слово читается. */
	.seg-icon {
		display: none;
		flex: none;
		color: var(--secondary);
	}
	/* Высота цели касания, строки не переносятся: счётчики не должны стоить ленте высоту. */
	.dock-surface {
		display: flex;
		flex-wrap: nowrap;
		white-space: nowrap;
		align-items: stretch;
		gap: var(--s2);
		padding: var(--s0);
		border-radius: var(--radius-pill);
		background: var(--surface);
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
		/* Разделитель отделяет счётчик от слова или значка: в узком ряду это единственный текст зоны. */
		padding-inline-start: var(--s3);
		border-inline-start: var(--s1) solid var(--line);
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
		transition: transform var(--duration-enter) var(--ease-release);
	}
	/* Новая очередь подхватывает движение стрелки. Цель и цифры при обновлении стоят. */
	@starting-style {
		.badge { transform: translateY(var(--shift-enter)) scale(.72); }
	}
	.seg[data-problem='true'] .badge {
		background: var(--danger-soft);
		color: var(--danger);
	}
	.seg[data-problem='true'] .warn {
		color: var(--danger);
	}
	/* Узкий ряд (окно 288, крупный корневой шрифт): слова не режутся посреди буквы —
	   остаются значок, разделитель и счётчик; полное имя по-прежнему в доступном названии.
	   Предупреждение в узком виде заменяет значок раздела, цвет счётчика тон не теряет.
	   Блок стоит в конце: правила выше задают display, и равная специфичность решает порядком. */
	@container (max-width: 20rem) {
		.word {
			display: none;
		}
		.seg-icon {
			display: inline-flex;
		}
		.warn {
			display: none;
		}
	}
</style>
