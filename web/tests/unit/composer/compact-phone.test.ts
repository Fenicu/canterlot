import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import { pane } from '#lib/shell/pane.svelte.js';
import { restingCompact, type RestingInput } from '#lib/composer/resting.js';
import { FakeComposerModel } from './support/fakeComposerModel.svelte.js';

let uploadItems: Record<string, unknown>[] = [];
let model: FakeComposerModel;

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
	ComposerModel: class extends FakeComposerModel {
		constructor() {
			super();
			// eslint-disable-next-line @typescript-eslint/no-this-alias
			model = this;
		}
	}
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

const idleResting: RestingInput = {
	enabled: true,
	focused: false,
	pressing: false,
	hasText: false,
	composing: false,
	dictating: false,
	hasAttachments: false,
	suggestion: false,
	slashOpen: false,
	snippetsOpen: false,
	laterOpen: false,
	editorOpen: false,
	receiving: false,
	sending: false,
	warning: false,
	hold: false
};

describe('composer/restingCompact', () => {
	it('rests only when enabled and every expanded reason is absent', () => {
		expect(restingCompact(idleResting)).toBe(true);
		expect(restingCompact({ ...idleResting, enabled: false })).toBe(false);
		const expanded: (keyof RestingInput)[] = [
			'focused', 'pressing', 'hasText', 'composing', 'dictating', 'hasAttachments',
			'suggestion', 'slashOpen', 'snippetsOpen', 'laterOpen', 'editorOpen',
			'receiving', 'sending', 'warning', 'hold'
		];
		for (const key of expanded) {
			expect(restingCompact({ ...idleResting, [key]: true }), key).toBe(false);
		}
	});
});

