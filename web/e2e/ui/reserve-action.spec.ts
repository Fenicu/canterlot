import { mkdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test, toggleChatTheme } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const SHOTS = resolve(process.cwd(), '../.superpowers/notes/quota-303/recheck');

type Detail = Record<string, unknown> & {
	_reservePrepareRequired?: boolean;
	_reserveHoldGeneration?: number;
	queue?: {
		hold_reasons?: { reason?: string; provider?: string; account?: string; resets_at?: string }[];
		pause_reasons?: unknown[];
		run_slot?: string;
	};
};

function seedReserve(api: FakeHubApi, prepareRequired = false) {
	const resetAt = new Date(Date.now() + 2 * 86_400_000).toISOString();
	const id = seedConversation(api, {
		title: 'Сессия с недельным резервом',
		model: 'opus-5.5',
		harness: { id: 'claude', title: 'Claude', provider: 'anthropic' },
		queue: {
			queued: 1,
			pause_reasons: [],
			hold_reasons: [
				{
					reason: 'weekly_reserve',
					provider: 'claude',
					account: 'work',
					resets_at: resetAt
				}
			]
		},
		crunch: { enabled: false }
	});
	const detail = api.details.get(id) as Detail;
	if (prepareRequired) detail._reservePrepareRequired = true;
	api.limits = [
		{
			provider: 'claude',
			account: 'work',
			weekly: {
				used_permille: 965,
				resets_at: resetAt,
				observed_at: new Date().toISOString()
			},
			weekly_reserve_active: true,
			weekly_resets_at: resetAt
		}
	];
	api.limitSettings = {
		warn_remaining_pct: 20,
		danger_remaining_pct: 5,
		reserve_remaining_pct: 7
	};
	return { id, resetAt };
}

async function boot(page: Page, prepareRequired = false) {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const { id, resetAt } = seedReserve(api, prepareRequired);
	await installChatRoutes(page, hub, api, OWNER);
	await page.goto(`/c/${id}`);
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toBeVisible({
		timeout: 15_000
	});
	return { hub, api, id, resetAt };
}

async function tapOrClick(page: Page, locator: Locator) {
	const touch = await page.evaluate(() =>
		window.matchMedia('(pointer: coarse)').matches || navigator.maxTouchPoints > 0
	);
	if (touch) await locator.tap();
	else await locator.click();
}

function counts(api: FakeHubApi) {
	return {
		get: api.reserveCalls.filter((call) => call.kind === 'get').length,
		prepare: api.reserveCalls.filter((call) => call.kind === 'prepare').length,
		spend: api.reserveCalls.filter((call) => call.kind === 'spend').length
	};
}

function emitHolds(api: FakeHubApi, id: string, detail: Detail) {
	const queue = detail.queue ?? {};
	api.hub.append(`conversation:${id}`, {
		kind: 'queue_state_changed',
		conversation_id: id,
		payload: {
			pause_reasons: queue.pause_reasons ?? [],
			hold_reasons: queue.hold_reasons ?? [],
			run_slot: queue.run_slot ?? 'free'
		}
	});
	api.hub.flush();
}

function reserveDialog(page: Page) {
	return page.getByRole('dialog', { name: 'Подтверждение резерва' });
}

async function gateNextSpendGet(page: Page) {
	let releaseGate: () => void = () => undefined;
	const gate = new Promise<void>((resolveGate) => {
		releaseGate = resolveGate;
	});
	let seenResolve: () => void = () => undefined;
	const seen = new Promise<void>((resolveSeen) => {
		seenResolve = resolveSeen;
	});
	await page.route(/\/api\/v1\/conversations\/[^/]+\/spend-reserve$/, async (route) => {
		if (route.request().method() !== 'GET') return route.fallback();
		seenResolve();
		await gate;
		await route.fallback();
	});
	return { seen, release: releaseGate };
}

