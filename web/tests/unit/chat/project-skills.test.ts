import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import ProjectSkillsSheet from '#lib/screens/chat/ProjectSkillsSheet.svelte';
import {
	fetchProjectSkills,
	projectSkillsFingerprint,
	projectSkillsState,
	type ProjectSkillsFingerprintSource
} from '#lib/screens/chat/projectSkills.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';

const CONVERSATION = '00000000-0000-4000-8000-0000000000c5';

const mocks = vi.hoisted(() => ({
	projectSkills: vi.fn()
}));

vi.mock('#lib/api/client.js', () => ({
	projectSkills: mocks.projectSkills
}));
vi.mock('#lib/ui/Sheet.svelte', async () => ({
	default: (await import('./support/SheetStub.svelte')).default
}));

function fakeChat(): ChatStore {
	return {
		id: CONVERSATION,
		activity: { state: 'idle' },
		execution: { execution_id: 'exec-1', generation: 3, state: 'running' },
		detail: { model: 'gpt-demo' },
		turnRecorded: true
	} as unknown as ChatStore;
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	const promise = new Promise<T>((res) => {
		resolve = res;
	});
	return { promise, resolve };
}

afterEach(() => {
	document.body.textContent = '';
	vi.clearAllMocks();
});

describe('projectSkills state mapping', () => {
	it('ready with names, ready empty, busy and unavailable stay distinct', () => {
		expect(
			projectSkillsState({ status: 'ready', skills: [{ name: 'Проверка' }] })
		).toEqual({ kind: 'ready', names: ['Проверка'] });
		expect(projectSkillsState({ status: 'ready', skills: [] })).toEqual({ kind: 'empty' });
		expect(projectSkillsState({ status: 'busy', skills: [] })).toEqual({ kind: 'busy' });
		expect(projectSkillsState({ status: 'unavailable', skills: [] })).toEqual({
			kind: 'unavailable'
		});
	});

	it('non-string names are dropped instead of rendered', () => {
		expect(
			projectSkillsState({
				status: 'ready',
				skills: [{ name: 'Проверка' }, { name: 7 }, {}] as never
			})
		).toEqual({ kind: 'ready', names: ['Проверка'] });
	});
});

describe('projectSkills fingerprint', () => {
	const base: ProjectSkillsFingerprintSource = {
		id: CONVERSATION,
		activityState: 'idle',
		executionId: 'exec-1',
		executionGeneration: '3',
		executionState: 'running',
		model: 'gpt-demo',
		turnRecorded: true
	};

	it('same source, same fingerprint', () => {
		expect(projectSkillsFingerprint(base)).toBe(projectSkillsFingerprint({ ...base }));
	});

	it('every invalidation input changes the fingerprint', () => {
		const before = projectSkillsFingerprint(base);
		const variants: ProjectSkillsFingerprintSource[] = [
			{ ...base, id: 'other' },
			{ ...base, activityState: 'working' },
			{ ...base, executionId: 'exec-2' },
			{ ...base, executionGeneration: '4' },
			{ ...base, executionState: 'stopped' },
			{ ...base, model: 'other-model' },
			{ ...base, turnRecorded: false }
		];
		for (const variant of variants) {
			expect(projectSkillsFingerprint(variant)).not.toBe(before);
		}
	});
});

describe('fetchProjectSkills', () => {
	it('maps a hub refusal to unavailable, never to empty', async () => {
		mocks.projectSkills.mockRejectedValue(new Error('refused'));
		await expect(
			fetchProjectSkills(CONVERSATION, new AbortController().signal)
		).resolves.toEqual({ kind: 'unavailable' });
	});
});

describe('ProjectSkillsSheet', () => {
	it('shows names as plain text with the read-only label and no controls', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }, { name: 'review' }] }
		});
		const target = document.createElement('div');
		document.body.appendChild(target);
		const component = mount(ProjectSkillsSheet, {
			target,
			props: { chat: fakeChat(), onclose: () => undefined }
		});
		await tick();
		await tick();
		flushSync();
		expect(target.textContent).toContain('Только просмотр. Навыки не запускаются');
		expect(target.textContent).toContain('Проверка');
		expect(target.textContent).toContain('review');
		expect(target.querySelectorAll('button')).toHaveLength(0);
		expect(target.querySelectorAll('a')).toHaveLength(0);
		await unmount(component);
	});

	it('late reply after unmount changes nothing and aborts the request', async () => {
		const pending = deferred<{ data: { status: string; skills: { name: string }[] } }>();
		let signal: AbortSignal | undefined;
		mocks.projectSkills.mockImplementation(
			(_id: string, opts: { signal: AbortSignal }) => {
				signal = opts.signal;
				return pending.promise;
			}
		);
		const target = document.createElement('div');
		document.body.appendChild(target);
		const component = mount(ProjectSkillsSheet, {
			target,
			props: { chat: fakeChat(), onclose: () => undefined }
		});
		await tick();
		expect(target.textContent).toContain('Загружаю');
		await unmount(component);
		expect(signal?.aborted).toBe(true);
		pending.resolve({ data: { status: 'ready', skills: [{ name: 'Проверка' }] } });
		await tick();
		expect(target.textContent).not.toContain('Проверка');
	});

	it('busy and unavailable are shown as their own texts, not as empty', async () => {
		const target = document.createElement('div');
		document.body.appendChild(target);
		mocks.projectSkills.mockResolvedValue({ data: { status: 'busy', skills: [] } });
		let component = mount(ProjectSkillsSheet, {
			target,
			props: { chat: fakeChat(), onclose: () => undefined }
		});
		await tick();
		await tick();
		flushSync();
		expect(target.textContent).toContain('Чат занят или обновляется');
		await unmount(component);

		mocks.projectSkills.mockResolvedValue({ data: { status: 'unavailable', skills: [] } });
		component = mount(ProjectSkillsSheet, {
			target,
			props: { chat: fakeChat(), onclose: () => undefined }
		});
		await tick();
		await tick();
		flushSync();
		expect(target.textContent).toContain('Не удалось прочитать навыки');
		await unmount(component);
	});
});
