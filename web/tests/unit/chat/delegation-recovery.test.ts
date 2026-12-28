import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { ListStore, type ListRow } from '#lib/stores/list.svelte.js';
import { MachinesStore } from '#lib/stores/machines.svelte.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import { BlockModel } from '#lib/stores/blocks.js';
import { hasMirroredSubagent } from '#lib/screens/chat/delegationNodes.js';
import type { JobView } from '#lib/jobs/model.js';

const { history, jobs, delegation, children } = vi.hoisted(() => ({
	children: vi.fn(), history: vi.fn(), jobs: vi.fn(), delegation: vi.fn(async () => ({ data: [] }))
}));
vi.mock('#lib/api/client.js', async (original) => ({
	...(await original<typeof import('#lib/api/client.js')>()),
	listConversations: children, listJobs: jobs, conversationHistory: history, delegation
}));
vi.mock('$app/paths', () => ({ resolve: (path: string) => path }));
vi.mock('#lib/app/browser.js', () => ({ browserRuntime: vi.fn() }));
vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => runtime }));
vi.mock('#lib/ui/fold.js', () => ({ branchGrow: () => ({}) }));

function child(id: string, state: string, parent_id = 'parent') {
	return {
		id, title: 'Проверка', parent_id, activity: { state }, created_at: '2026-01-01',
		harness: { id: 'pi' }, model: 'small', machine: { id: 'a' }, queue: { queued: 0 }
	};
}
const rows = new SvelteMap<string, ReturnType<typeof child>>();
const runtime = { list: { items: rows } as { items: typeof rows } | ListStore, machines: new MachinesStore({} as ConstructorParameters<typeof MachinesStore>[0]) };
const live = runtime.machines.jobs;
const { default: Tree } = await import('#lib/screens/chat/DelegationTree.svelte');

function chat(harness = 'pi') {
	return {
		id: 'parent', detail: { harness: { id: harness } }, activity: { state: 'idle' },
		blocks: new Map(), backgroundFacts: new Map(), execution: null,
		spawnQueue: [], requests: { items: new Map() },
		jobs: { running: 0, collecting: 0, preparing: 0, waiting: 0 }
	} as unknown as ChatStore;
}

let instance: ReturnType<typeof mount> | undefined;
function show(model: ChatStore) {
	const target = document.createElement('div');
	document.body.appendChild(target);
	instance = mount(Tree, { target, props: { chat: model } });
	flushSync();
	return target;
}

afterEach(async () => {
	if (instance) await unmount(instance);
	instance = undefined;
	document.body.textContent = '';
	rows.clear();
	live.clear();
	vi.clearAllMocks();
});

