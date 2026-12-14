import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Навыки проекта живого чата Codex и Pi: только просмотр по явному открытию.
// Никакого фонового запроса, вставки в черновик или запуска: лист показывает
// имена текстом, а черновик после него прежний.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d2';
const SHOTS = process.env.PW_SKILL_SHOTS === '1';
const SHOT_DIR = '../.superpowers/screenshots/task260';

function codexConversation(
	api: FakeHubApi,
	patch: {
		executionState?: string;
		permissionMode?: string;
		spawnDepth?: number;
		parentId?: string | null;
	} = {}
): string {
	// Форма — как у настоящего снимка хаба: живое исполнение и настройки с ревизией
	// живут в детали разговора, а не в строке списка и событии создания.
	const id = seedConversation(api, {
		title: 'Сессия Codex',
		harness: { id: 'codex', title: 'Codex', provider: 'openai' },
		model: 'gpt-demo',
		permission_mode: patch.permissionMode ?? 'owner',
		spawn_depth: patch.spawnDepth ?? 0,
		parent_id: patch.parentId ?? null
	});
	api.details.set(id, {
		...api.details.get(id),
		execution: {
			execution_id: api.id(),
			generation: 1,
			state: patch.executionState ?? 'running',
			native_conversation_id: 'thread-1',
			created_at: '2026-10-28T12:00:00.000Z'
		},
		settings: {
			effective: {
				model: 'gpt-demo',
				effort: 'medium',
				permission_mode: patch.permissionMode ?? 'owner'
			},
			pending: null,
			rev: 1
		}
	});
	return id;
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

test('обрыв связи в открытом листе отзывает имена и не возвращает их сам', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const id = codexConversation(api);
	await installChatRoutes(page, hub, api, OWNER);
	await page.goto(`/c/${id}`);
	await expect(page.locator('.chat-header')).toContainText('Сессия Codex');

	await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
	await page.getByRole('menuitem', { name: 'Навыки проекта' }).click();
	const sheet = page.getByRole('dialog', { name: 'Навыки проекта' });
	await expect(sheet).toBeVisible();
	await expect(sheet.getByText('Проверка', { exact: true })).toBeVisible();

	hub.chaos.cut();
	await expect(sheet).toContainText('Чат занят или обновляется');
	await expect(sheet.getByText('Проверка', { exact: true })).toHaveCount(0);

	// Связь вернётся сама, но лист заново ничего не читает: один явный запрос,
	// а имена не воскресают ни при обрыве, ни при восстановлении.
	await expect.poll(() => api.sessionCatalogCalls.length, { timeout: 3000 }).toBe(1);
	await expect(sheet).toContainText('Чат занят или обновляется');
	await expect(sheet.getByText('Проверка', { exact: true })).toHaveCount(0);
});

test('пункт меню скрыт у непригодных чатов Codex', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	await installChatRoutes(page, hub, api, OWNER);

	const cases: { title: string; patch: Parameters<typeof codexConversation>[1] }[] = [
		{ title: 'Остановленная', patch: { executionState: 'stopped' } },
		{ title: 'Только чтение', patch: { permissionMode: 'read_only' } },
		{ title: 'Делегат', patch: { spawnDepth: 1 } }
	];
	for (const { title, patch } of cases) {
		const id = codexConversation(api, patch);
		await page.goto(`/c/${id}`);
		await expect(page.locator('.chat-header')).toContainText('Сессия Codex');
		await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
		await expect(
			page.getByRole('menuitem', { name: 'Навыки проекта' }),
			title
		).toHaveCount(0);
		await page.keyboard.press('Escape');
	}
	expect(api.sessionCatalogCalls).toEqual([]);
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

test('у живого чата Pi пункт меню есть, лист тот же только для просмотра', async ({ page }) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const id = seedConversation(api, {
		title: 'Сессия Pi',
		harness: { id: 'pi', title: 'Pi', provider: 'pi' },
		model: 'mock/m',
		permission_mode: 'owner',
		spawn_depth: 0,
		parent_id: null
	});
	api.details.set(id, {
		...api.details.get(id),
		execution: {
			execution_id: api.id(),
			generation: 1,
			state: 'running',
			native_conversation_id: 'session-pi-1',
			created_at: '2026-10-28T12:00:00.000Z'
		},
		settings: {
			effective: { model: 'mock/m', effort: 'low', permission_mode: 'owner' },
			pending: null,
			rev: 1
		}
	});
	api.sessionCatalogView = {
		status: 'ready',
		skills: [{ name: 'triage' }, { name: 'review-notes' }]
	};
	await installChatRoutes(page, hub, api, OWNER);

	await page.goto(`/c/${id}`);
	await expect(page.locator('.chat-header')).toContainText('Сессия Pi');
	expect(api.sessionCatalogCalls).toEqual([]);

	const field = page.getByRole('textbox', { name: 'Сообщение' });
	await field.click();
	await field.pressSequentially('черновик Pi');
	await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
	await page.getByRole('menuitem', { name: 'Навыки проекта' }).click();

	const sheet = page.getByRole('dialog', { name: 'Навыки проекта' });
	await expect(sheet).toBeVisible();
	await expect(sheet).toContainText('Только просмотр. Навыки не запускаются');
	await expect(sheet.getByText('triage', { exact: true })).toBeVisible();
	await expect(sheet.getByText('review-notes', { exact: true })).toBeVisible();
	await expect(sheet.getByRole('button', { name: /triage|review-notes/ })).toHaveCount(0);
	await expect(api.sessionCatalogCalls).toEqual([id]);

	if (process.env.PW_PI_SHOTS === '1') {
		await page.setViewportSize({ width: 360, height: 740 });
		await page.screenshot({ path: '../.superpowers/screenshots/task266/phone-360-pi-ready.png' });
		await page.setViewportSize({ width: 1440, height: 900 });
		await page.screenshot({ path: '../.superpowers/screenshots/task266/desktop-pi-ready.png' });
	}

	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();
	await expect(field).toHaveValue('черновик Pi');
	expect(api.sessionCatalogCalls).toEqual([id]);
});
