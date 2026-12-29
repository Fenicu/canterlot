import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory, seedInput, type HistoryInput } from '../../testing/fake-hub/seed';
import { expect, resizeViewport, test } from './fixtures';

// Компактный пузырь владельца на телефоне: принятое сообщение одной строкой, действия — в меню «⋯».
// Геометрию считает только браузер: jsdom переносы и размеры текста не меряет.
test.use({ reducedMotion: 'reduce', timezoneId: 'UTC' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const AT = '2026-12-14T14:29:00.000Z';
const FIXED_NOW = '2026-12-15T12:00:00.000Z';
const AT_TODAY = '2026-12-15T11:47:00.000Z';
const AT_OLD = '2026-01-05T14:29:00.000Z';
const LONG_MAIN = 'мы подготовили вопросы для команды и теперь можем обсудить итоги работы';
const LONG_ENDLINE = 'мы подготовили вопросы для команды и теперь можем обсудить итоги';
const LONG_NEWLINE_END = 'мы подготовили вопросы для команды и теперь можем обсудить\nитоги';
const LONG_PARAGRAPHS = [
	'Первый абзац длинного сообщения владельца: мы обсудили очередь, проверили сроки, подготовили вопросы и договорились вернуться к планам после обеда.',
	'Второй абзац: нужно сохранить полную ширину строк выше нижнего края, чтобы подпись времени не превращалась в постоянную колонку справа на всю переписку.',
	'Третий абзац: проверить переносы, старую дату и длинные слова без горизонтальной прокрутки ленты.'
].join('\n');
const LONG_EXPLICIT_LINES = 'первая строка\nвторая строка\nитоги';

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

async function boot(page: Page, seeds: (api: FakeHubApi, conversation: string) => void, theme: string = 'light', now?: string) {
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
	if (now) await page.clock.setFixedTime(new Date(now));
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
	await expect(more).toBeFocused();

	await more.tap();
	await menu.getByRole('menuitem', { name: 'В избранное' }).tap();
	await expect(more).toBeFocused();
	await more.tap();
	await expect(menu.getByRole('menuitem', { name: 'Убрать из избранного' })).toBeVisible();
	await page.keyboard.press('Escape');
	await expect(more).toBeFocused();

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

test('на рабочем столе закладка рядом с меню, откат с клавиатуры требует подтверждения', async ({ page }) => {
	test.skip(test.info().project.name !== 'desktop', 'проверка рабочего стола');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок'));
	});
	const bubble = bubbleFor(page, 'тест подсказок').first();
	await expect(bubble).toBeVisible();
	await expect(bubble.locator('.status')).not.toContainText('Принято');
	const more = bubble.getByRole('button', { name: 'Действия с сообщением' });
	await expect(more).toBeVisible();
	await expect(bubble.getByRole('button', { name: /Ветка отсюда|Откатить сюда/ })).toHaveCount(0);
	await expect(bubble.getByRole('button', { name: 'В избранное' })).toBeVisible();
	await more.press('Enter');
	const rewind = bubble.getByRole('menuitem', { name: 'Откатить сюда' });
	await expect(rewind).toBeFocused();
	await expect(bubble.getByRole('menuitem', { name: 'Ветка отсюда' })).toBeVisible();
	await page.keyboard.press('Enter');
	const sheet = page.getByRole('dialog', { name: 'Откатить сюда' });
	await expect(sheet.getByRole('button', { name: 'Откатить', exact: true })).toBeVisible();
	await page.keyboard.press('Escape');
	await expect(sheet).toBeHidden();
	await expect(more).toBeFocused();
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

interface BubbleGeometry {
	bubble: { x: number; y: number; width: number; height: number; left: number; right: number; top: number; bottom: number };
	text: { x: number; y: number; width: number; height: number; top: number; bottom: number; content: string };
	lines: { left: number; right: number; top: number; bottom: number; width: number }[];
	time: { x: number; y: number; width: number; height: number; left: number; right: number; top: number; bottom: number; text: string };
	more: { left: number; right: number; top: number; bottom: number; width: number; height: number; marginTop: number; marginBottom: number; hit: boolean };
	lineHeight: number;
	textTimeHit: boolean;
	moreHit: boolean;
	inside: boolean;
	overlapMore: boolean;
	overlapTime: boolean;
	feed: { scrollWidth: number; clientWidth: number };
}

/** Точный пузырь по полному тексту: иначе короткий текст и префикс длинного совпадают. */
async function exactBubble(page: Page, text: string): Promise<import('@playwright/test').Locator> {
	const bubbles = page.locator('article.bubble');
	const count = await bubbles.count();
	for (let i = 0; i < count; i++) {
		const candidate = bubbles.nth(i);
		if ((await candidate.locator('.text').textContent()) === text) return candidate;
	}
	throw new Error(`пузырь не найден: ${text}`);
}

async function bubbleGeometry(bubble: import('@playwright/test').Locator): Promise<BubbleGeometry> {
	return bubble.evaluate((el) => {
		const textEl = el.querySelector('.text') as HTMLElement;
		const range = document.createRange();
		range.selectNodeContents(textEl);
		const lines: { left: number; right: number; top: number; bottom: number; width: number }[] = [];
		for (const rect of [...range.getClientRects()].filter((entry) => entry.width > 0.5)) {
			let line = lines.find((entry) => Math.abs(entry.top - rect.top) < 3);
			if (!line) {
				line = { left: rect.left, right: rect.right, top: rect.top, bottom: rect.bottom, width: 0 };
				lines.push(line);
			}
			line.left = Math.min(line.left, rect.left);
			line.right = Math.max(line.right, rect.right);
			line.top = Math.min(line.top, rect.top);
			line.bottom = Math.max(line.bottom, rect.bottom);
		}
		for (const line of lines) line.width = line.right - line.left;
		const b = el.getBoundingClientRect();
		const t = textEl.getBoundingClientRect();
		const timeEl = el.querySelector('.status time') as HTMLElement;
		const time = timeEl.getBoundingClientRect();
		const moreEl = el.querySelector('.bubble-more') as HTMLElement;
		const more = moreEl.getBoundingClientRect();
		const moreStyle = getComputedStyle(moreEl);
		const morePoint = document.elementFromPoint(more.left + more.width / 2, more.top + more.height / 2);
		const timePoint = document.elementFromPoint(time.left + time.width / 2, time.top + time.height / 2);
		const feed = el.closest('.feed-wrap') as HTMLElement;
		const overlaps = (a: DOMRect, line: { left: number; right: number; top: number; bottom: number }) =>
			a.left < line.right && a.right > line.left && a.top < line.bottom && a.bottom > line.top;
		return {
			bubble: { x: b.x, y: b.y, width: b.width, height: b.height, left: b.left, right: b.right, top: b.top, bottom: b.bottom },
			text: { x: t.x, y: t.y, width: t.width, height: t.height, top: t.top, bottom: t.bottom, content: textEl.textContent },
			lines: lines.map((line) => ({ ...line })),
			time: { x: time.x, y: time.y, width: time.width, height: time.height, left: time.left, right: time.right, top: time.top, bottom: time.bottom, text: timeEl.textContent },
			more: {
				left: more.left, right: more.right, top: more.top, bottom: more.bottom, width: more.width, height: more.height,
				marginTop: parseFloat(moreStyle.marginTop), marginBottom: parseFloat(moreStyle.marginBottom),
				hit: morePoint === moreEl || moreEl.contains(morePoint)
			},
			lineHeight: parseFloat(getComputedStyle(textEl).lineHeight),
			textTimeHit: timePoint === timeEl || timeEl.contains(timePoint),
			moreHit: morePoint === moreEl || moreEl.contains(morePoint),
			inside: more.left >= b.left - 0.5 && more.right <= b.right + 0.5 && more.top >= b.top - 0.5 && more.bottom <= b.bottom + 0.5,
			overlapMore: lines.some((line) => overlaps(moreEl.getBoundingClientRect(), line)),
			overlapTime: lines.some((line) => overlaps(time, line)),
			feed: { scrollWidth: feed.scrollWidth, clientWidth: feed.clientWidth }
		};
	});
}

interface CompactFault {
	text: string;
	stamp: string;
	w: number;
	h: number;
	lines: number[];
	faults: string[];
	hits: [boolean, boolean];
	css: string | null;
}

async function settledFrames(page: Page) {
	await page.evaluate(async () => {
		await document.fonts.ready;
		for (let i = 0; i < 8; i++) await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
	});
}

/** Все смонтированные компактные пузыри без прокрутки к ним: геометрия и реальные попадания. */
async function compactFaults(page: Page): Promise<CompactFault[]> {
	return page.locator('article.bubble[data-compact]').evaluateAll((nodes) =>
		nodes.map((node) => {
			const el = node as HTMLElement;
			const text = el.querySelector('.text') as HTMLElement;
			const more = el.querySelector('.bubble-more') as HTMLElement;
			const time = el.querySelector('.status time') as HTMLElement;
			const b = el.getBoundingClientRect();
			const k = more.getBoundingClientRect();
			const d = time.getBoundingClientRect();
			const feed = el.closest('.feed-wrap') as HTMLElement;
			const range = document.createRange();
			range.selectNodeContents(text);
			const lines = [...range.getClientRects()].filter((rect) => rect.width > 0.5);
			const overlap = (rect: DOMRect) =>
				lines.some((line) => line.right > rect.left + 0.01 && line.left < rect.right - 0.01 && line.bottom > rect.top + 0.01 && line.top < rect.bottom - 0.01);
			const inside = (rect: DOMRect) => rect.left >= b.left - 0.1 && rect.top >= b.top - 0.1 && rect.right <= b.right + 0.1 && rect.bottom <= b.bottom + 0.1;
			const kPoint = document.elementFromPoint(k.left + k.width / 2, k.top + k.height / 2);
			const dPoint = document.elementFromPoint(d.left + d.width / 2, d.top + d.height / 2);
			const faults = [
				overlap(k) && 'menu',
				overlap(d) && 'time',
				!inside(k) && 'escaped',
				!inside(d) && 'offtime',
				k.width < 44 && 'width',
				k.height < 44 && 'height',
				feed.scrollWidth > feed.clientWidth + 1 && 'overflow',
				d.right > k.left + 0.1 && 'cross'
			].filter(Boolean) as string[];
			return {
				text: text.textContent ?? '',
				stamp: time.textContent ?? '',
				w: b.width,
				h: b.height,
				lines: lines.map((line) => Math.round(line.width)),
				faults,
				hits: [kPoint !== null && more.contains(kPoint), dPoint !== null && time.contains(dPoint)] as [boolean, boolean],
				css: el.getAttribute('style')
			};
		})
	);
}

function expectNoCompactFaults(rows: CompactFault[], label: string) {
	for (const row of rows) {
		expect(row.faults, `${label}: ${row.text.slice(-28)} (${row.w}×${row.h}, ${row.stamp}, ${row.css})`).toEqual([]);
	}
}

function expectCleanBubble(geo: BubbleGeometry, label: string) {
	expect(geo.inside, `${label}: «⋯» выходит за пузырь`).toBe(true);
	expect(geo.overlapMore, `${label}: «⋯» залезает на строку текста`).toBe(false);
	expect(geo.overlapTime, `${label}: время залезает на строку текста`).toBe(false);
	expect(geo.more.marginTop, `${label}: верхнее поле «⋯» отрицательное`).toBeGreaterThanOrEqual(0);
	expect(geo.more.marginBottom, `${label}: нижнее поле «⋯» отрицательное`).toBeGreaterThanOrEqual(0);
	expect(geo.more.width, `${label}: цель «⋯» уже целевой`).toBeGreaterThanOrEqual(44);
	expect(geo.more.height, `${label}: цель «⋯» ниже целевой`).toBeGreaterThanOrEqual(44);
	expect(geo.moreHit, `${label}: центр «⋯» перекрыт другим элементом`).toBe(true);
	expect(geo.textTimeHit, `${label}: центр времени перекрыт другим элементом`).toBe(true);
	expect(geo.feed.scrollWidth, `${label}: лента прокручивается вбок`).toBeLessThanOrEqual(geo.feed.clientWidth + 1);
	expect(geo.time.right, `${label}: время и «⋯» не собраны вместе`).toBeLessThanOrEqual(geo.more.left);
	expect(
		Math.abs(geo.time.top + geo.time.height / 2 - (geo.more.top + geo.more.height / 2)),
		`${label}: время и «⋯» разъехались по вертикали`
	).toBeLessThan(4);
}

test('длинное принятое сообщение на телефоне не тратит высокий пустой футер', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'тест подсказок', { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '4', LONG_MAIN, { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '6', LONG_ENDLINE, { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '8', LONG_MAIN, { created_at: AT_OLD }));
		seedInput(api, conversation, input(api, '10', LONG_PARAGRAPHS, { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '12', LONG_EXPLICIT_LINES, { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '14', LONG_NEWLINE_END, { created_at: AT_TODAY }));
	}, 'light', FIXED_NOW);
	await resizeViewport(page, { width: 384, height: 915 });
	const feedBeforeScroll = await page.locator('.feed-wrap').evaluate((el) => ({ scrollWidth: el.scrollWidth, clientWidth: el.clientWidth }));
	expect(feedBeforeScroll.scrollWidth, 'лента прокручивается вбок до прокрутки к пузырям').toBeLessThanOrEqual(feedBeforeScroll.clientWidth + 1);

	const shortBubble = await exactBubble(page, 'тест подсказок');
	const mainBubble = await exactBubble(page, LONG_MAIN);
	const endlineBubble = await exactBubble(page, LONG_ENDLINE);
	const oldBubble = page.locator('article.bubble').filter({ has: page.locator('.status time', { hasText: 'янв' }) }).first();
	const longBubble = await exactBubble(page, LONG_PARAGRAPHS);
	const explicitBubble = await exactBubble(page, LONG_EXPLICIT_LINES);
	const newlineEndBubble = await exactBubble(page, LONG_NEWLINE_END);

	// Короткое сообщение остаётся одной строкой.
	await shortBubble.scrollIntoViewIfNeeded();
	let geo = await bubbleGeometry(shortBubble);
	expectCleanBubble(geo, 'короткое');
	expect(geo.bubble.height, 'короткое: пузырь вырос выше одной строки').toBeLessThanOrEqual(56);
	expect(geo.bubble.width, 'короткое: пузырь шире компактного').toBeLessThan(280);
	expect(geo.time.text).toBe('11:47');

	// Главный пример: две почти полные строки на базе, подпись должна делить высоту с текстом.
	await mainBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(mainBubble);
	expectCleanBubble(geo, 'основное');
	expect(geo.text.content, 'текст сообщения изменился').toBe(LONG_MAIN);
	expect(geo.bubble.height, 'основное: остался высокий пустой футер').toBeLessThanOrEqual(82);
	expect(geo.more.top, 'основное: «⋯» всё ещё под отдельной строкой текста').toBeLessThan(geo.text.bottom - 1);
	expect(geo.bubble.height, 'основное: высота больше строк текста и полей').toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);
	expect(geo.time.text).toBe('11:47');

	// Две строки с коротким хвостом.
	await endlineBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(endlineBubble);
	expectCleanBubble(geo, 'короткий хвост');
	expect(geo.bubble.height, 'короткий хвост: пузырь вышел за строку с подписью').toBeLessThanOrEqual(82);
	expect(geo.bubble.height).toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);

	// Старая дата остаётся видимой, а подпись не наезжает на строки.
	await oldBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(oldBubble);
	expectCleanBubble(geo, 'старая дата');
	expect(geo.time.text, 'старая дата пропала').toContain('янв');
	expect(geo.bubble.height, 'старая дата: пузырь выше прежнего').toBeLessThan(108);
	expect(geo.bubble.height).toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);

	// Длинные абзацы не получают постоянную колонку справа.
	await longBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(longBubble);
	expectCleanBubble(geo, 'длинные абзацы');
	expect(Math.max(...geo.lines.map((line) => line.width)), 'длинные абзацы: текст сузился постоянной колонкой').toBeGreaterThan(geo.text.width - 60);
	expect(geo.bubble.height, 'длинные абзацы: высота больше строк текста и полей').toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);

	// Явные переводы строк и короткий последний ряд.
	await explicitBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(explicitBubble);
	expectCleanBubble(geo, 'явные строки');
	expect(geo.text.content, 'явные переводы строк потерялись').toBe(LONG_EXPLICIT_LINES);
	expect(geo.lines.length, 'явные строки слились').toBe(3);
	expect(geo.bubble.height).toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);

	await newlineEndBubble.scrollIntoViewIfNeeded();
	geo = await bubbleGeometry(newlineEndBubble);
	expectCleanBubble(geo, 'длинная строка с коротким концом');
	expect(geo.text.content).toBe(LONG_NEWLINE_END);
	expect(geo.bubble.height, 'длинная строка с коротким концом: пузырь вырос').toBeLessThan(106);
	expect(geo.bubble.height).toBeLessThanOrEqual(geo.lines.length * geo.lineHeight + 13);

	await page.screenshot({ path: 'e2e/tmp/task321-phone-384.png' });
});

