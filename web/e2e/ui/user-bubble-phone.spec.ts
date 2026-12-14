import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory, seedInput, type HistoryInput } from '../../testing/fake-hub/seed';
import { expect, resizeViewport, test } from './fixtures';

// Компактный пузырь владельца на телефоне: принятое сообщение одной строкой, действия — в меню «⋯».
// Геометрию считает только браузер: jsdom переносы и размеры текста не меряет.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const AT = '2026-12-14T14:29:00.000Z';

function input(api: FakeHubApi, seq: string, text: string, patch: Partial<HistoryInput> = {}): HistoryInput {
	return {
		kind: 'input',
		id: api.id(),
		idempotency_key: `bubble-${seq}`,
		state: 'accepted',
		content: [{ type: 'text', text }],
		attachments: [],
		created_seq: seq,
		feed_seq: seq,
		created_at: AT,
		retry_of: null,
		origin: null,
		revision: 1,
		...patch
	};
}

async function boot(page: Page, seeds: (api: FakeHubApi, conversation: string) => void, theme: string = 'light') {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const machine = seedMachine(api, {
		id: api.id(),
		name: 'workstation',
		harnesses: [
			{
				id: 'claude_code',
				title: 'Claude Code',
				provider: 'claude',
				models: [{ id: 'opus', title: 'Opus', efforts: ['high'] }],
				permission_modes: ['bypass']
			}
		]
	});
	machine.capabilities = ['pilot_v1'];
	const conversation = seedConversation(api, {
		title: 'Разбор очереди',
		machine: { id: machine.id, name: machine.name },
		harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
		model: 'opus',
		effort: 'high',
		permission_mode: 'bypass'
	});
	seedHistory(api, conversation, 1);
	seeds(api, conversation);
	await installChatRoutes(page, hub, api, OWNER);
	await page.addInitScript((value) => localStorage.setItem('canterlot.theme', value), theme);
	await page.goto(`/c/${conversation}`);
	await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
	return { api, conversation };
}

const bubbleFor = (page: Page, text: string) =>
	page.locator('article.bubble').filter({ has: page.locator('.text', { hasText: text }) });

test('короткое принятое сообщение на телефоне — одна строка с временем и «⋯»', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
		seedInput(api, conversation, input(api, '4', 'длинный текст, который переносится на две строки ленты и не влезает в одну'));
		seedInput(api, conversation, input(api, '6', 'супердлинноесловорадостьсупердлинноесловорадостьсупердлинноесловорадость', {
			attachments: [{ attachment_id: '00000000-0000-4000-8000-0000000000a1', name: 'notes.txt', mime: 'text/plain', size: 42, sha256: '', image: false }]
		}));
	});

	for (const width of [360, 384, 390, 412]) {
		await resizeViewport(page, { width, height: 915 });
		const bubble = bubbleFor(page, 'тест подсказок').first();
		await expect(bubble).toBeVisible();
		await expect(bubble.locator('.status')).not.toContainText('Принято');
		await expect(bubble.locator('.status')).not.toContainText('Агент работает');
		await expect(bubble.locator('.st')).toHaveCount(0);
		const box = (await bubble.boundingBox())!;
		const textBox = (await bubble.locator('.text').boundingBox())!;
		const timeBox = (await bubble.locator('.status time').boundingBox())!;
		const moreBox = (await bubble.getByRole('button', { name: 'Действия с сообщением' }).boundingBox())!;
		// Одна строка: текст, время и кнопка делят вертикальные полосы, высота — одна целевая.
		expect(Math.abs(timeBox.y - textBox.y), `ширина ${width}: время не на строке текста`).toBeLessThan(12);
		expect(Math.abs(moreBox.y - textBox.y), `ширина ${width}: «⋯» не на строке текста`).toBeLessThan(14);
		expect(box.height, `ширина ${width}: пузырь вырос выше одной строки`).toBeLessThanOrEqual(56);
		expect(box.width, `ширина ${width}: короткий пузырь шире компактного`).toBeLessThan(280);
		expect(moreBox.width, `ширина ${width}: цель «⋯» уже целевой`).toBeGreaterThanOrEqual(44);
		expect(moreBox.height, `ширина ${width}: цель «⋯» ниже целевой`).toBeGreaterThanOrEqual(44);
		if (width === 384) {
			mkdirSync('e2e/tmp', { recursive: true });
			await page.screenshot({ path: 'e2e/tmp/task285-phone-384.png' });
		}
	}

	// Длинный текст и длинное слово: лента не расползается вбок, время и «⋯» остаются доступны.
	const feed = await page.locator('.feed-wrap').evaluate((el) => ({ scroll: el.scrollWidth, client: el.clientWidth }));
	expect(feed.scroll, 'лента прокручивается вбок').toBeLessThanOrEqual(feed.client + 1);
	for (const text of ['длинный текст', 'супердлинноесловорадость']) {
		const bubble = bubbleFor(page, text).first();
		await expect(bubble).toBeVisible();
		await expect(bubble.getByRole('button', { name: 'Действия с сообщением' })).toBeVisible();
		await expect(bubble.locator('.status time')).toBeVisible();
	}
});

