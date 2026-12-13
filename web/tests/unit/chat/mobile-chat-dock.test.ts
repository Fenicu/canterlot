import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import type { TodoList, TodoStatus } from '#lib/stores/todos.svelte.js';
import type { PlanTask, PlanTaskState } from '#lib/stores/plan.svelte.js';
import { localPendingProblem, pendingSummary } from '#lib/timeline/pendingSummary.js';

let tasks: PlanTask[] = [];
vi.mock('#lib/app/runtime.js', () => ({
	getRuntime: () => ({
		list: { plan: { of: () => tasks } },
		journal: { ops: new Map() }
	})
}));

const { default: MobileChatDock } = await import('#lib/screens/chat/MobileChatDock.svelte');

let serial = 0;
function task(state: PlanTaskState, title?: string): PlanTask {
	serial += 1;
	return {
		id: `t${serial}`,
		orchestrator_id: 'o',
		number: serial,
		title: title ?? `Задача ${serial}`,
		note: null,
		blocker: null,
		findings: [],
		state,
		executor_id: null,
		attempts: 0,
		created_at: '2026-11-08T10:00:00.000Z',
		updated_at: '2026-11-08T10:00:00.000Z',
		revision: 1,
		archived: false
	} as PlanTask;
}

function todoList(items: [string, TodoStatus][]): TodoList {
	return { lane_block_id: null, revision: 1, omitted: 0, items: items.map(([text, status]) => ({ text, status })) };
}

function queued(key: string, text: string, state = 'queued') {
	return { key, id: `input-${key}`, text, attachments: [], state, revision: 1, cancelRequested: false };
}

function scheduledJob(id: string, state: string, text: string) {
	return {
		id,
		conversation_id: 'conv-1',
		run_at: '2026-10-30T12:00:00.000Z',
		content: [{ type: 'text', text }],
		attachment_ids: [],
		state,
		input_id: null,
		attempts: 1
	};
}

function chatWith(opts: {
	todos?: [string, TodoStatus][];
	items?: ReturnType<typeof queued>[];
	scheduled?: ReturnType<typeof scheduledJob>[];
}): ChatStore {
	const list = todoList(opts.todos ?? []);
	return {
		id: 'conv-1',
		todos: { lane: () => list },
		strip: () => opts.items ?? [],
		scheduled: opts.scheduled ?? []
	} as unknown as ChatStore;
}

