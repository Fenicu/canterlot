import { mkdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const SHOTS = resolve(process.cwd(), '../.superpowers/notes/quota-302');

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
	const phone = await page.evaluate(() => document.documentElement.clientWidth < 704);
	if (phone) await locator.tap();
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

test('резерв: показать условия, подтвердить точное доказательство и потратить один раз', async ({
	page
}, testInfo) => {
	const phone = testInfo.project.name === 'phone';
	const width = phone ? 360 : 1440;
	await page.setViewportSize({ width, height: phone ? 800 : 900 });
	mkdirSync(SHOTS, { recursive: true });
	const { api, id, resetAt } = await boot(page);
	const action = page.getByRole('button', { name: 'Продолжить, тратя резерв' });
	await expect(page.getByRole('heading', { name: /недельный лимит Claude 93%/ })).toBeVisible();

	await tapOrClick(page, action);
	const confirm = page.getByRole('group', { name: 'Подтверждение резерва' });
	await expect(confirm).toBeVisible();
	await expect(confirm).toContainText('Claude Max · work');
	await expect(confirm).toContainText('opus-5.5');
	await expect(confirm).toContainText('Остаток недели: 3,5%');
	await expect(confirm).toContainText('Резерв владельца: 7% (порог расхода 93%)');
	await expect(confirm).toContainText('Сброс недели:');
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	await page.screenshot({
		path: join(SHOTS, `reserve-confirm-${testInfo.project.name}-${width}.png`),
		fullPage: true
	});
	const confirmButton = confirm.getByRole('button', { name: 'Подтвердить и продолжить' });
	if (phone) {
		const box = await confirmButton.boundingBox();
		expect(box?.height ?? 0).toBeGreaterThanOrEqual(44);
		await confirmButton.tap();
	} else {
		await confirmButton.click();
	}
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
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
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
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
	const stale = page.getByRole('group', { name: 'Условия резерва устарели' });
	await expect(stale).toBeVisible();
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toHaveCount(0);
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	await page.screenshot({
		path: join(SHOTS, `reserve-stale-${testInfo.project.name}-${width}.png`),
		fullPage: true
	});

	// После обновления условий старое доказательство на сервере отвергается без побочных эффектов.
	await tapOrClick(page, stale.getByRole('button', { name: 'Обновить условия' }));
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 2, prepare: 0, spend: 0 });
	detail._reserveHoldGeneration = 2;
	await tapOrClick(
		page,
		page
			.getByRole('group', { name: 'Подтверждение резерва' })
			.getByRole('button', { name: 'Подтвердить и продолжить' })
	);
	await expect(page.getByRole('group', { name: 'Условия резерва устарели' })).toContainText(
		'Условия резерва изменились'
	);
	expect(counts(api)).toEqual({ get: 2, prepare: 0, spend: 1 });
	expect(api.reserveSpendApplied).toBe(0);

	await tapOrClick(
		page,
		page
			.getByRole('group', { name: 'Условия резерва устарели' })
			.getByRole('button', { name: 'Обновить условия' })
	);
	await expect(page.getByRole('group', { name: 'Подтверждение резерва' })).toBeVisible();
	expect(counts(api)).toEqual({ get: 3, prepare: 0, spend: 1 });
	await tapOrClick(
		page,
		page
			.getByRole('group', { name: 'Подтверждение резерва' })
			.getByRole('button', { name: 'Подтвердить и продолжить' })
	);
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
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
	const confirm = page.getByRole('group', { name: 'Подтверждение резерва' });
	await expect(confirm).toBeVisible();
	expect(counts(api)).toEqual({ get: 1, prepare: 1, spend: 0 });
	expect(api.reserveSpendApplied).toBe(0);
	expect((api.details.get(id) as Detail).queue?.hold_reasons?.length).toBe(1);
	await tapOrClick(page, confirm.getByRole('button', { name: 'Отмена' }));
	await expect(confirm).toHaveCount(0);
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
	const confirm = page.getByRole('group', { name: 'Подтверждение резерва' });
	await expect(confirm).toBeVisible();
	api.reserveDropSpendResponseOnce = true;
	const button = confirm.getByRole('button', { name: 'Подтвердить и продолжить' });
	// Два синхронных нажатия в одном кадре: второе не должно отправить второй запрос.
	await button.evaluate((element) => {
		(element as HTMLButtonElement).click();
		(element as HTMLButtonElement).click();
	});
	await expect(confirm.getByRole('alert')).toContainText('Связь прервалась');
	expect(counts(api)).toEqual({ get: 1, prepare: 0, spend: 1 });
	expect(api.reserveSpendApplied).toBe(1);
	await expect(confirm).toBeVisible();
	await tapOrClick(page, confirm.getByRole('button', { name: 'Подтвердить и продолжить' }));
	await expect(page.getByRole('button', { name: 'Продолжить, тратя резерв' })).toHaveCount(0);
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
