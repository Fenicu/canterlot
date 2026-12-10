import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory, seedInput } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Лист ветки на телефоне: путь старта и его пересчёт при смене агента.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

async function bootChat(page: Page) {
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
			},
			{
				id: 'codex',
				title: 'Codex',
				provider: 'codex',
				models: [{ id: 'gpt-demo', title: 'GPT Demo', efforts: ['medium'] }],
				permission_modes: ['bypass']
			},
			{
				id: 'opencode',
				title: 'OpenCode',
				provider: 'opencode',
				models: [{ id: 'muse', title: 'Muse', efforts: ['default'] }],
				permission_modes: ['bypass']
			}
		]
	});
	machine.capabilities = ['pilot_v1'];
	const source = seedConversation(api, {
		title: 'Разбор очереди',
		machine: { id: machine.id, name: machine.name },
		harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
		model: 'opus',
		effort: 'high',
		permission_mode: 'bypass'
	});
	seedHistory(api, source, 2);
	const inputId = api.id();
	seedInput(api, source, {
		kind: 'input',
		id: inputId,
		idempotency_key: 'branch-e2e',
		state: 'accepted',
		content: [{ type: 'text', text: 'С чего начнём разбор?' }],
		attachments: [],
		created_seq: '3',
		feed_seq: '3',
		created_at: new Date().toISOString(),
		retry_of: null,
		origin: null,
		revision: 1
	});
	await installChatRoutes(page, hub, api, OWNER);
	await page.addInitScript(() => localStorage.setItem('canterlot.theme', 'light'));
	await page.goto(`/c/${source}`);
	await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
	return { hub, api, source, inputId };
}

test('лист ветки показывает путь и пересчитывает его при смене агента', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'лист проверяется на телефоне');
	const { api } = await bootChat(page);

	await page.getByRole('button', { name: 'Ветка отсюда' }).click();
	const path = page.locator('[data-role="branch-start-path"]');
	const reason = page.locator('[data-role="branch-start-reason"]');
	await expect(path).toContainText('Контекст агента переносится целиком');
	await expect(reason).toHaveCount(0);

	mkdirSync('e2e/tmp', { recursive: true });
	await page.screenshot({ path: 'e2e/tmp/branch-native.png' });

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('OpenCode', { exact: true }).click();
	await expect(path).toContainText('История передаётся текстом');
	await expect(reason).toHaveText('Другой агент получает историю текстом');
	await page.screenshot({ path: 'e2e/tmp/branch-text.png' });

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('Claude Code', { exact: true }).click();
	await expect(path).toContainText('Контекст агента переносится целиком');

	await page.getByRole('button', { name: 'Создать ветку' }).click();
	await expect(page.getByText(/Ветка из сессии/)).toBeVisible({ timeout: 15_000 });
	expect(api.branches.size).toBe(1);
});
