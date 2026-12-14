import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import ProjectSkillsSheet from '#lib/screens/chat/ProjectSkillsSheet.svelte';
import {
	fetchProjectSkills,
	projectSkillsEligible,
	projectSkillsFingerprint,
	projectSkillsState,
	type ProjectSkillsEligibility,
	type ProjectSkillsFingerprintSource
} from '#lib/screens/chat/projectSkills.js';
import { reactiveSkillsChat } from './support/reactiveSkillsChat.svelte.js';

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

function deferred<T>() {
	let resolve!: (value: T) => void;
	const promise = new Promise<T>((res) => {
		resolve = res;
	});
	return { promise, resolve };
}

function mountSheet() {
	const { chat, connection } = reactiveSkillsChat();
	const target = document.createElement('div');
	document.body.appendChild(target);
	const component = mount(ProjectSkillsSheet, {
		target,
		props: {
			chat: chat as never,
			conversationId: CONVERSATION,
			connection: connection as never,
			onclose: () => undefined
		}
	});
	return { chat, connection, target, component };
}

async function settle() {
	await tick();
	await tick();
	flushSync();
}

afterEach(() => {
	document.body.textContent = '';
	vi.clearAllMocks();
});

describe('projectSkills eligibility', () => {
	const live: ProjectSkillsEligibility = {
		harness: 'codex',
		sideOf: false,
		systemChat: false,
		spawnDepth: 0,
		parentId: null,
		permissionMode: 'owner',
		executionState: 'running'
	};

	it('released build hides the entry even for a live main Codex, Pi or OpenCode chat', () => {
		expect(projectSkillsEligible(live)).toBe(false);
		expect(projectSkillsEligible({ ...live, harness: 'pi' })).toBe(false);
		expect(projectSkillsEligible({ ...live, harness: 'opencode' })).toBe(false);
	});

	it('only a live main Codex, Pi or OpenCode chat is eligible when the seam opens it', () => {
		expect(projectSkillsEligible(live, true)).toBe(true);
		expect(projectSkillsEligible({ ...live, harness: 'pi' }, true)).toBe(true);
		expect(projectSkillsEligible({ ...live, harness: 'opencode' }, true)).toBe(true);
		const hidden: ProjectSkillsEligibility[] = [
			{ ...live, harness: 'claude' },
			{ ...live, sideOf: true },
			{ ...live, systemChat: true },
			{ ...live, spawnDepth: 1 },
			{ ...live, parentId: 'parent' },
			{ ...live, permissionMode: 'read_only' },
			{ ...live, executionState: 'stopped' },
			{ ...live, executionState: undefined }
		];
		for (const source of hidden) {
			expect(projectSkillsEligible(source, true)).toBe(false);
		}
	});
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

	it('malformed ready payload is unavailable, never partial or empty', () => {
		const bad: unknown[] = [
			{ status: 'ready', skills: [{ name: 'ok' }, { name: 7 }] },
			{ status: 'ready', skills: [{ name: 'a/b' }] },
			{ status: 'ready', skills: [{ name: '' }] },
			{ status: 'ready', skills: [{ name: 'ok' }, { name: 'ok' }] },
			{ status: 'ready', skills: [{ name: 'Ok' }, { name: 'ok' }] },
			{ status: 'ready', skills: [{ name: '..dot' }] },
			{ status: 'ready', skills: 'Проверка' },
			{ status: 'ready' },
			{ status: 'weird', skills: [] },
			null
		];
		for (const view of bad) {
			expect(projectSkillsState(view as never)).toEqual({ kind: 'unavailable' });
		}
	});
});

describe('projectSkills fingerprint', () => {
	const base: ProjectSkillsFingerprintSource = {
		id: CONVERSATION,
		connectionPhase: 'live',
		connectionSince: '1000',
		connectionAttempt: '0',
		connectionResyncs: '0',
		activityState: 'idle',
		activitySince: '2026-12-14T00:00:00.000Z',
		lastTurnAt: '2026-12-14T00:00:00.000Z',
		executionId: 'exec-1',
		executionGeneration: '3',
		executionState: 'running',
		nativeThreadId: 'thread-1',
		settingsRev: '1',
		effectiveModel: 'gpt-demo',
		effectiveEffort: 'medium',
		effectivePermissionMode: 'owner',
		runSlot: 'free',
		sideOf: '',
		spawnDepth: '0'
	};

	it('same source, same fingerprint', () => {
		expect(projectSkillsFingerprint(base)).toBe(projectSkillsFingerprint({ ...base }));
	});

	it('every invalidation input changes the fingerprint', () => {
		const before = projectSkillsFingerprint(base);
		const variants: ProjectSkillsFingerprintSource[] = [
			{ ...base, id: 'other' },
			{ ...base, connectionPhase: 'reconnecting' },
			{ ...base, connectionSince: '2000' },
			{ ...base, connectionAttempt: '1' },
			{ ...base, connectionResyncs: '1' },
			{ ...base, activityState: 'working' },
			{ ...base, activitySince: '2026-12-14T00:05:00.000Z' },
			{ ...base, lastTurnAt: '2026-12-14T00:05:00.000Z' },
			{ ...base, executionId: 'exec-2' },
			{ ...base, executionGeneration: '4' },
			{ ...base, executionState: 'stopped' },
			{ ...base, nativeThreadId: 'thread-2' },
			{ ...base, settingsRev: '2' },
			{ ...base, effectiveModel: 'other-model' },
			{ ...base, effectiveEffort: 'low' },
			{ ...base, effectivePermissionMode: 'read_only' },
			{ ...base, runSlot: 'running' },
			{ ...base, sideOf: 'parent' },
			{ ...base, spawnDepth: '1' }
		];
		for (const variant of variants) {
			expect(projectSkillsFingerprint(variant)).not.toBe(before);
		}
	});

	it('delimiter inside a value cannot collide with the next field', () => {
		const a = projectSkillsFingerprint({ ...base, effectiveModel: 'x|3:run', runSlot: 'free' });
		const b = projectSkillsFingerprint({ ...base, effectiveModel: 'x', runSlot: '3:run' });
		expect(a).not.toBe(b);
	});
});