async function expectSheetUsable(page: Page, dialog: Locator, label: string) {
	const report = await dialog.evaluate((root) => {
		const viewportWidth = document.documentElement.clientWidth;
		const viewportHeight = document.documentElement.clientHeight;
		const rootRect = root.getBoundingClientRect();
		const body = root.querySelector<HTMLElement>('.body');
		const buttons = [...root.querySelectorAll<HTMLButtonElement>('button')]
			.filter((button) => {
				const rect = button.getBoundingClientRect();
				return rect.width > 0 && rect.height > 0 && getComputedStyle(button).visibility !== 'hidden';
			})
			.map((button) => {
				const rect = button.getBoundingClientRect();
				const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
				return {
					name: button.getAttribute('aria-label') || (button.textContent ?? '').replace(/\s+/g, ' ').trim(),
					left: rect.left,
					right: rect.right,
					top: rect.top,
					bottom: rect.bottom,
					height: rect.height,
					width: rect.width,
					hit: Boolean(hit && (hit === button || button.contains(hit)))
				};
			});
		const subtitle = root.querySelector('.titles p');
		const subtitleRect = subtitle?.getBoundingClientRect();
		return {
			viewportWidth,
			viewportHeight,
			docOverflow: document.documentElement.scrollWidth - viewportWidth,
			dialogLeft: rootRect.left,
			dialogRight: rootRect.right,
			dialogTop: rootRect.top,
			dialogBottom: rootRect.bottom,
			dialogOverflow: root.scrollWidth - root.clientWidth,
			bodyOverflow: body ? body.scrollWidth - body.clientWidth : 0,
			buttons,
			subtitleTop: subtitleRect?.top ?? Number.NaN,
			subtitleText: subtitle?.textContent ?? ''
		};
	});
	expect(report.docOverflow, `${label}: horizontal page overflow`).toBeLessThanOrEqual(1);
	expect(report.dialogOverflow, `${label}: horizontal dialog overflow`).toBeLessThanOrEqual(1);
	expect(report.bodyOverflow, `${label}: horizontal body overflow`).toBeLessThanOrEqual(1);
	expect(report.dialogLeft, `${label}: left edge`).toBeGreaterThanOrEqual(-1);
	expect(report.dialogRight, `${label}: right edge`).toBeLessThanOrEqual(report.viewportWidth + 1);
	expect(report.dialogTop, `${label}: top edge`).toBeGreaterThanOrEqual(-1);
	expect(report.dialogBottom, `${label}: bottom edge`).toBeLessThanOrEqual(report.viewportHeight + 1);
	expect(report.subtitleText, `${label}: identity visible first`).toContain('Claude Max · work');
	expect(report.subtitleTop, `${label}: identity top`).toBeGreaterThan(0);
	const primary = report.buttons.find((button) => button.name === 'Подтвердить и продолжить');
	expect(primary, `${label}: primary action`).toBeTruthy();
	for (const button of report.buttons) {
		expect(button.height, `${label}: ${button.name} height`).toBeGreaterThanOrEqual(43.5);
		expect(button.top, `${label}: ${button.name} top`).toBeGreaterThanOrEqual(0);
		expect(button.bottom, `${label}: ${button.name} bottom`).toBeLessThanOrEqual(report.viewportHeight + 1);
		expect(button.left, `${label}: ${button.name} left`).toBeGreaterThanOrEqual(-1);
		expect(button.right, `${label}: ${button.name} right`).toBeLessThanOrEqual(report.viewportWidth + 1);
		expect(button.hit, `${label}: ${button.name} hit-test`).toBe(true);
	}
}

