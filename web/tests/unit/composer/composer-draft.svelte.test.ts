import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { ComposerModel } from '#lib/composer/model.svelte.js';
import type { DraftRecord } from '#lib/drafts/sync.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';

// Модель и синхронизация черновика здесь настоящие: проверяется связка эффектов композера с ними.
const connection = $state({ status: { phase: 'live' } });
const drafts = { load: vi.fn(async () => null), set: vi.fn(), clear: vi.fn(async () => undefined) };
const put = vi.fn(async (_id: string, body: { text: string; base_revision: number }) => ({
	data: { text: body.text, attachment_ids: [], revision: body.base_revision + 1, device_id: 'device-1' }
}));

vi.mock('#lib/app/runtime.js', () => ({
	getRuntime: () => ({ journal: {}, drafts, deviceId: 'device-1', connection, machines: { items: new Map() } })
}));
vi.mock('#lib/screens/chat/open.js', () => ({
	sessionUploads: () => ({ list: () => [], restore: vi.fn(), retry: vi.fn(), cancel: vi.fn(async () => undefined) })
}));
vi.mock('#lib/api/client.js', async (original) => ({
	...(await original<typeof import('#lib/api/client.js')>()),
	getConversationDraft: async () => ({ data: { text: '', attachment_ids: [], revision: 0 } }),
	putConversationDraft: (id: string, body: { text: string; base_revision: number }) => put(id, body)
}));
vi.mock('#lib/api/config.js', () => ({ loadConfig: () => new Promise(() => undefined) }));
vi.mock('#lib/dictation/status.svelte.js', () => ({
	dictationStatus: { available: false, missing: false, refresh: () => Promise.resolve(), hideForMissingMicrophone: vi.fn(), noteUnavailable: vi.fn() }
}));

const { default: Composer } = await import('#lib/composer/Composer.svelte');

/** Те поля ленты, что читает композер; черновик и его номер реактивны, как в ChatStore. */
class DraftChat {
	id = 'conv-1';
	detail = { harness: { id: 'codex', title: 'Codex', provider: 'codex' }, machine: { id: 'm1', name: 'workstation' } };
	activity = { state: 'idle', evidence: {} };
	queue = { pause_reasons: [], hold_reasons: [], run_slot: 'free', queued: 0 };
	promptSuggestion = null;
	context = null;
	draft = $state<DraftRecord | null>(null);
	draftSerial = $state(1);

	constructor(draft: DraftRecord | null = null) {
		this.draft = draft;
	}

	/** Очередной снимок ленты: черновик и его номер меняются вместе. */
	snapshot(draft: DraftRecord | null): void {
		this.draft = draft;
		this.draftSerial += 1;
	}
}

describe('composer/draft effects', () => {
	let instance: ReturnType<typeof mount> | undefined;

	beforeEach(() => {
		connection.status = { phase: 'live' };
		drafts.set.mockClear();
		put.mockClear();
		vi.stubGlobal(
			'ResizeObserver',
			class {
				observe(): void {}
				disconnect(): void {}
			}
		);
	});

	afterEach(() => {
		if (instance) void unmount(instance);
		instance = undefined;
		document.body.textContent = '';
		vi.restoreAllMocks();
		vi.unstubAllGlobals();
	});

	function show(chat: DraftChat): HTMLElement {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instance = mount(Composer, { target, props: { chat: chat as unknown as ChatStore } });
		flushSync();
		return target;
	}

	const field = (target: HTMLElement) => target.querySelector<HTMLTextAreaElement>('textarea')!;
	/** Загрузка черновика асинхронна: её конец виден по записи локального буфера. */
	const started = () => vi.waitFor(() => expect(drafts.set).toHaveBeenCalled());

	function type(target: HTMLElement, text: string): void {
		const node = field(target);
		node.value = text;
		node.dispatchEvent(new Event('input', { bubbles: true }));
		flushSync();
	}

	it('opens_a_chat_without_a_saved_draft', () => {
		const chat = new DraftChat();

		const target = show(chat);
		expect(field(target)).not.toBeNull();

		chat.snapshot(null);
		flushSync();
		expect(field(target)).not.toBeNull();
	});

	it('hands_every_snapshot_to_the_model_once', async () => {
		const applied = vi.spyOn(ComposerModel.prototype, 'snapshotDraft');
		const chat = new DraftChat({ text: 'отправлено с телефона', revision: 3 });
		const target = show(chat);
		await started();
		flushSync();
		applied.mockClear();

		// Применение пишет состояние модели: эффект снимка не должен от него зависеть.
		chat.snapshot(null);
		flushSync();

		expect(field(target).value).toBe('');
		expect(applied).toHaveBeenCalledTimes(1);
	});

	it('typing_after_the_connection_returns_waits_for_the_debounce', async () => {
		connection.status = { phase: 'offline' };
		const target = show(new DraftChat());
		await started();
		type(target, 'набрано без связи');

		connection.status = { phase: 'live' };
		flushSync();
		expect(put).toHaveBeenCalledTimes(1);
		await vi.waitFor(() => expect(drafts.set).toHaveBeenLastCalledWith('conv-1', expect.objectContaining({ unsynced: false })));

		type(target, 'набрано без связи и после неё');

		expect(put).toHaveBeenCalledTimes(1);
	});
});