test('меню «⋯» открывается касанием и долгой выдержкой, действия зовут те же обработчики', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	});
	const bubble = bubbleFor(page, 'тест подсказок').first();
	const more = bubble.getByRole('button', { name: 'Действия с сообщением' });
	await expect(more).toBeVisible();

	await more.tap();
	const menu = page.getByRole('menu', { name: 'Действия с сообщением' });
	await expect(menu).toBeVisible();
	const items = await menu.getByRole('menuitem').allTextContents();
	expect(items.map((item) => item.trim())).toEqual(['Откатить сюда', 'Ветка отсюда', 'В избранное']);
	const menuBox = (await menu.boundingBox())!;
	const viewport = page.viewportSize()!;
	expect(menuBox.x, 'меню уехало за левый край').toBeGreaterThanOrEqual(0);
	expect(menuBox.x + menuBox.width, 'меню уехало за правый край').toBeLessThanOrEqual(viewport.width + 1);
	await page.screenshot({ path: 'e2e/tmp/task285-menu.png' });

	await menu.getByRole('menuitem', { name: 'Ветка отсюда' }).click();
	await expect(page.getByRole('dialog', { name: 'Ветка отсюда' })).toBeVisible({ timeout: 15_000 });
	await page.keyboard.press('Escape');
	await expect(page.getByRole('dialog', { name: 'Ветка отсюда' })).toBeHidden();

	// Долгая выдержка на тексте: настоящее касание через CDP, меню приходит само, без второго касания.
	const textBox = (await bubble.locator('.text').boundingBox())!;
	const client = await page.context().newCDPSession(page);
	await client.send('Input.dispatchTouchEvent', {
		type: 'touchStart',
		touchPoints: [{ x: textBox.x + 8, y: textBox.y + 8, id: 1 }]
	});
	await expect(menu).toBeVisible({ timeout: 5_000 });
	await client.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
	// Отпускание не должно снова закрыть меню или нажать пункт под пальцем.
	await expect(menu).toBeVisible();
	// Касание снаружи закрывает.
	await page.locator('.chat-header').tap();
	await expect(menu).toBeHidden();
});

test('отклонённое сообщение показывает статус и возврат в черновик, дорожки нет', async ({ page }) => {
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'не ушло тест', { state: 'rejected' }));
	});
	const bubble = bubbleFor(page, 'не ушло тест').first();
	await expect(bubble).toBeVisible();
	await expect(bubble.locator('.status')).toContainText('Отклонено');
	await expect(bubble.locator('.st')).toHaveCount(0);
	await expect(bubble.getByRole('button', { name: 'Вернуть в черновик' })).toBeVisible();
});

test('передающееся сообщение показывает дорожку этапа', async ({ page }) => {
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'ещё передаётся тест', { state: 'transmitting' }));
	});
	const bubble = bubbleFor(page, 'ещё передаётся тест').first();
	await expect(bubble).toBeVisible();
	await expect(bubble.locator('.st')).toBeVisible();
	await expect(bubble.locator('.st-status')).toContainText('Передаётся');
});