async function setTheme(page: Page, theme: 'dark' | 'light') {
	if ((await page.locator('html').getAttribute('data-theme')) !== theme) await toggleChatTheme(page);
	await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

test('резерв: показать условия, подтвердить точное доказательство и потратить один раз', async ({
	page
}, testInfo) => {
	const phone = testInfo.project.name === 'phone';
	const width = phone ? 360 : 1440;
	await page.setViewportSize({ width, height: phone ? 800 : 900 });
	mkdirSync(SHOTS, { recursive: true });
	const { api, id, resetAt } = await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	const heading = page.getByRole('heading', { name: /недельный резерв Claude · work — порог расхода 93%/ });
	await expect(heading).toBeVisible();
	await expect(heading).not.toContainText('95%');
	await expect(heading).not.toContainText('3,5%');

	await tapOrClick(page, action);
	const dialog = reserveDialog(page);
	await expect(dialog).toBeVisible();
	await expect(dialog).toContainText('Claude Max · work');
	await expect(dialog).toContainText('opus-5.5');
	await expect(dialog).toContainText('Остаток недели: 3,5%');
	await expect(dialog).toContainText('Порог резерва: расход 93%, оставить 7% недели');
	await expect(dialog).toContainText('Сброс недели:');
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	await page.screenshot({
		path: join(SHOTS, `reserve-sheet-${testInfo.project.name}-${width}.png`),
		fullPage: false
	});
	const confirm = dialog.getByRole('group', { name: 'Подтверждение резерва' });
	await expect(confirm).toBeVisible();
	const confirmButton = dialog.getByRole('button', { name: 'Подтвердить и продолжить' });
	if (phone) {
		const box = await confirmButton.boundingBox();
		expect(box?.height ?? 0).toBeGreaterThanOrEqual(44);
		await confirmButton.tap();
	} else {
		await confirmButton.click();
	}
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
	await expect(dialog).toBeHidden();
	await expect
		.poll(() => ({
			counts: counts(api),
			applied: api.reserveSpendApplied,
			holds: (api.details.get(id) as Detail).queue?.hold_reasons?.length ?? 0
		}))
		.toEqual({ counts: { get: 1, prepare: 0, spend: 1 }, applied: 1, holds: 0 });
	const spendCall = api.reserveCalls.find((call) => call.kind === 'spend');
	expect(spendCall?.proof?.subscription).toBe('claude');
	expect(spendCall?.proof?.account).toBe('work');
	expect(spendCall?.proof?.effective_model).toBe('opus-5.5');
	expect(Date.parse(resetAt)).toBeGreaterThan(Date.now());
});

test('резерв: устаревшая карточка инвалидируется, сервер отвергает старое доказательство, повторное условие работает', async ({
	page
}, testInfo) => {
	const phone = testInfo.project.name === 'phone';
	const width = phone ? 384 : 1440;
	await page.setViewportSize({ width, height: phone ? 800 : 900 });
	mkdirSync(SHOTS, { recursive: true });
	const { api, id } = await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	await tapOrClick(page, action);
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });

	// Внешнее изменение удержания инвалидирует открытое подтверждение и не тратит резерв.
	const detail = api.details.get(id) as Detail;
	const currentHolds = detail.queue?.hold_reasons ?? [];
	detail.queue = {
		...detail.queue,
		hold_reasons: currentHolds.map((hold) => ({
			...hold,
			resets_at: new Date(Date.now() + 3 * 86_400_000).toISOString()
		}))
	};
	emitHolds(api, id, detail);
	const stale = dialog.getByRole('group', { name: 'Условия резерва устарели' });
	await expect(stale).toBeVisible();
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	await page.screenshot({
		path: join(SHOTS, `reserve-stale-${testInfo.project.name}-${width}.png`),
		fullPage: false
	});

	// После обновления условий старое доказательство на сервере отвергается без побочных эффектов.
	await tapOrClick(page, dialog.getByRole('button', { name: 'Обновить условия' }));
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 2, prepare: 0, spend: 0 });
	detail._reserveHoldGeneration = 2;
	await tapOrClick(
		page,
		dialog.getByRole('button', { name: 'Подтвердить и продолжить' })
	);
	await expect(dialog.getByRole('group', { name: 'Условия резерва устарели' })).toContainText(
		'Условия резерва изменились'
	);
	expect(counts(api)).toEqual({ get: 2, prepare: 0, spend: 1 });
	expect(api.reserveSpendApplied).toBe(0);

	await tapOrClick(
		page,
		dialog.getByRole('button', { name: 'Обновить условия' })
	);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 3, prepare: 0, spend: 1 });
	await tapOrClick(
		page,
		dialog.getByRole('button', { name: 'Подтвердить и продолжить' })
	);
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
	await expect(dialog).toBeHidden();
	await expect
		.poll(() => ({ counts: counts(api), applied: api.reserveSpendApplied }))
		.toEqual({ counts: { get: 3, prepare: 0, spend: 2 }, applied: 1 });
});

