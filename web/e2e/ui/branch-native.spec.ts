import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory, seedInput } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Лист ветки на телефоне: путь старта и его пересчёт при смене агента.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

async function bootChat(
	page: Page,
	source: { harness: 'claude_code' | 'opencode'; model: string } = { harness: 'claude_code', model: 'opus' }
) {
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
	const conversation = seedConversation(api, {
		title: 'Разбор очереди',
		machine: { id: machine.id, name: machine.name },
		harness:
			source.harness === 'opencode'
				? { id: 'opencode', title: 'OpenCode', provider: 'opencode' }
				: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
		model: source.model,
		effort: source.harness === 'opencode' ? 'default' : 'high',
		permission_mode: 'bypass'
	});
	seedHistory(api, conversation, 2);
	const inputId = api.id();
	seedInput(api, conversation, {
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
	await page.goto(`/c/${conversation}`);
	await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
	return { hub, api, conversation, inputId };
}


/** На телефоне «Ветка отсюда» живёт в меню «⋯» пузыря, на широкой ленте — значком. */
async function openBranch(page: Page) {
	const direct = page.getByRole('button', { name: 'Ветка отсюда' }).first();
	if (await direct.isVisible().catch(() => false)) {
		await direct.click();
		return;
	}
	await page.getByRole('button', { name: 'Действия с сообщением' }).first().click();
	await page.getByRole('menuitem', { name: 'Ветка отсюда' }).click();
}

test('лист ветки показывает путь и пересчитывает его при смене агента', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'лист проверяется на телефоне');
	const { api } = await bootChat(page);

	await openBranch(page);
	const path = page.locator('[data-role="branch-start-path"]');
	const reason = page.locator('[data-role="branch-start-reason"]');
	await expect(path).toContainText('Контекст агента переносится целиком');
	await expect(reason).toHaveCount(0);

	mkdirSync('e2e/tmp', { recursive: true });
	await page.screenshot({ path: 'e2e/tmp/branch-native.png' });

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('OpenCode', { exact: true }).click();
	await expect(path).toContainText('История передаётся текстом');
	// Неподдерживаемый целевой агент важнее отличия от источника.
	await expect(reason).toHaveText('Выбранный агент не умеет начинать ветку нативно');
	await page.screenshot({ path: 'e2e/tmp/branch-text.png' });

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('Codex', { exact: true }).click();
	await expect(path).toContainText('История передаётся текстом');
	await expect(reason).toHaveText('Другой агент получает историю текстом');

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('Claude Code', { exact: true }).click();
	await expect(path).toContainText('Контекст агента переносится целиком');
	await expect(reason).toHaveCount(0);

	await page.getByRole('button', { name: 'Создать ветку' }).click();
	await expect(page.getByText(/Ветка из сессии/)).toBeVisible({ timeout: 15_000 });
	expect(api.branches.size).toBe(1);
});

test('ветка из OpenCode называет отличие целевого агента', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'лист проверяется на телефоне');
	await bootChat(page, { harness: 'opencode', model: 'muse' });

	await openBranch(page);
	const path = page.locator('[data-role="branch-start-path"]');
	const reason = page.locator('[data-role="branch-start-reason"]');
	// Сам OpenCode нативно ветку не начинает, даже когда выбран он же.
	await expect(path).toContainText('История передаётся текстом');
	await expect(reason).toHaveText('Выбранный агент не умеет начинать ветку нативно');

	await page.getByRole('radiogroup', { name: 'Агент' }).getByText('Claude Code', { exact: true }).click();
	await expect(path).toContainText('История передаётся текстом');
	await expect(reason).toHaveText('Другой агент получает историю текстом');
});

test('смена неизвестной модели на известную пересчитывает путь', async ({ page }) => {
	test.skip(test.info().project.name !== 'phone', 'лист проверяется на телефоне');
	await bootChat(page, { harness: 'claude_code', model: 'retired-model' });

	await openBranch(page);
	const sheet = page.getByRole('dialog', { name: 'Ветка отсюда' });
	const path = page.locator('[data-role="branch-start-path"]');
	const reason = page.locator('[data-role="branch-start-reason"]');
	await expect(path).toContainText('История передаётся текстом');
	await expect(reason).toHaveText('Выбранная модель неизвестна на этой машине');

	await sheet.getByLabel('Модель').selectOption('opus');
	await expect(path).toContainText('Контекст агента переносится целиком');
	await expect(reason).toHaveCount(0);
});