test('отправленное из поля ввода после принятия сжимается в одну строку', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	const { api, conversation } = await boot(page, () => undefined);
	// FakeHub сам ход не ведёт: принятое хабом состояние приносит событие после ответа на отправку.
	let sentId = '';
	let sentKey = '';
	await page.route('**/api/v1/conversations/*/inputs', async (route) => {
		if (route.request().method() !== 'POST') return route.fallback();
		sentId = crypto.randomUUID();
		sentKey = route.request().headers()['idempotency-key'] ?? '';
		await route.fulfill({ json: { id: sentId, idempotency_key: sentKey } });
	});
	const field = page.getByRole('textbox', { name: 'Сообщение' });
	await field.fill('тест подсказок');
	await page.locator('button.send').click();
	const bubble = bubbleFor(page, 'тест подсказок').first();
	await expect(bubble).toBeVisible();
	await expect.poll(() => sentId).not.toBe('');
	await expect.poll(() => api.hub.subscribed(`conversation:${conversation}`)).toBe(true);
	// События шлются по одному разу каждое; ожидание дальше — чистыми чтениями без побочных эффектов.
	api.hub.append(`conversation:${conversation}`, {
		kind: 'input_queued',
		conversation_id: conversation,
		payload: {
			input_id: sentId,
			input_seq: '90',
			idempotency_key: sentKey,
			state: 'queued',
			content: [{ type: 'text', text: 'тест подсказок' }]
		}
	});
	await expect.poll(() => bubble.getAttribute('data-state'), { timeout: 15_000 }).toBe('queued');
	api.hub.append(`conversation:${conversation}`, {
		kind: 'input_state_changed',
		conversation_id: conversation,
		payload: { input_id: sentId, state: 'accepted' }
	});
	await expect.poll(() => bubble.getAttribute('data-state'), { timeout: 15_000 }).toBe('accepted');
	await expect(bubble.locator('.st')).toBeHidden({ timeout: 15_000 });
	await expect(bubble.locator('.status')).not.toContainText('Принято');
	const box = (await bubble.boundingBox())!;
	expect(box.height, 'после принятия пузырь остался высоким').toBeLessThanOrEqual(56);
});

test('увеличенный шрифт не ломает одну строку короткого сообщения', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	});
	await page.evaluate(() => {
		document.documentElement.style.fontSize = '20px';
	});
	const bubble = bubbleFor(page, 'тест подсказок').first();
	await expect(bubble).toBeVisible();
	const feed = await page.locator('article.bubble').first().evaluate((el) => {
		const wrap = el.closest('.feed-wrap')!;
		return { scroll: wrap.scrollWidth, client: wrap.clientWidth };
	});
	expect(feed.scroll, 'лента прокручивается вбок при увеличенном шрифте').toBeLessThanOrEqual(feed.client + 1);
	await expect(bubble.locator('.status time')).toBeVisible();
	await expect(bubble.getByRole('button', { name: 'Действия с сообщением' })).toBeVisible();
	await page.screenshot({ path: 'e2e/tmp/task285-enlarged.png' });
});

test('тёмная тема: короткое принятое сообщение остаётся одной строкой', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	}, 'dark');
	const bubble = bubbleFor(page, 'тест подсказок').first();
	await expect(bubble).toBeVisible();
	const box = (await bubble.boundingBox())!;
	expect(box.height).toBeLessThanOrEqual(56);
	await page.screenshot({ path: 'e2e/tmp/task285-dark.png' });
});

test('на рабочем столе действия остаются значками, «⋯» скрыта, подписи успеха нет', async ({ page }) => {
	test.skip(test.info().project.name !== 'desktop', 'проверка рабочего стола');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	});
	const bubble = bubbleFor(page, 'тест подсказок').first();
	await expect(bubble).toBeVisible();
	await expect(bubble.locator('.status')).not.toContainText('Принято');
	await expect(bubble.getByRole('button', { name: 'Действия с сообщением' })).toBeHidden();
	await expect(bubble.getByRole('button', { name: 'Ветка отсюда' })).toBeVisible();
	await page.screenshot({ path: 'e2e/tmp/task285-desktop.png' });
});

interface MenuGeometry {
	feed: { top: number; bottom: number; left: number; right: number };
	scrollTop: number;
	items: { top: number; bottom: number; left: number; right: number; hit: boolean }[];
}