test('резерв: старая запись готовится отдельным запросом без расхода', async ({
	page
}, testInfo) => {
	const phone = testInfo.project.name === 'phone';
	const width = phone ? 360 : 1440;
	await page.setViewportSize({ width, height: phone ? 800 : 900 });
	const { api, id } = await boot(page, true);
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 1, prepare: 1, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	expect((api.details.get(id) as Detail).queue?.hold_reasons?.length).toBe(1);
	await tapOrClick(page, dialog.getByRole('button', { name: 'Отмена' }));
	await expect(dialog).toBeHidden();
	expect(counts(api)).toEqual({ get: 1, prepare: 1, spend: 0 });
});

test('резерв: двойное нажатие и потерянный ответ не применяют действие дважды', async ({
	page
}, testInfo) => {
	const phone = testInfo.project.name === 'phone';
	const width = phone ? 360 : 1440;
	await page.setViewportSize({ width, height: phone ? 800 : 900 });
	const { api, id } = await boot(page);
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	api.reserveDropSpendResponseOnce = true;
	const button = dialog.getByRole('button', { name: 'Подтвердить и продолжить' });
	// Два синхронных нажатия в одном кадре: второе не должно отправить второй запрос.
	await button.evaluate((element) => {
		(element as HTMLButtonElement).click();
		(element as HTMLButtonElement).click();
	});
	await expect(dialog.getByRole('alert')).toContainText('Связь прервалась');
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 1 });
	expect(api.reserveSpendApplied).toBe(1);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	await tapOrClick(page, dialog.getByRole('button', { name: 'Подтвердить и продолжить' }));
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
	await expect(dialog).toBeHidden();
	await expect
		.poll(() => ({ counts: counts(api), applied: api.reserveSpendApplied }))
		.toEqual({ counts: { get: 1, prepare: 0, spend: 2 }, applied: 1 });
	const spendKeys = api.reserveCalls
		.filter((call) => call.kind === 'spend')
		.map((call) => call.key);
	expect(spendKeys).toHaveLength(2);
	expect(spendKeys[0]).toBe(spendKeys[1]);
	expect((api.details.get(id) as Detail).queue?.hold_reasons?.length).toBe(0);
});

test('резерв: действия и идентичность видны без прокрутки на 360/384/390/412, 125% и в обеих темах', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'phone', 'phone geometry');
	mkdirSync(SHOTS, { recursive: true });
	await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	const dialog = reserveDialog(page);
	for (const config of [
		{ width: 360, height: 800, font: '125%', theme: 'dark' as const },
		{ width: 360, height: 800, font: '100%', theme: 'light' as const },
		{ width: 384, height: 800, font: '100%', theme: 'dark' as const },
		{ width: 390, height: 800, font: '125%', theme: 'light' as const },
		{ width: 412, height: 800, font: '125%', theme: 'dark' as const },
		{ width: 412, height: 800, font: '100%', theme: 'light' as const }
	]) {
		await page.setViewportSize({ width: config.width, height: config.height });
		await page.evaluate((font) => {
			document.documentElement.style.fontSize = font;
		}, config.font);
		await setTheme(page, config.theme);
		await expect(action).toBeVisible();
		await action.tap();
		await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
		await expectSheetUsable(page, dialog, `${config.width}/${config.font}/${config.theme}`);
		if (config.width === 360 && config.font === '125%') {
			await page.screenshot({
				path: join(SHOTS, 'reserve-sheet-360-125-dark.png'),
				fullPage: false
			});
		}
		if (config.width === 412 && config.font === '125%') {
			await page.screenshot({
				path: join(SHOTS, 'reserve-sheet-412-125-dark.png'),
				fullPage: false
			});
		}
		await dialog.getByRole('button', { name: 'Отмена' }).tap();
		await expect(dialog).toBeHidden();
	}
});

