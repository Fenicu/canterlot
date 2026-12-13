import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { page } from '../stubs/app-state.svelte.js';
import { followHistory } from '../stubs/app-navigation.js';

vi.mock('#lib/app/runtime.js', () => ({
	getRuntime: () => ({ journal: { ops: new Map(), retryNow: vi.fn() }, drafts: {} })
}));

const { default: Harness } = await import('./support/PendingPhoneHarness.svelte');

const openDialogs = () =>
	[...document.querySelectorAll<HTMLDialogElement>('dialog')].filter((node) => node.hasAttribute('open'));

function buttonIn(dialog: HTMLDialogElement, label: string): HTMLButtonElement {
	const found = [...dialog.querySelectorAll<HTMLButtonElement>('button')].find(
		(node) => node.getAttribute('aria-label') === label || node.textContent?.trim() === label
	);
	if (!found) throw new Error(`no button «${label}»`);
	return found;
}

function harnessButton(name: string): HTMLButtonElement {
	return document.querySelector<HTMLButtonElement>(`[data-harness="${name}"]`)!;
}

async function settle(): Promise<void> {
	await Promise.resolve();
	flushSync();
	await Promise.resolve();
	flushSync();
}

describe('timeline/PendingStrip phone sheet', () => {
	let instance: ReturnType<typeof mount> | undefined;
	let unfollow: () => void;

	beforeEach(() => {
		HTMLDialogElement.prototype.showModal = function () {
			this.setAttribute('open', '');
		};
		HTMLDialogElement.prototype.close = function () {
			this.removeAttribute('open');
		};
		Element.prototype.getAnimations = () => [];
		page.state = {};
		unfollow = followHistory();
	});

	afterEach(async () => {
		if (instance) await unmount(instance);
		instance = undefined;
		unfollow();
		history.replaceState(null, '');
		document.body.replaceChildren();
	});

	function show(withScheduled = false): HTMLElement {
		const target = document.createElement('div');
		document.body.appendChild(target);
		instance = mount(Harness, { target, props: { withScheduled } });
		flushSync();
		return target;
	}

	async function openQueue(): Promise<HTMLDialogElement> {
		const trigger = harnessButton('open');
		trigger.focus();
		trigger.click();
		await settle();
		await vi.waitFor(() => expect(openDialogs()).toHaveLength(1));
		return openDialogs()[0]!;
	}

	it('edit_text_survives_arrivals_close_reopen_and_layout_flip', async () => {
		show();
		const dialog = await openQueue();
		expect(dialog.textContent).toContain('Очередь сообщений');

		buttonIn(dialog, 'Изменить: первое').click();
		await settle();
		const editor = dialog.querySelector<HTMLTextAreaElement>('textarea')!;
		editor.focus();
		editor.value = 'первое правлю';
		editor.dispatchEvent(new Event('input', { bubbles: true }));
		flushSync();

		// Пришедшее сообщение не уводит фокус и не сбрасывает правку.
		harnessButton('add').click();
		await settle();
		expect(dialog.textContent).toContain('пришедшее позже');
		expect(document.activeElement).toBe(editor);
		expect(editor.value).toBe('первое правлю');

		// Закрытие и повторное открытие не теряют несохранённый текст.
		buttonIn(dialog, 'Закрыть').click();
		await settle();
		await vi.waitFor(() => expect(openDialogs()).toHaveLength(0));
		// Фокус вернулся на кнопку, открывшую лист.
		expect(document.activeElement).toBe(harnessButton('open'));

		const reopened = await openQueue();
		await settle();
		expect(reopened.querySelector<HTMLTextAreaElement>('textarea')?.value).toBe('первое правлю');

		// Смена вида на десктопный и обратно не размонтирует состояние правки.
		harnessButton('flip').click();
		await settle();
		expect(document.querySelector<HTMLTextAreaElement>('textarea')?.value).toBe('первое правлю');
		harnessButton('flip').click();
		await settle();
		const again = await openQueue();
		expect(again.querySelector<HTMLTextAreaElement>('textarea')?.value).toBe('первое правлю');
	});

	it('scheduled_edit_is_a_nested_sheet_over_the_queue_sheet', async () => {
		show(true);
		const dialog = await openQueue();
		buttonIn(dialog, 'Изменить: отложенное').click();
		await settle();
		await vi.waitFor(() => expect(openDialogs()).toHaveLength(2));
		const nested = openDialogs().at(-1)!;
		expect(nested.textContent).toContain('Изменить отправку');

		buttonIn(nested, 'Закрыть').click();
		await settle();
		await vi.waitFor(() => expect(openDialogs()).toHaveLength(1));
		// Нижний лист очереди остался открыт: возврат из вложенной формы чат не закрывает.
		expect(openDialogs()[0]).toBe(dialog);
	});

	it('android_back_closes_the_sheet_and_releases_its_history_entry', async () => {
		show();
		await openQueue();
		await vi.waitFor(() => expect(page.state.sheet).toBeDefined());
		history.back();
		await settle();
		await vi.waitFor(() => expect(openDialogs()).toHaveLength(0));
		await vi.waitFor(() => expect(page.state.sheet).toBeUndefined());
	});
});