/** Геометрия меню против видимой ленты до любой автоматической прокрутки со стороны теста. */
async function menuGeometry(page: Page): Promise<MenuGeometry> {
	return page.evaluate(() => {
		const feed = document.querySelector('.feed')!;
		const fr = feed.getBoundingClientRect();
		const menu = document.querySelector('.bubble-menu')!;
		return {
			feed: { top: fr.top, bottom: fr.bottom, left: fr.left, right: fr.right },
			scrollTop: (feed as HTMLElement).scrollTop,
			items: [...menu.querySelectorAll('[role="menuitem"]')].map((el) => {
				const r = el.getBoundingClientRect();
				const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
				return {
					top: r.top, bottom: r.bottom, left: r.left, right: r.right,
					hit: hit !== null && (hit === el || el.contains(hit))
				};
			})
		};
	});
}

function expectMenuInsideFeed(geo: MenuGeometry) {
	expect(geo.items.length, 'меню без пунктов').toBeGreaterThan(0);
	for (const item of geo.items) {
		expect(item.top, 'пункт выше видимой ленты').toBeGreaterThanOrEqual(geo.feed.top - 1);
		expect(item.bottom, 'пункт ниже видимой ленты (композер/низ окна)').toBeLessThanOrEqual(geo.feed.bottom + 1);
		expect(item.left, 'пункт левее ленты').toBeGreaterThanOrEqual(geo.feed.left - 1);
		expect(item.right, 'пункт правее ленты').toBeLessThanOrEqual(geo.feed.right + 1);
		expect(item.hit, 'точка пункта закрыта другим элементом').toBe(true);
	}
}

test('цель «⋯» целиком внутри пузыря и не залезает на строки текста; старая дата видна', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
		seedInput(api, conversation, input(api, '4', 'длинный текст, который переносится на две строки ленты и не влезает в одну', {
			created_at: '2026-01-05T14:29:00.000Z'
		}));
	});
	for (const text of ['тест подсказок', 'длинный текст']) {
		const bubble = bubbleFor(page, text).first();
		await expect(bubble).toBeVisible();
		const geo = await bubble.evaluate((el) => {
			const b = el.getBoundingClientRect();
			const more = el.querySelector('.bubble-more')!.getBoundingClientRect();
			const range = document.createRange();
			range.selectNodeContents(el.querySelector('.text')!);
			const overlap = [...range.getClientRects()].some((line) =>
				more.left < line.right && more.right > line.left && more.top < line.bottom && more.bottom > line.top);
			return {
				inside: more.left >= b.left - 0.5 && more.right <= b.right + 0.5 && more.top >= b.top - 0.5 && more.bottom <= b.bottom + 0.5,
				overlap,
				marginTop: parseFloat(getComputedStyle(el.querySelector('.bubble-more')!).marginTop),
				marginBottom: parseFloat(getComputedStyle(el.querySelector('.bubble-more')!).marginBottom),
				height: b.height
			};
		});
		expect(geo.inside, `${text}: «⋯» выходит за пузырь`).toBe(true);
		expect(geo.overlap, `${text}: цель «⋯» залезает на строку текста`).toBe(false);
		expect(geo.marginTop, `${text}: верхнее поле «⋯» отрицательное`).toBeGreaterThanOrEqual(0);
		expect(geo.marginBottom, `${text}: нижнее поле «⋯» отрицательное`).toBeGreaterThanOrEqual(0);
		if (text === 'тест подсказок') expect(geo.height, 'короткий пузырь выше одной целевой строки').toBeLessThanOrEqual(56);
	}
	await expect(bubbleFor(page, 'длинный текст').first().locator('.status time')).toContainText('янв');
	await page.screenshot({ path: 'e2e/tmp/task285-geometry.png' });
});