describe('managed recovery', () => {
	it.each(['pi', 'opencode', 'claude_code', 'codex'])('keeps the entry point after a job leaves the summary on %s', (harness) => {
		const model = chat(harness);
		const call = new BlockModel('call', 'tool_call');
		call.toolName = 'mcp__canterlot__job_run';
		model.blocks.set(call.id, call);
		expect(hasMirroredSubagent(model)).toBe(true);
		model.blocks.clear();
		expect(hasMirroredSubagent(model)).toBe(false);
	});

	it('does not recover work from a side chat, even if a stale summary exists', () => {
		const model = chat();
		model.detail = { side_of: 'other' };
		model.jobs = { waiting: 0, preparing: 0, running: 1, collecting: 0 };
		rows.set('child', child('child', 'working'));
		expect(hasMirroredSubagent(model)).toBe(false);
		const target = show(model);
		expect(target.querySelector('[href="/c/child"]')).toBeNull();
		expect(jobs).not.toHaveBeenCalled();
	});

	it('separates approval and queued launch from created children and keeps stopped children reachable', () => {
		const model = chat();
		jobs.mockResolvedValue({ data: { items: [] } });
		model.requests.items.set('a', { id: 'a', conversationId: model.id, kind: 'spawn_approval', state: 'open', payload: {} });
		expect(hasMirroredSubagent(model)).toBe(true);
		model.spawnQueue = [
			{ id: 'q', parent_id: model.id, state: 'queued', reason: 'machine_busy' },
			{ id: 's', parent_id: model.id, state: 'started', child_id: 'active' }
		] as ChatStore['spawnQueue'];
		for (const [id, state] of [['active', 'working'], ['waiting', 'waiting_for_user'], ['stalled', 'stalled'], ['older', 'stopped']] as const)
			rows.set(id, child(id, state));
		rows.set('foreign', child('foreign', 'working', 'other'));
		rows.set('paused', child('paused', 'quota_paused'));
		const target = show(model);
		expect(target.textContent).toContain('Ждёт одобрения');
		expect(target.querySelector('[data-queue-node="q"]')?.textContent).toContain('В очереди');
		expect(target.querySelector('[data-queue-node="s"]')).toBeNull();
		expect(target.querySelector('[href="/c/foreign"]')).toBeNull();
		expect(target.querySelector('[href="/c/paused"]')?.textContent).toContain('Пауза');
		expect(target.querySelector('[href="/c/active"]')?.textContent).toContain('Работает');
		rows.set('active', child('active', 'idle'));
		flushSync();
		expect(target.querySelector('[data-answer="active"]')).not.toBeNull();
		expect(target.querySelector('[href="/c/waiting"]')?.textContent).toContain('Ждёт ответа');
		expect(target.querySelector('[href="/c/stalled"]')?.textContent).toContain('Подвисла');
		target.querySelector<HTMLButtonElement>('.older-toggle')!.click();
		flushSync();
		expect(target.querySelector('[href="/c/older"]')).not.toBeNull();
		expect(history).not.toHaveBeenCalled();
	});

	it('reads only the selected child on demand and never substitutes another block or a legacy guess', async () => {
		jobs.mockResolvedValue({ data: { items: [] } });
		rows.set('left', child('left', 'idle'));
		rows.set('right', child('right', 'idle'));
		const answer = { kind: 'block', id: 'answer', created_seq: '79', block_kind: 'text', state: 'final', main_assistant_text: true };
		history.mockResolvedValueOnce({ data: { items: [answer, { ...answer, id: 'nested', parent_block_id: 'tool' }] } })
			.mockResolvedValueOnce({ data: { items: [{ ...answer, main_assistant_text: undefined }] } });
		const target = show(chat());
		expect(history).not.toHaveBeenCalled();
		target.querySelector<HTMLButtonElement>('[data-answer="right"]')!.click();
		await vi.waitFor(() => expect(target.querySelector('[href="/c/right?block=answer&seq=79"]')).not.toBeNull());
		expect(history).toHaveBeenCalledWith('right', { limit: 50 });
		target.querySelector<HTMLButtonElement>('[data-answer="left"]')!.click();
		await vi.waitFor(() => expect(target.textContent).toContain('Ответ не найден'));
		expect(target.querySelector('[href^="/c/left?"]')).toBeNull();
		expect(history).toHaveBeenCalledTimes(2);
	});

	it('uses the scoped list after reload, ignores foreign rows and does not undo a newer cancellation', async () => {
		const job = { id: 'one', conversation_id: 'parent', title: 'Проверка', state: 'running', cancel_requested: false } as JobView;
		jobs.mockResolvedValue({ data: { items: [job, { ...job, id: 'foreign', conversation_id: 'other' }] } });
		const target = show(chat());
		live.set(job.id, { ...job, cancel_requested: true });
		await vi.waitFor(() => expect(target.textContent).toContain('Запрошена отмена'));
		expect(jobs).toHaveBeenCalledWith({ conversation: 'parent', limit: 50 });
		expect(target.querySelector('[href="/machines?job=one"]')).not.toBeNull();
		expect(target.querySelector('[href="/machines?job=foreign"]')).toBeNull();
		live.set(job.id, { ...job, state: 'canceled', cancel_requested: true });
		flushSync();
		expect(target.textContent).not.toContain('Запрошена отмена');
		expect(target.textContent).toContain('отменена');
		expect(jobs).toHaveBeenCalledTimes(1);
	});

	it('ignores a late response from before a reconnect', async () => {
		const previous = Promise.withResolvers<{ data: { items: unknown[] } }>();
		const job = { id: 'one', conversation_id: 'parent', state: 'succeeded' };
		jobs.mockReturnValueOnce(previous.promise).mockResolvedValueOnce({ data: { items: [job] } });
		const target = show(chat());
		runtime.machines.jobsEpoch++;
		await vi.waitFor(() => expect(target.textContent).toContain('готово'));
		previous.resolve({ data: { items: [] } });
		await previous.promise;
		flushSync();
		expect(target.querySelector('[href="/machines?job=one"]')).not.toBeNull();
	});

	it('preserves a lost state after a snapshot gap even with a late report', async () => {
		const job = { id: 'one', conversation_id: 'parent', state: 'running' } as JobView;
		jobs.mockResolvedValue({ data: { items: [job] } });
		const target = show(chat());
		live.set(job.id, { ...job, state: 'lost', late_report: {} });
		await vi.waitFor(() => expect(target.textContent).toContain('потеряна'));
		runtime.machines.jobsEpoch++;
		await vi.waitFor(() => expect(jobs).toHaveBeenCalledTimes(2));
		expect(target.textContent).toContain('потеряна');
		expect(target.textContent).not.toContain('готово');
	});

	it('does not offer an invented link when an old hub cannot recover jobs', async () => {
		jobs.mockRejectedValue(new Error('unsupported'));
		const model = chat();
		model.jobs = { waiting: 0, preparing: 0, running: 1, collecting: 0 };
		const target = show(model);
		await vi.waitFor(() => expect(target.textContent).toContain('Не удалось загрузить задачи'));
		expect(target.querySelector('[href*="?job="]')).toBeNull();
	});
});

it('pages accepted children in the tree even when the snapshot has no room', async () => {
	const list = new ListStore({} as ConstructorParameters<typeof ListStore>[0]);
	list.applier.applySnapshot({
		items: [], counts: { all: 501, pinned: 0, archived: 0, trashed: 0, groups: [] },
		groups: [], limits: [], presets: [], truncated: true
	}, '1');
	runtime.list = list;
	try {
		jobs.mockResolvedValue({ data: { items: [] } });
		const accepted = { ...child('accepted', 'stopped'), archived: true, accepted: true } as unknown as ListRow;
		children.mockResolvedValueOnce({ data: { items: [accepted], next_cursor: null } });
		const target = show(chat());
		const more = [...target.querySelectorAll('button')].find((node) => node.textContent?.includes('Показать ещё сессии'));
		expect(more).toBeDefined();
		more!.click();
		await vi.waitFor(() => expect(target.querySelector('.older-toggle')).not.toBeNull());
		target.querySelector<HTMLButtonElement>('.older-toggle')!.click();
		flushSync();
		expect(children.mock.calls[0]?.[0].filter).toBe('children:parent');
		expect(target.querySelector('[href="/c/accepted"]')).not.toBeNull();
		expect(await list.search('', 'archived')).toEqual([]);
	} finally {
		runtime.list = { items: rows };
	}
});