describe('fetchProjectSkills', () => {
	it('maps a hub refusal to unavailable, never to empty', async () => {
		mocks.projectSkills.mockRejectedValue(new Error('refused'));
		await expect(
			fetchProjectSkills(CONVERSATION, new AbortController().signal)
		).resolves.toEqual({ kind: 'unavailable' });
	});

	it('asks exactly the conversation captured at open', async () => {
		mocks.projectSkills.mockResolvedValue({ data: { status: 'ready', skills: [] } });
		await fetchProjectSkills(CONVERSATION, new AbortController().signal);
		expect(mocks.projectSkills).toHaveBeenCalledWith(
			CONVERSATION,
			expect.objectContaining({ signal: expect.any(AbortSignal) })
		);
	});
});

describe('ProjectSkillsSheet', () => {
	it('shows names as plain text with the read-only label and no controls', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }, { name: 'review' }] }
		});
		const { target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Только просмотр. Навыки не запускаются');
		expect(target.textContent).toContain('Проверка');
		expect(target.textContent).toContain('review');
		expect(target.querySelectorAll('button')).toHaveLength(0);
		expect(target.querySelectorAll('a')).toHaveLength(0);
		await unmount(component);
	});

	it('disconnect after ready revokes the names', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }] }
		});
		const { connection, target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Проверка');
		connection.phase = 'reconnecting';
		connection.since = 2000;
		await settle();
		expect(target.textContent).not.toContain('Проверка');
		expect(target.textContent).toContain('Чат занят или обновляется');
		await unmount(component);
	});

	it('late reply after disconnect and reconnect cannot restore the names', async () => {
		const pending = deferred<{ data: { status: string; skills: { name: string }[] } }>();
		mocks.projectSkills.mockImplementation(() => pending.promise);
		const { connection, target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Загружаю');
		connection.phase = 'reconnecting';
		connection.since = 2000;
		await settle();
		connection.phase = 'live';
		connection.since = 3000;
		connection.resyncs += 1;
		await settle();
		pending.resolve({ data: { status: 'ready', skills: [{ name: 'Проверка' }] } });
		await settle();
		expect(target.textContent).not.toContain('Проверка');
		expect(target.textContent).toContain('Чат занят или обновляется');
		await unmount(component);
	});

	it('completed new turn revokes names even though turnRecorded was already true', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }] }
		});
		const { chat, target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Проверка');
		// Ход целиком внутри одного flush: busy→idle с новым моментом и ходом.
		chat.activity.state = 'working';
		chat.activity.state = 'idle';
		chat.activity.since = '2026-12-14T00:05:00.000Z';
		chat.activity.evidence.last_turn_at = '2026-12-14T00:05:00.000Z';
		await settle();
		expect(target.textContent).not.toContain('Проверка');
		expect(target.textContent).toContain('Чат занят или обновляется');
		await unmount(component);
	});

	it('model change through live settings revokes the names', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }] }
		});
		const { chat, target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Проверка');
		chat.settings.effective.model = 'other-model';
		chat.settings.rev += 1;
		await settle();
		expect(target.textContent).not.toContain('Проверка');
		await unmount(component);
	});

	it('native thread switch revokes the names', async () => {
		mocks.projectSkills.mockResolvedValue({
			data: { status: 'ready', skills: [{ name: 'Проверка' }] }
		});
		const { chat, target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Проверка');
		chat.execution.native_conversation_id = 'thread-2';
		await settle();
		expect(target.textContent).not.toContain('Проверка');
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
		const { target, component } = mountSheet();
		await settle();
		expect(target.textContent).toContain('Загружаю');
		await unmount(component);
		expect(signal?.aborted).toBe(true);
		pending.resolve({ data: { status: 'ready', skills: [{ name: 'Проверка' }] } });
		await tick();
		expect(target.textContent).not.toContain('Проверка');
	});

	it('busy and unavailable are shown as their own texts, not as empty', async () => {
		mocks.projectSkills.mockResolvedValue({ data: { status: 'busy', skills: [] } });
		let mounted = mountSheet();
		await settle();
		expect(mounted.target.textContent).toContain('Чат занят или обновляется');
		await unmount(mounted.component);

		mocks.projectSkills.mockResolvedValue({ data: { status: 'unavailable', skills: [] } });
		mounted = mountSheet();
		await settle();
		expect(mounted.target.textContent).toContain('Не удалось прочитать навыки');
		await unmount(mounted.component);
	});
});