test('время и «⋯» в сжатом длинном пузыре независимо открывают подсказку и меню', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', LONG_MAIN, { created_at: AT_TODAY }));
	}, 'light', FIXED_NOW);
	await resizeViewport(page, { width: 384, height: 915 });
	const bubble = await exactBubble(page, LONG_MAIN);
	await bubble.scrollIntoViewIfNeeded();
	const time = bubble.locator('.status time');
	const more = bubble.getByRole('button', { name: 'Действия с сообщением' });
	const menu = page.getByRole('menu', { name: 'Действия с сообщением' });
	const tip = page.getByRole('tooltip');

	await time.tap();
	await expect(tip).toBeVisible();
	await expect(tip).toContainText('2026');
	await expect(menu).toHaveCount(0);

	await more.tap();
	await expect(menu).toBeVisible();
	await expect(tip).toHaveCount(0);

	await page.locator('.chat-header').tap();
	await expect(menu).toBeHidden();

	// Долгая выдержка на тексте длинного пузыря открывает то же меню и не закрывается отпусканием.
	const textBox = (await bubble.locator('.text').boundingBox())!;
	const client = await page.context().newCDPSession(page);
	await client.send('Input.dispatchTouchEvent', {
		type: 'touchStart',
		touchPoints: [{ x: textBox.x + 8, y: textBox.y + 8, id: 3 }]
	});
	await expect(menu).toBeVisible({ timeout: 5_000 });
	await client.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
	await expect(menu).toBeVisible();
	await page.locator('.chat-header').tap();
	await expect(menu).toBeHidden();
});

