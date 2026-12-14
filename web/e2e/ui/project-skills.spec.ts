import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Навыки проекта живого чата Codex: только просмотр по явному открытию.
// Никакого фонового запроса, вставки в черновик или запуска: лист показывает
// имена текстом, а черновик после него прежний.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d2';
const SHOTS = process.env.PW_SKILL_SHOTS === '1';
const SHOT_DIR = '../.superpowers/screenshots/task260';

function codexConversation(api: FakeHubApi): string {
	return seedConversation(api, {
		title: 'Сессия Codex',
		harness: { id: 'codex', title: 'Codex', provider: 'openai' },
		permission_mode: 'owner'
	});
}

test('список навыков открывается явно, черновик не меняется, фона нет', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const id = codexConversation(api);
	api.sessionCatalogView = {
		status: 'ready',
		skills: [{ name: 'Проверка' }, { name: 'review' }]
	};
	await installChatRoutes(page, hub, api, OWNER);

	await page.goto(`/c/${id}`);
	await expect(page.locator('.chat-header')).toContainText('Сессия Codex');
	// Открытие чата каталог не спрашивает: запрос только по пункту меню.
	expect(api.sessionCatalogCalls).toEqual([]);

	const field = page.getByRole('textbox', { name: 'Сообщение' });
	await field.click();
	await field.pressSequentially('Проверь заказы без оплаты');
	await expect(field).toHaveValue('Проверь заказы без оплаты');
	expect(api.sessionCatalogCalls).toEqual([]);

	await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
	await page.getByRole('menuitem', { name: 'Навыки проекта' }).click();

	const sheet = page.getByRole('dialog', { name: 'Навыки проекта' });
	await expect(sheet).toBeVisible();
	await expect(sheet).toContainText('Только просмотр. Навыки не запускаются');
	await expect(sheet.getByText('Проверка', { exact: true })).toBeVisible();
	await expect(sheet.getByText('review', { exact: true })).toBeVisible();
	// Имена — текст, а не кнопки: выбирать и запускать здесь нечего.
	await expect(sheet.getByRole('button', { name: /Проверка|review/ })).toHaveCount(0);
	await expect(api.sessionCatalogCalls).toEqual([id]);

	if (SHOTS) {
		await page.setViewportSize({ width: 360, height: 740 });
		await page.screenshot({ path: `${SHOT_DIR}/phone-360-ready.png` });
		await page.evaluate(() => {
			document.documentElement.style.fontSize = '20px';
		});
		await page.screenshot({ path: `${SHOT_DIR}/phone-360-large-font.png` });
		await page.evaluate(() => {
			document.documentElement.style.fontSize = '';
		});
		await page.setViewportSize({ width: 390, height: 844 });
		await page.screenshot({ path: `${SHOT_DIR}/phone-390-ready.png` });
		await page.setViewportSize({ width: 412, height: 915 });
		await page.screenshot({ path: `${SHOT_DIR}/phone-412-ready.png` });
		await sheet.getByRole('button', { name: 'Закрыть' }).click();
		await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
		const themeItem = page.getByRole('menuitem', { name: /Светлая тема|Тёмная тема/ });
		if (await themeItem.count()) {
			await themeItem.click();
		} else {
			await page.locator('[data-theme-toggle]').click();
		}
		await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
		await page.getByRole('menuitem', { name: 'Навыки проекта' }).click();
		await expect(sheet).toBeVisible();
		await page.setViewportSize({ width: 390, height: 844 });
		await page.screenshot({ path: `${SHOT_DIR}/phone-390-light.png` });
		await page.setViewportSize({ width: 1440, height: 900 });
		await page.screenshot({ path: `${SHOT_DIR}/desktop-ready.png` });
	}

	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();
	await expect(field).toHaveValue('Проверь заказы без оплаты');
	// Снимки открывают лист второй раз за светлую тему — второй явный запрос.
	expect(api.sessionCatalogCalls).toEqual(SHOTS ? [id, id] : [id]);
});

test('занятость и недоступность — свои тексты; повторное открытие спрашивает снова', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const id = codexConversation(api);
	await installChatRoutes(page, hub, api, OWNER);
	await page.goto(`/c/${id}`);
	await expect(page.locator('.chat-header')).toContainText('Сессия Codex');

	const openSheet = async () => {
		await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
		await page.getByRole('menuitem', { name: 'Навыки проекта' }).click();
		const sheet = page.getByRole('dialog', { name: 'Навыки проекта' });
		await expect(sheet).toBeVisible();
		return sheet;
	};

	api.sessionCatalogView = { status: 'busy', skills: [] };
	let sheet = await openSheet();
	await expect(sheet).toContainText('Чат занят или обновляется');
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();

	api.sessionCatalogView = { status: 'unavailable', skills: [] };
	sheet = await openSheet();
	await expect(sheet).toContainText('Не удалось прочитать навыки');
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();

	api.sessionCatalogView = { status: 'ready', skills: [] };
	sheet = await openSheet();
	await expect(sheet).toContainText('Навыков проекта нет');
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();

	expect(api.sessionCatalogCalls).toEqual([id, id, id]);
});

test('у Claude пункта меню нет', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const id = seedConversation(api, { title: 'Сессия Claude' });
	await installChatRoutes(page, hub, api, OWNER);
	await page.goto(`/c/${id}`);
	await expect(page.locator('.chat-header')).toContainText('Сессия Claude');

	await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
	await expect(page.getByRole('menuitem', { name: 'Навыки проекта' })).toHaveCount(0);
	expect(api.sessionCatalogCalls).toEqual([]);
});
