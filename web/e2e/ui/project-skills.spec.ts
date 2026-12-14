import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Навыки проекта отложены до следующего выпуска: в собранном приложении пункта
// нет ни на телефоне, ни на компьютере, и каталог не спрашивают ни при открытии
// чата, ни из меню. Положительный путь листа проверяется прямым монтажом в
// web/tests/unit/chat/project-skills.test.ts.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d2';

function conversation(
	api: FakeHubApi,
	harness: { id: 'codex' | 'pi' | 'opencode'; title: string; model: string }
): string {
	const id = seedConversation(api, {
		title: `Сессия ${harness.title}`,
		harness: {
			id: harness.id,
			title: harness.title,
			provider: harness.id === 'pi' ? 'pi' : harness.id === 'opencode' ? 'opencode' : 'openai'
		},
		model: harness.model,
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
			native_conversation_id:
				harness.id === 'pi'
					? 'session-pi-1'
					: harness.id === 'opencode'
						? 'ses_opencode-1'
						: 'thread-1',
			created_at: '2026-10-28T12:00:00.000Z'
		},
		settings: {
			effective: {
				model: harness.model,
				effort: 'medium',
				permission_mode: 'owner'
			},
			pending: null,
			rev: 1
		}
	});
	return id;
}

test('выпуск не показывает пункт навыков проекта ни на телефоне, ни на компьютере', async ({
	page
}) => {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const chats = [
		{ title: 'Codex', id: conversation(api, { id: 'codex', title: 'Codex', model: 'gpt-demo' }) },
		{ title: 'Pi', id: conversation(api, { id: 'pi', title: 'Pi', model: 'mock/m' }) },
		{
			title: 'OpenCode',
			id: conversation(api, { id: 'opencode', title: 'OpenCode', model: 'fake/fake-1' })
		}
	];
	api.sessionCatalogView = {
		status: 'ready',
		skills: [{ name: 'Проверка' }, { name: 'review' }]
	};
	await installChatRoutes(page, hub, api, OWNER);

	for (const chat of chats) {
		await page.goto(`/c/${chat.id}`);
		await expect(page.locator('.chat-header')).toContainText(`Сессия ${chat.title}`);

		for (const viewport of [
			{ width: 360, height: 740 },
			{ width: 1440, height: 900 }
		]) {
			await page.setViewportSize(viewport);
			await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
			// Меню действительно открылось: иначе отсутствие пункта было бы ничего не доказывающим.
			await expect(
				page.getByRole('menuitem', { name: 'Настройки сессии' }),
				`${chat.title} ${viewport.width}`
			).toBeVisible();
			await expect(
				page.getByRole('menuitem', { name: 'Навыки проекта' }),
				`${chat.title} ${viewport.width}`
			).toHaveCount(0);
			await expect(page.getByRole('dialog', { name: 'Навыки проекта' })).toHaveCount(0);
			await page.keyboard.press('Escape');
			await expect(page.getByRole('menuitem', { name: 'Настройки сессии' })).toBeHidden();
		}
	}

	expect(api.sessionCatalogCalls).toEqual([]);
});