test('старая дата и 125% шрифт не оставляют подпись на строках текста', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	const texts = [
		'Давайте обсудим подробно результаты. Нужно проверить остальные задачи и отправить',
		'Давайте обсудим сегодня результаты. Нужно проверить остальные задачи и отправить кратко',
		'Давайте обсудим дальше результаты. Нужно проверить остальные задачи и отправить',
		'Давайте обсудим подробно результаты. Нужно проверить остальные задачи и отп'
	];
	await page.setViewportSize({ width: 384, height: 915 });
	await boot(page, (api, conversation) => {
		texts.forEach((text, index) => seedInput(api, conversation, input(api, String(2 + index * 2), text, { created_at: AT_OLD })));
	}, 'light', FIXED_NOW);
	for (const width of [384, 360]) {
		await page.setViewportSize({ width, height: 915 });
		await page.evaluate(() => {
			document.documentElement.style.fontSize = '125%';
		});
		await settledFrames(page);
		const rows = await compactFaults(page);
		expect(rows.length, `ширина ${width}: не все пузыри смонтированы`).toBe(texts.length);
		expectNoCompactFaults(rows, `ширина ${width}, 125%`);
		expect(rows.every((row) => row.hits[0] && row.hits[1]), `ширина ${width}: центр подписи не нажимается`).toBe(true);
	}
});

