import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import { FakeComposerModel } from './support/fakeComposerModel.svelte.js';

let uploadItems: { phase: string }[] = [];

vi.mock('#lib/app/runtime.js', () => ({
	getRuntime: () => ({
		journal: {},
		drafts: {},
		deviceId: 'device-1',
		connection: { status: { phase: 'live' } },
		machines: { items: new Map([['m1', { harnesses: [{
			id: 'codex',
			catalog: [{ name: 'review', description: '', kind: 'command', argument_hint: '' }]
		}] }]]) }
	})
}));
vi.mock('#lib/screens/chat/open.js', () => ({
	sessionUploads: () => ({ list: () => uploadItems, retry: vi.fn(), cancel: vi.fn() })
}));
vi.mock('#lib/api/config.js', () => ({ loadConfig: () => new Promise(() => undefined) }));
vi.mock('#lib/dictation/status.svelte.js', () => ({
	dictationStatus: { available: true, missing: false, refresh: () => Promise.resolve(), hideForMissingMicrophone: vi.fn(), noteUnavailable: vi.fn() }
}));
vi.mock('#lib/composer/model.svelte.js', async (original) => ({
	...(await original<typeof import('#lib/composer/model.svelte.js')>()),
	ComposerModel: FakeComposerModel
}));

const { default: Composer } = await import('#lib/composer/Composer.svelte');

function chatWith(patch: Record<string, unknown> = {}): ChatStore {
	return {
		id: 'conv-1',
		detail: { harness: { id: 'codex', title: 'Codex', provider: 'codex' }, machine: { id: 'm1', name: 'workstation' } },
		activity: { state: 'idle', evidence: {} },
		queue: { pause_reasons: [], hold_reasons: [], run_slot: 'free', queued: 0 },
		promptSuggestion: null,
		context: { tokens: 9_600, window: 200_000, observed_at: '2026-11-25T10:00:00.000Z' },
		draft: null,
		draftSerial: 0,
		...patch
	} as unknown as ChatStore;
}

const liveTurn = {
	activity: { state: 'working', evidence: { phase: 'running_tool' } },
	queue: { pause_reasons: [], hold_reasons: [], run_slot: { running: { input_id: 'in-1' } }, queued: 0 }
};

describe('composer/layout', () => {
	let instance: ReturnType<typeof mount> | undefined;

	beforeEach(() => {
		uploadItems = [];
		vi.stubGlobal(
			'ResizeObserver',
			class {
				observe(): void {}
				disconnect(): void {}
			}
		);
		Object.defineProperty(navigator, 'mediaDevices', { configurable: true, value: { getUserMedia: vi.fn() } });
	});

	afterEach(() => {
		if (instance) void unmount(instance);
		instance = undefined;
		document.body.textContent = '';
		vi.unstubAllGlobals();
	});

	function show(chat = chatWith()): HTMLElement {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instance = mount(Composer, { target, props: { chat } });
		flushSync();
		return target;
	}

	const capsule = (target: HTMLElement) => target.querySelector<HTMLElement>('.capsule')!;
	const field = (target: HTMLElement) => target.querySelector<HTMLTextAreaElement>('textarea')!;
	const button = (target: HTMLElement, label: string) => target.querySelector(`[aria-label="${label}"]`);

	/** Набор органов управления без учёта их состояния: раскладка не должна зависеть от фокуса и текста. */
	function controls(target: HTMLElement): string[] {
		return [...capsule(target).querySelectorAll('button')].map(
			(node) => node.getAttribute('aria-label') ?? node.textContent?.trim() ?? ''
		);
	}

	function type(target: HTMLElement, text: string): void {
		const node = field(target);
		node.value = text;
		node.dispatchEvent(new Event('input', { bubbles: true }));
		flushSync();
	}

	it('empty_unfocused_field_keeps_the_full_toolbar', () => {
		const target = show(chatWith({ detail: { harness: { id: 'codex', goals: true }, machine: { id: 'm1', name: 'workstation' } } }));
		expect(capsule(target).hasAttribute('data-idle')).toBe(false);
		expect(button(target, 'Прикрепить файл')).not.toBeNull();
		expect(button(target, 'Диктовка')).not.toBeNull();
		expect(button(target, 'Отправить')).not.toBeNull();
		expect(button(target, 'Заготовки')).not.toBeNull();
		expect(button(target, 'Отправить позже')).not.toBeNull();
		expect(button(target, 'Отправить как цель')).not.toBeNull();
		expect(target.querySelector('.ctx')).not.toBeNull();
		expect(target.querySelector('.hint')).not.toBeNull();
		// Пустое поле не прячет кнопки: нечего отправлять — они приглушены.
		expect(button(target, 'Отправить')!.className).toContain('off');
		expect(button(target, 'Отправить как цель')!.className).toContain('off');
		expect(document.activeElement).not.toBe(field(target));
	});

	it('focus_and_blur_do_not_change_the_controls', async () => {
		const target = show();
		const before = controls(target);
		const node = field(target);
		node.focus();
		flushSync();
		expect(controls(target)).toEqual(before);
		expect(field(target)).toBe(node);
		expect(document.activeElement).toBe(node);

		node.blur();
		await tick();
		flushSync();
		expect(controls(target)).toEqual(before);
		expect(target.querySelector('.hint')).not.toBeNull();
	});

	it('typing_keeps_the_same_controls_as_an_empty_unfocused_field', () => {
		const target = show();
		const empty = controls(target);
		type(target, 'Проверь манифест');
		expect(controls(target)).toEqual(empty);
		expect(button(target, 'Заготовки')).not.toBeNull();
		expect(target.querySelector('.hint')).not.toBeNull();
	});

	it.each([{ isComposing: true }, { keyCode: 229 }])('lets the IME handle Enter while the command picker is open (%j)', (ime) => {
		const target = show();
		type(target, '/rev');
		const node = field(target);
		expect(node.getAttribute('aria-activedescendant')).toBeTruthy();

		const enter = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true, ...ime });
		node.dispatchEvent(enter);
		flushSync();
		expect(enter.defaultPrevented).toBe(false);
		expect(node.value).toBe('/rev');

		node.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
		flushSync();
		expect(node.value).toBe('/review ');
	});

	it('steer_stays_in_place_on_an_empty_field_during_a_live_turn', () => {
		const target = show(chatWith(liveTurn));
		const steer = button(target, 'Влить в ход') as HTMLButtonElement;
		expect(steer).not.toBeNull();
		expect(steer.getAttribute('aria-disabled')).toBe('true');
		const empty = controls(target);
		type(target, 'Добавь ещё один случай');
		expect(controls(target)).toEqual(empty);
		expect((button(target, 'Влить в ход') as HTMLButtonElement).getAttribute('aria-disabled')).toBe('false');
	});
});