test('резерв: на столе Firefox подтверждение и обе кнопки видны в обеих темах', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'desktop browser check');
	await page.setViewportSize({ width: 1440, height: 900 });
	mkdirSync(SHOTS, { recursive: true });
	await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	const dialog = reserveDialog(page);
	for (const theme of ['dark', 'light'] as const) {
		await setTheme(page, theme);
		await action.click();
		await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
		await expectSheetUsable(page, dialog, `desktop/${theme}`);
		if (theme === 'light') {
			await page.screenshot({
				path: join(SHOTS, 'reserve-sheet-desktop-light.png'),
				fullPage: false
			});
		}
		await dialog.getByRole('button', { name: 'Отмена' }).click();
		await expect(dialog).toBeHidden();
	}
});

test('резерв: поздний GET после отмены не открывает подтверждение', async ({ page }) => {
	await page.setViewportSize({ width: 360, height: 800 });
	const { api } = await boot(page);
	const gate = await gateNextSpendGet(page);
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	await gate.seen;
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('status')).toContainText('Проверяем условия резерва');
	await expect(dialog.getByRole('button', { name: 'Отмена' })).toBeVisible();
	await tapOrClick(page, dialog.getByRole('button', { name: 'Отмена' }));
	await expect(dialog).toBeHidden();
	gate.release();
	await expect.poll(() => counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	await expect(dialog).toBeHidden();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
});

test('резерв: переподключение инвалидирует ожидающий GET и не запускает подготовку', async ({
	page
}) => {
	await page.setViewportSize({ width: 390, height: 800 });
	const { hub, api } = await boot(page, true);
	const gate = await gateNextSpendGet(page);
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	await gate.seen;
	await expect(reserveDialog(page).getByRole('status')).toContainText('Проверяем условия резерва');

	hub.acceptConnections = false;
	hub.chaos.cut();
	const stale = reserveDialog(page).getByRole('group', { name: 'Условия резерва устарели' });
	await expect(stale).toBeVisible();
	expect(counts(api)).toEqual({ get: 0, prepare: 0, spend: 0 });

	hub.acceptConnections = true;
	await page.evaluate(() => {
		window.dispatchEvent(new Event('online'));
	});
	gate.release();
	await expect.poll(() => counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	await expect(stale).toBeVisible();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
	expect(api.reserveSpendApplied).toBe(0);

	await tapOrClick(page, reserveDialog(page).getByRole('button', { name: 'Обновить условия' }));
	await expect(reserveDialog(page).getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 2, prepare: 1, spend: 0 });
});