test('смена размера и масштаба сбрасывает старую раскладку подписи', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	const texts = [
		'Сохрани список замечаний в файле.',
		'Давайте обсудим подробно результаты. Нужно проверить остальные задачи и отп',
		'Давайте обсудим дальше результаты. Нужно проверить остальные задачи и отправить',
		'Собрались выбрать место встречи и можем уже обсудить дату.',
		'Всё готово для обсуждения?',
		'Короткий абзац с хвостом\nДа',
		'Что уже успели проверить?',
		'Да',
		'Запиши, что получилось, и подведи итоги.'
	];
	await page.setViewportSize({ width: 384, height: 1400 });
	await boot(page, (api, conversation) => {
		texts.forEach((text, index) => seedInput(api, conversation, input(api, String(2 + index * 2), text, { created_at: index % 4 === 1 ? AT_OLD : AT_TODAY })));
	}, 'light', FIXED_NOW);
	const steps: [number, number][] = [[384, 100], [360, 100], [390, 100], [412, 100], [384, 125], [360, 125], [412, 125], [320, 100], [384, 100]];
	for (const [width, percent] of steps) {
		await page.setViewportSize({ width, height: 1400 });
		await page.evaluate((value) => {
			document.documentElement.style.fontSize = `${value}%`;
		}, percent);
		await settledFrames(page);
		const rows = await compactFaults(page);
		expect(rows.length, `${width}/${percent}%: не все пузыри смонтированы`).toBe(texts.length);
		expectNoCompactFaults(rows, `${width}/${percent}%`);
		expect(rows.every((row) => row.hits[0] && row.hits[1]), `${width}/${percent}%: центр подписи не нажимается`).toBe(true);
	}
});