describe('chat/MobileChatDock', () => {
	let instance: ReturnType<typeof mount> | undefined;

	afterEach(() => {
		if (instance) void unmount(instance);
		instance = undefined;
		document.body.textContent = '';
		serial = 0;
		tasks = [];
	});

	function show(
		chat: ChatStore,
		callbacks?: { todo?: () => void; plan?: () => void; queue?: () => void },
		localProblem?: string | null
	): HTMLElement {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instance = mount(MobileChatDock, {
			target,
			props: {
				chat,
				onopenTodo: callbacks?.todo ?? vi.fn(),
				onopenPlan: callbacks?.plan ?? vi.fn(),
				onopenQueue: callbacks?.queue ?? vi.fn(),
				localProblem: localProblem ?? null
			}
		});
		flushSync();
		return target;
	}

	const seg = (target: HTMLElement, name: string) =>
		target.querySelector<HTMLButtonElement>(`[data-dock="${name}"]`);

	it('three_sections_one_row_each_with_own_action_and_accessible_name', () => {
		// План 168/206 с заблокированной задачей: полоса появляется по существующим правилам planStrip.
		tasks = [
			...Array.from({ length: 168 }, () => task('done')),
			...Array.from({ length: 37 }, () => task('waiting')),
			task('blocked', 'Ждёт гейта')
		];
		const onTodo = vi.fn();
		const onPlan = vi.fn();
		const onQueue = vi.fn();
		const target = show(
			chatWith({
				todos: [
					['Схема', 'completed'],
					['Манифест', 'in_progress'],
					['Отчёт', 'pending']
				],
				items: [queued('a', 'первое'), queued('b', 'второе')],
				scheduled: [scheduledJob('s1', 'pending', 'позже')]
			}),
			{ todo: onTodo, plan: onPlan, queue: onQueue }
		);

		const dock = target.querySelector<HTMLElement>('[data-role="mobile-chat-dock"]')!;
		expect(dock).not.toBeNull();
		expect(dock.querySelectorAll('button')).toHaveLength(3);
		// Внешняя обёртка задаёт полевой отступ, поверхность ряда — внутри неё:
		// правило ширины экрана чата не должно делать пилюлю от края до края.
		const surface = dock.querySelector<HTMLElement>(':scope > .dock-surface')!;
		expect(surface).not.toBeNull();
		expect(surface.querySelectorAll('button')).toHaveLength(3);

		const todo = seg(target, 'todo')!;
		expect(todo.textContent).toContain('Задачи');
		expect(todo.textContent).toContain('1/3');
		expect(todo.getAttribute('aria-label')).toContain('готово 1 из 3');
		expect(todo.getAttribute('aria-label')).toContain('Манифест');

		const plan = seg(target, 'plan')!;
		expect(plan.textContent).toContain('План');
		expect(plan.textContent).toContain('168/206');
		expect(plan.dataset.tone).toBe('warning');
		expect(plan.getAttribute('aria-label')).toContain('заблокирована');
		expect(plan.getAttribute('aria-label')).toContain('Ждёт гейта');

		const queue = seg(target, 'queue')!;
		expect(queue.textContent).toContain('Очередь');
		expect(queue.textContent).toContain('3');
		expect(queue.getAttribute('aria-label')).toContain('3');

		todo.click();
		plan.click();
		queue.click();
		expect(onTodo).toHaveBeenCalledOnce();
		expect(onPlan).toHaveBeenCalledOnce();
		expect(onQueue).toHaveBeenCalledOnce();
	});

	it('nothing_to_show_renders_no_row_at_all', () => {
		tasks = [task('done'), task('waiting')];
		const target = show(chatWith({}));
		expect(target.querySelector('[data-role="mobile-chat-dock"]')).toBeNull();
		expect(target.textContent.trim()).toBe('');
	});

	it('only_available_sections_take_space', () => {
		tasks = [task('in_progress'), task('done')];
		const target = show(chatWith({ items: [queued('a', 'одно')] }));
		expect(seg(target, 'todo')).toBeNull();
		expect(seg(target, 'plan')).toBeNull();
		expect(seg(target, 'queue')!.textContent).toContain('1');
		expect(target.querySelectorAll('button')).toHaveLength(1);
	});

	it('local_queue_problem_warns_without_leaking_message_text', () => {
		tasks = [];
		const target = show(
			chatWith({ items: [queued('a', 'секретный текст сообщения')] }),
			undefined,
			'отмена не удалась: 1'
		);
		const queue = seg(target, 'queue')!;
		expect(queue.dataset.problem).toBe('true');
		expect(queue.getAttribute('aria-label')?.toLowerCase()).toContain('отмена не удалась: 1');
		expect(queue.getAttribute('aria-label')).not.toContain('секретный текст');
		expect(queue.textContent).not.toContain('секретный текст');
		// Высота ряда не растёт: предупреждение — иконка в той же зоне, без отдельного текста.
		expect(queue.querySelector('.warn')).not.toBeNull();
	});

	it('failed_and_unknown_are_visible_on_the_collapsed_counter', () => {
		tasks = [];
		const target = show(
			chatWith({
				items: [queued('a', 'загадка', 'unknown')],
				scheduled: [scheduledJob('f1', 'failed', 'не ушло')]
			})
		);
		const queue = seg(target, 'queue')!;
		expect(queue.dataset.problem).toBe('true');
		expect(queue.getAttribute('aria-label')?.toLowerCase()).toContain('не отправлено');
		expect(queue.getAttribute('aria-label')?.toLowerCase()).toContain('неизвестно');
		// Счётчик точный: отложенное pending тоже считается сообщением очереди.
		expect(queue.textContent).toContain('2');
	});
});

describe('timeline/pendingSummary', () => {
	it('counts_scheduled_and_failed_with_queue_items', () => {
		const chat = {
			strip: () => [queued('a', 'первое')],
			scheduled: [scheduledJob('s', 'pending', 'позже'), scheduledJob('f', 'failed', 'нет'), scheduledJob('x', 'fired', 'ушло')]
		} as unknown as Parameters<typeof pendingSummary>[0];
		const summary = pendingSummary(chat);
		expect(summary.total).toBe(3);
		expect(summary.scheduled).toHaveLength(1);
		expect(summary.failed).toHaveLength(1);
		expect(summary.problem?.toLowerCase()).toContain('не отправлено');
	});
});

describe('timeline/localPendingProblem', () => {
	const base = {
		cancelNotes: {} as Record<string, string>,
		lost: {} as Record<string, boolean>,
		steerNotes: {} as Record<string, string | null>,
		steered: {} as Record<string, boolean>,
		notes: {} as Record<string, string>
	};

	it('counts_only_rows_still_present_and_clears_after_departure', () => {
		const state = { ...base, cancelNotes: { a: 'Нет связи, отмена не отправлена' }, lost: { ghost: true } };
		const present = [queued('a', 'первое')] as unknown as Parameters<typeof localPendingProblem>[0];
		expect(localPendingProblem(present, [], state)).toContain('отмена не удалась: 1');
		// Строка ушла из очереди: её старые пометки предупреждением не висят.
		expect(localPendingProblem([] as never, [], state)).toBeNull();
	});

	it('counts_lost_and_steer_returned_but_not_resolved_steer', () => {
		const returned = [queued('a', 'первое')] as unknown as Parameters<typeof localPendingProblem>[0];
		(returned[0] as { steer?: string }).steer = 'returned';
		const problem = localPendingProblem(returned, [], {
			...base,
			lost: { b: true },
			steerNotes: { a: 'Нет связи с хабом, повторите' }
		});
		// Одна строка — одно предупреждение: «вернулось» и подпись отказа не суммируются дважды.
		expect(problem).toContain('влить не удалось: 1');
		expect(localPendingProblem(returned, [], { ...base, steered: { a: true } })).toBeNull();
	});
});