describe('composer/compactPhone', () => {
	let instance: ReturnType<typeof mount> | undefined;

	beforeEach(() => {
		uploadItems = [];
		pane.mode = 'phone';
		vi.stubGlobal(
			'ResizeObserver',
			class {
				observe(): void {}
				disconnect(): void {}
			}
		);
		Object.defineProperty(navigator, 'mediaDevices', { configurable: true, value: { getUserMedia: vi.fn() } });
	});

	afterEach(async () => {
		if (instance) void unmount(instance);
		instance = undefined;
		pane.mode = 'desktop';
		document.body.textContent = '';
		vi.unstubAllGlobals();
		await tick();
	});

	function show(chat = chatWith(), props: Record<string, unknown> = {}): HTMLElement {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instance = mount(Composer, { target, props: { chat, ...props } });
		flushSync();
		return target;
	}

	const section = (target: HTMLElement) => target.querySelector<HTMLElement>('[data-composer]')!;
	const resting = (target: HTMLElement) => section(target).hasAttribute('data-compact-phone');
	const field = (target: HTMLElement) => target.querySelector<HTMLTextAreaElement>('textarea')!;
	const button = (target: HTMLElement, label: string) => target.querySelector(`[aria-label="${label}"]`);

	function type(target: HTMLElement, text: string): void {
		const node = field(target);
		node.value = text;
		node.dispatchEvent(new Event('input', { bubbles: true }));
		flushSync();
	}

	it('rests_empty_and_idle_on_a_phone_with_the_short_queue_placeholder', () => {
		const target = show(chatWith({
			...liveTurn,
			detail: { harness: { id: 'codex', goals: true }, machine: { id: 'm1', name: 'workstation' } }
		}));
		expect(resting(target)).toBe(true);
		expect(field(target).placeholder).toBe('В очередь…');
		// Тот же экземпляр поля и все штатные кнопки остаются в дереве: видимость меняет только CSS.
		expect(button(target, 'Прикрепить файл')).not.toBeNull();
		expect(button(target, 'Диктовка')).not.toBeNull();
		expect(button(target, 'Заготовки')).not.toBeNull();
		expect(button(target, 'Отправить как цель')).not.toBeNull();
		expect(button(target, 'В очередь')).not.toBeNull();
		expect(target.querySelector('.ctx')).not.toBeNull();
	});

	it('expands_on_focus_before_any_text_and_keeps_the_same_field', async () => {
		const target = show(chatWith(liveTurn));
		const node = field(target);
		node.focus();
		flushSync();
		expect(resting(target)).toBe(false);
		expect(field(target)).toBe(node);
		expect(document.activeElement).toBe(node);
		// В развёрнутом виде подсказка снова полная.
		expect(node.placeholder).toBe('Ход идёт: сообщение встанет в очередь');

		node.blur();
		await tick();
		flushSync();
		expect(resting(target)).toBe(true);
		expect(field(target)).toBe(node);
	});

	it('expands_while_text_is_present_and_rests_again_when_it_is_cleared', async () => {
		const target = show();
		const node = field(target);
		node.focus();
		type(target, 'Проверь манифест');
		node.blur();
		await tick();
		flushSync();
		expect(resting(target)).toBe(false);
		expect(field(target)).toBe(node);
		expect(node.value).toBe('Проверь манифест');

		type(target, '');
		flushSync();
		expect(resting(target)).toBe(true);
		expect(field(target)).toBe(node);
		// Сворачивание не трогает жизненный цикл черновика: лишних typed() нет.
		expect(model.typedTexts).toEqual(['Проверь манифест', '']);
	});

	it('stays_expanded_with_failed_attachments_and_a_visible_suggestion', () => {
		uploadItems = [{ phase: 'failed', id: 'up-1', name: 'file.txt', size: 10, sent: 0 }];
		const failed = show();
		expect(resting(failed)).toBe(false);
		void unmount(instance!);
		instance = undefined;
		document.body.textContent = '';

		uploadItems = [];
		const suggested = show(chatWith({
			detail: { harness: { id: 'claude_code' }, machine: { id: 'm1', name: 'workstation' } },
			promptSuggestion: 'Проверь тесты'
		}));
		expect(resting(suggested)).toBe(false);
		expect(field(suggested).value).toBe('');
	});

	it('stays_expanded_during_ime_composition_and_warnings', async () => {
		const target = show();
		const node = field(target);
		node.dispatchEvent(new Event('compositionstart', { bubbles: true }));
		flushSync();
		expect(resting(target)).toBe(false);
		node.dispatchEvent(new Event('compositionend', { bubbles: true }));
		flushSync();
		expect(resting(target)).toBe(true);

		model.errorMessage = 'Связь потеряна';
		flushSync();
		expect(resting(target)).toBe(false);
		model.errorMessage = null;
		flushSync();
		await tick();
		expect(resting(target)).toBe(true);
	});

	it('does_not_collapse_under_the_pointer_so_the_tap_lands_on_its_button', async () => {
		const target = show();
		const node = field(target);
		node.focus();
		type(target, 'Добавь случай');
		flushSync();
		const send = button(target, 'Отправить') as HTMLButtonElement;

		send.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
		node.blur();
		await tick();
		flushSync();
		// Идёт нажатие: потеря фокуса не сдвигает цель прямо перед кликом.
		expect(resting(target)).toBe(false);

		send.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
		send.click();
		flushSync();
		expect(model.calls).toEqual(['send']);
		// Отправка моделью фейка текст не чистит; ручная очистка возвращает покой.
		type(target, '');
		await tick();
		flushSync();
		expect(resting(target)).toBe(true);
	});

	it('does_not_expand_mid_press_on_the_resting_field_and_focuses_on_release', () => {
		const target = show();
		const node = field(target);
		node.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
		flushSync();
		// Одно лишь нажатие не перестраивает капсулу: рефлоу до настоящего фокуса уводит клик.
		expect(resting(target)).toBe(true);

		node.focus();
		flushSync();
		expect(document.activeElement).toBe(node);
		// Фокус получен во время нажатия: вид ещё не перестроен, палец всё ещё на поле.
		expect(resting(target)).toBe(true);

		node.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
		flushSync();
		expect(resting(target)).toBe(false);
		expect(document.activeElement).toBe(node);
		expect(field(target)).toBe(node);
	});

	it('empty_focused_press_holds_the_layout_until_click_then_rests', async () => {
		const target = show();
		const node = field(target);
		node.focus();
		flushSync();
		expect(resting(target)).toBe(false);

		const send = button(target, 'Отправить') as HTMLButtonElement;
		send.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
		node.blur();
		await tick();
		flushSync();
		// Пустое поле без текста: один `pressing` держит вид до клика.
		expect(resting(target)).toBe(false);

		send.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
		send.click();
		flushSync();
		expect(model.calls).toEqual(['send']);
		expect(resting(target)).toBe(true);
	});

	it('cancelled_press_rests_without_any_click', async () => {
		const target = show();
		const node = field(target);
		node.focus();
		flushSync();
		const attach = button(target, 'Прикрепить файл') as HTMLButtonElement;
		attach.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
		node.blur();
		await tick();
		flushSync();
		expect(resting(target)).toBe(false);

		window.dispatchEvent(new Event('pointercancel'));
		flushSync();
		expect(resting(target)).toBe(true);
	});

	it('release_outside_without_click_rests_via_the_fallback', async () => {
		vi.useFakeTimers();
		try {
			const target = show();
			const node = field(target);
			node.focus();
			flushSync();
			const send = button(target, 'Отправить') as HTMLButtonElement;
			send.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
			node.blur();
			flushSync();
			expect(resting(target)).toBe(false);

			// Отпущено вне кнопки: клика по капсуле не будет вовсе, `pressing` обязан отпустить сам.
			document.body.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
			vi.advanceTimersByTime(1);
			flushSync();
			expect(resting(target)).toBe(true);
		} finally {
			vi.useRealTimers();
		}
	});

	it('outside_press_keeps_expanded_layout_through_delayed_click_then_rests', async () => {
		vi.useFakeTimers();
		try {
			const target = show();
			const node = field(target);
			node.focus();
			flushSync();
			expect(resting(target)).toBe(false);
			const outside = document.createElement('button');
			outside.type = 'button';
			document.body.appendChild(outside);
			let clicks = 0;
			outside.addEventListener('click', () => {
				clicks += 1;
			});

			outside.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true, button: 0, isPrimary: true }));
			node.blur();
			flushSync();
			expect(resting(target)).toBe(false);
			document.body.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
			// Сенсорный Chromium присылает совместимый click отдельной задачей: вид ждёт его.
			vi.advanceTimersByTime(100);
			flushSync();
			expect(resting(target)).toBe(false);

			outside.click();
			flushSync();
			expect(clicks).toBe(1);
			expect(model.calls).toEqual([]);
			expect(resting(target)).toBe(true);
		} finally {
			vi.useRealTimers();
		}
	});

	it('cancelled_outside_press_rests_without_click_or_submit', () => {
		const target = show();
		const node = field(target);
		node.focus();
		flushSync();
		const outside = document.createElement('button');
		outside.type = 'button';
		document.body.appendChild(outside);
		let clicks = 0;
		outside.addEventListener('click', () => {
			clicks += 1;
		});

		outside.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true, button: 0, isPrimary: true }));
		node.blur();
		flushSync();
		expect(resting(target)).toBe(false);

		window.dispatchEvent(new Event('pointercancel'));
		flushSync();
		expect(clicks).toBe(0);
		expect(model.calls).toEqual([]);
		expect(resting(target)).toBe(true);
	});

	it('outside_press_released_without_click_rests_via_the_fallback', () => {
		vi.useFakeTimers();
		try {
			const target = show();
			const node = field(target);
			node.focus();
			flushSync();
			const outside = document.createElement('button');
			outside.type = 'button';
			document.body.appendChild(outside);

			outside.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true, button: 0, isPrimary: true }));
			node.blur();
			document.body.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
			vi.advanceTimersByTime(249);
			flushSync();
			expect(resting(target)).toBe(false);

			vi.advanceTimersByTime(1);
			flushSync();
			expect(resting(target)).toBe(true);
		} finally {
			vi.useRealTimers();
		}
	});

	it('outside_press_in_resting_state_does_not_expand_or_hold', () => {
		const target = show();
		const outside = document.createElement('button');
		outside.type = 'button';
		document.body.appendChild(outside);
		expect(resting(target)).toBe(true);

		outside.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true, button: 0, isPrimary: true }));
		flushSync();
		expect(resting(target)).toBe(true);
		document.body.dispatchEvent(new PointerEvent('pointerup', { bubbles: true }));
		outside.click();
		flushSync();
		expect(resting(target)).toBe(true);
	});

	it('never_rests_on_desktop_layout_or_when_the_owner_opts_out', () => {
		const desktop = show();
		pane.mode = 'desktop';
		flushSync();
		expect(resting(desktop)).toBe(false);
		void unmount(instance!);
		instance = undefined;
		document.body.textContent = '';

		pane.mode = 'phone';
		const optedOut = show(chatWith(), { compactPhone: false });
		expect(resting(optedOut)).toBe(false);
		expect(field(optedOut).placeholder).toBe('Сообщение агенту…');
	});

	it('does_not_expand_when_the_file_picker_takes_focus', () => {
		const target = show();
		const input = target.querySelector<HTMLInputElement>('input[type="file"]')!;
		input.focus();
		flushSync();
		expect(document.activeElement).toBe(input);
		expect(resting(target)).toBe(true);
	});

	it('expands_when_snippets_are_opened_from_the_resting_field', () => {
		const target = show();
		expect(resting(target)).toBe(true);
		(button(target, 'Заготовки') as HTMLButtonElement).click();
		flushSync();
		expect(resting(target)).toBe(false);
	});
});