test('меню у нижнего и предпоследнего пузырей при высоком композере вписано в ленту', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		for (let i = 0; i < 12; i++) {
			seedInput(api, conversation, input(api, String(i * 2 + 2), `короткое ${i}`));
		}
	});
	await resizeViewport(page, { width: 384, height: 640 });
	// Высокий композер: лента заканчивается заметно выше низа окна.
	await page.getByRole('textbox', { name: 'Сообщение' }).fill('черновик\nстрока\nстрока\nстрока\nстрока\nстрока');
	await page.evaluate(() => {
		const feed = document.querySelector('.feed') as HTMLElement;
		feed.scrollTop = feed.scrollHeight;
	});
	const feedBox = await page.locator('.feed').boundingBox();
	expect(feedBox!.y + feedBox!.height, 'низ ленты у самого низа окна').toBeLessThan(640 - 80);

	const last = bubbleFor(page, 'короткое 11').first();
	const prev = bubbleFor(page, 'короткое 10').first();
	const scrollBefore = await page.locator('.feed').evaluate((el) => (el as HTMLElement).scrollTop);

	await last.getByRole('button', { name: 'Действия с сообщением' }).tap();
	const geoLast = await menuGeometry(page);
	expect(geoLast.scrollTop, 'открытие меню прокрутило ленту').toBe(scrollBefore);
	expectMenuInsideFeed(geoLast);
	await page.screenshot({ path: 'e2e/tmp/task285-bottom-menu.png' });

	// Повторное касание той же кнопки закрывает меню (focusout на кнопку не должен открывать заново).
	await last.getByRole('button', { name: 'Действия с сообщением' }).tap();
	await expect(last.locator('.bubble-menu')).toHaveCount(0);

	// Касание кнопки другого пузыря: открыто ровно одно меню — нижнего.
	await last.getByRole('button', { name: 'Действия с сообщением' }).tap();
	await expect(last.locator('.bubble-menu')).toBeVisible();
	await prev.getByRole('button', { name: 'Действия с сообщением' }).tap();
	await expect(page.locator('.bubble-menu')).toHaveCount(1);
	await expect(last.locator('.bubble-menu')).toHaveCount(0);
	expectMenuInsideFeed(await menuGeometry(page));

	// Прокрутка ленты закрывает меню: неподвижный блок не должен повисать не у своей кнопки.
	const box = (await page.locator('.feed').boundingBox())!;
	await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
	await page.mouse.wheel(0, 600);
	await expect(page.locator('.bubble-menu')).toHaveCount(0);
});

test('меню высокого сообщения у низа ленты тоже вписано в видимую часть', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	const tall = Array.from({ length: 9 }, (_, i) => `строка ${i} длинного сообщения владельца которое занимает много места`).join('\n');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
		seedInput(api, conversation, input(api, '4', tall));
	});
	await resizeViewport(page, { width: 384, height: 640 });
	await page.evaluate(() => {
		const feed = document.querySelector('.feed') as HTMLElement;
		feed.scrollTop = feed.scrollHeight;
	});
	const bubble = bubbleFor(page, 'строка 0 длинного').first();
	await bubble.getByRole('button', { name: 'Действия с сообщением' }).tap();
	expectMenuInsideFeed(await menuGeometry(page));
});

test('долгая выдержка с движением не открывает меню; на широкой ленте выдержка не работает', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	});
	const bubble = bubbleFor(page, 'тест подсказок').first();
	const textBox = (await bubble.locator('.text').boundingBox())!;
	const client = await page.context().newCDPSession(page);
	const start = await page.evaluate(() => performance.now());
	await client.send('Input.dispatchTouchEvent', {
		type: 'touchStart',
		touchPoints: [{ x: textBox.x + 8, y: textBox.y + 8, id: 7 }]
	});
	await client.send('Input.dispatchTouchEvent', {
		type: 'touchMove',
		touchPoints: [{ x: textBox.x + 8, y: textBox.y + 70, id: 7 }]
	});
	await expect.poll(async () => (await page.evaluate(() => performance.now())) - start).toBeGreaterThanOrEqual(750);
	await client.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
	await expect(page.locator('.bubble-menu')).toHaveCount(0);

	// Широкая лента (десктопная раскладка): «⋯» скрыта, и выдержка меню не открывает —
	// нативное выделение и подсказка времени остаются у текста.
	await resizeViewport(page, { width: 1280, height: 800 });
	await expect(bubble.getByRole('button', { name: 'Действия с сообщением' })).toBeHidden();
	await bubble.locator('.text').evaluate((el) => {
		const box = el.getBoundingClientRect();
		const opts = { bubbles: true, cancelable: true, pointerType: 'touch', pointerId: 9, clientX: box.left + 5, clientY: box.top + 5 };
		el.dispatchEvent(new PointerEvent('pointerdown', opts));
		(window as unknown as { __holdAt: number }).__holdAt = performance.now();
	});
	await expect.poll(async () => (await page.evaluate(() => performance.now() - (window as unknown as { __holdAt: number }).__holdAt))).toBeGreaterThanOrEqual(750);
	await expect(page.locator('.bubble-menu')).toHaveCount(0);
});