test('резерв: смена контекста и возврат не продвигают старый GET', async ({ page }) => {
	await page.setViewportSize({ width: 412, height: 800 });
	const { api, id, resetAt } = await boot(page);
	const gate = await gateNextSpendGet(page);
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	await gate.seen;
	const detail = api.details.get(id) as Detail;
	const original = detail.queue?.hold_reasons ?? [];
	detail.queue = {
		...detail.queue,
		hold_reasons: original.map((hold) => ({
			...hold,
			resets_at: new Date(Date.now() + 5 * 86_400_000).toISOString()
		}))
	};
	emitHolds(api, id, detail);
	const stale = reserveDialog(page).getByRole('group', { name: 'Условия резерва устарели' });
	await expect(stale).toBeVisible();
	// Возврат к прежней подписи контекста не делает старый запрос актуальным.
	detail.queue = { ...detail.queue, hold_reasons: original.map((hold) => ({ ...hold, resets_at: resetAt })) };
	emitHolds(api, id, detail);
	gate.release();
	await expect.poll(() => counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	await expect(stale).toBeVisible();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
});

test('резерв: Back закрывает лист, возвращает фокус и поздний GET не всплывает', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'phone', 'phone back check');
	await page.setViewportSize({ width: 384, height: 800 });
	const { api } = await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	const gate = await gateNextSpendGet(page);
	await action.focus();
	await page.keyboard.press('Enter');
	await gate.seen;
	await expect(reserveDialog(page)).toBeVisible();
	await page.goBack();
	await expect(reserveDialog(page)).toBeHidden();
	await expect(action).toBeFocused();
	await expect(page).toHaveURL(/\/c\/[^/]+$/);
	gate.release();
	await expect.poll(() => counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
});