test('выделение текста и нажатия не задевают время и «⋯»', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'проверка телефона');
	const msg = 'Сверим список задач после обеда и обсудим результаты за сегодня.';
	await page.setViewportSize({ width: 384, height: 800 });
	await boot(page, (api, conversation) => {
		seedInput(api, conversation, input(api, '2', 'Хорошо', { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '4', LONG_MAIN, { created_at: AT_TODAY }));
		seedInput(api, conversation, input(api, '6', msg, { created_at: AT_TODAY }));
	}, 'light', FIXED_NOW);
	await settledFrames(page);
	const bubble = await exactBubble(page, msg);
	await expect(bubble).toBeVisible();
	const geo = await bubbleGeometry(bubble);
	expectCleanBubble(geo, 'выделение');
	expect(geo.moreHit).toBe(true);
	expect(geo.textTimeHit).toBe(true);
	const first = geo.lines[0]!;
	const last = geo.lines.at(-1)!;
	await page.mouse.move(first.left + 3, first.top + 7);
	await page.mouse.down();
	await page.mouse.move(last.right - 1, last.bottom - 6, { steps: 12 });
	await page.mouse.up();
	const selected = await page.evaluate(() => window.getSelection()?.toString() ?? '');
	expect(selected, 'выделение не прошло по тексту').toContain('список задач');
	expect(selected).toContain('результаты');
	expect(selected, 'в выделение попало время').not.toContain('11:47');
	await page.evaluate(() => window.getSelection()?.removeAllRanges());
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

	// В широкой ленте меню доступно по кнопке, а долгая выдержка оставлена выделению текста.
	await resizeViewport(page, { width: 1280, height: 800 });
	await expect(bubble.getByRole('button', { name: 'Действия с сообщением' })).toBeVisible();
	await bubble.locator('.text').evaluate((el) => {
		const box = el.getBoundingClientRect();
		const opts = { bubbles: true, cancelable: true, pointerType: 'touch', pointerId: 9, clientX: box.left + 5, clientY: box.top + 5 };
		el.dispatchEvent(new PointerEvent('pointerdown', opts));
		(window as unknown as { __holdAt: number }).__holdAt = performance.now();
	});
	await expect.poll(async () => (await page.evaluate(() => performance.now() - (window as unknown as { __holdAt: number }).__holdAt))).toBeGreaterThanOrEqual(750);
	await expect(page.locator('.bubble-menu')).toHaveCount(0);
});