test('резерв: недоступность не выдаёт паузу за снятую, даёт проверить снова и закрыть', async ({
	page
}) => {
	await page.setViewportSize({ width: 360, height: 800 });
	const { api, id } = await boot(page);
	const original = api.reserveHoldView.bind(api);
	let available = false;
	api.reserveHoldView = (conversation, record = true) => {
		if (!available && conversation === id) {
			if (record) api.reserveCalls.push({ kind: 'get', conversation });
			return { conversation_id: conversation, state: 'not_held' as const, proof: null, details: null };
		}
		return original(conversation, record);
	};
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	await tapOrClick(page, action);
	const dialog = reserveDialog(page);
	await expect(dialog).toBeVisible();
	await expect(dialog.getByRole('group', { name: 'Резерв сейчас недоступен' })).toContainText(
		'Резерв сейчас недоступен. Проверьте лимиты и условия паузы.'
	);
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
	await expect(dialog.getByRole('button', { name: 'Проверить снова' })).toBeVisible();
	await expect(dialog.locator('.sheet-footer').getByRole('button', { name: 'Закрыть' })).toBeVisible();
	await expect(page.getByText('Пауза уже снята')).toHaveCount(0);
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	expect((api.details.get(id) as Detail).queue?.hold_reasons?.length).toBe(1);

	// Повторная проверка только читает состояние и не запускает трату или подготовку.
	await tapOrClick(page, dialog.getByRole('button', { name: 'Проверить снова' }));
	await expect(dialog.getByRole('group', { name: 'Резерв сейчас недоступен' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 2, prepare: 0, spend: 0 });

	await tapOrClick(page, dialog.locator('.sheet-footer').getByRole('button', { name: 'Закрыть' }));
	await expect(dialog).toBeHidden();
	await expect(page.getByText('Резерв сейчас недоступен')).toHaveCount(0);
	await expect(action).toBeVisible();
	expect(api.reserveSpendApplied).toBe(0);

	// Если резерв снова доступен, явная проверка открывает подтверждение, а не автоматическую трату.
	await tapOrClick(page, action);
	await expect(dialog.getByRole('group', { name: 'Резерв сейчас недоступен' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 3, prepare: 0, spend: 0 });
	available = true;
	await tapOrClick(page, dialog.getByRole('button', { name: 'Проверить снова' }));
	await expect(dialog.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 4, prepare: 0, spend: 0 });
	await tapOrClick(page, dialog.getByRole('button', { name: 'Отмена' }));
	await expect(dialog).toBeHidden();
	expect(api.reserveSpendApplied).toBe(0);
});

test('резерв: отмена на медленной сети и смена чата не оставляют поздний ответ недоступности', async ({
	page
}) => {
	await page.setViewportSize({ width: 384, height: 800 });
	const { api, id } = await boot(page);
	const other = seedConversation(api, {
		title: 'Другая сессия',
		model: 'opus-5.5',
		harness: { id: 'claude', title: 'Claude', provider: 'anthropic' },
		queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
		crunch: { enabled: false }
	});
	const original = api.reserveHoldView.bind(api);
	api.reserveHoldView = (conversation, record = true) => {
		if (conversation === id) {
			if (record) api.reserveCalls.push({ kind: 'get', conversation });
			return { conversation_id: conversation, state: 'not_held' as const, proof: null, details: null };
		}
		return original(conversation, record);
	};
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	const gate = await gateNextSpendGet(page);
	await tapOrClick(page, action);
	await gate.seen;
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('status')).toContainText('Проверяем условия резерва');
	await tapOrClick(page, dialog.getByRole('button', { name: 'Отмена' }));
	await expect(dialog).toBeHidden();
	gate.release();
	await expect.poll(() => counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	await expect(dialog).toBeHidden();
	await expect(page.getByText('Резерв сейчас недоступен')).toHaveCount(0);
	await expect(action).toBeVisible();

	await tapOrClick(page, action);
	await expect(dialog.getByRole('group', { name: 'Резерв сейчас недоступен' })).toBeVisible();
	await page.goto(`/c/${other}`);
	await expect(page.locator('section.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
	await expect(reserveDialog(page)).toBeHidden();
	await expect(page.getByText('Резерв сейчас недоступен')).toHaveCount(0);
	await page.goto(`/c/${id}`);
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toBeVisible();
	await expect(reserveDialog(page)).toBeHidden();
	await expect(page.getByText('Резерв сейчас недоступен')).toHaveCount(0);
	expect(api.reserveSpendApplied).toBe(0);
});

test('резерв: поздний сетевой сбой после закрытия листа не всплывает на экране', async ({
	page
}) => {
	await page.setViewportSize({ width: 412, height: 800 });
	const { api } = await boot(page);
	let releaseFailure: () => void = () => undefined;
	const failureGate = new Promise<void>((resolveGate) => {
		releaseFailure = resolveGate;
	});
	let seenResolve: () => void = () => undefined;
	const seen = new Promise<void>((resolveSeen) => {
		seenResolve = resolveSeen;
	});
	await page.route(/\/api\/v1\/conversations\/[^/]+\/spend-reserve$/, async (route) => {
		if (route.request().method() !== 'GET') return route.fallback();
		seenResolve();
		await failureGate;
		await route.abort('failed');
	});
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	await tapOrClick(page, action);
	await seen;
	const dialog = reserveDialog(page);
	await expect(dialog.getByRole('status')).toContainText('Проверяем условия резерва');
	await tapOrClick(page, dialog.getByRole('button', { name: 'Отмена' }));
	await expect(dialog).toBeHidden();
	releaseFailure();
	await expect(page.getByText('Не удалось проверить условия резерва')).toHaveCount(0);
	await expect(dialog).toBeHidden();
	await expect(action).toBeVisible();
	await expect(page.getByText('Резерв сейчас недоступен')).toHaveCount(0);
	expect(counts(api)).toEqual({ get: 0, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
});

test('резерв: подтверждение не перетекает в другую сессию', async ({ page }) => {
	await page.setViewportSize({ width: 360, height: 800 });
	const { api, id } = await boot(page);
	const other = seedConversation(api, {
		title: 'Другая сессия',
		model: 'opus-5.5',
		harness: { id: 'claude', title: 'Claude', provider: 'anthropic' },
		queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
		crunch: { enabled: false }
	});
	await tapOrClick(page, page.getByRole('button', { name: 'Продолжить, тратя резерв' }));
	await expect(reserveDialog(page).getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	await page.goto(`/c/${other}`);
	await expect(page.locator('section.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
	await expect(page.getByRole('dialog', { name: 'Подтверждение резерва' })).toBeHidden();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
	expect(api.reserveSpendApplied).toBe(0);
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	// На исходной сессии подтверждение тоже не осталось открытым.
	await page.goto(`/c/${id}`);
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toBeVisible();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
});
