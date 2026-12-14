import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Регрессия #291: переход между чатами по ссылкам сайдбара в том же документе
// не должен ронять экран (500) при teardown исходящего ключевого чата.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

async function bootTwoChats(page: Page) {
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
	const harness = { id: 'claude_code', title: 'Claude Code', provider: 'claude' };
	const first = seedConversation(api, {
		title: 'Разбор очереди',
		machine: { id: machine.id, name: machine.name },
		harness,
		model: 'opus',
		permission_mode: 'bypass'
	});
	seedHistory(api, first, 2);
	const second = seedConversation(api, {
		title: 'Второй чат',
		machine: { id: machine.id, name: machine.name },
		harness,
		model: 'opus',
		permission_mode: 'bypass'
	});
	seedHistory(api, second, 4);
	await installChatRoutes(page, hub, api, OWNER);
	await page.addInitScript(() => localStorage.setItem('canterlot.theme', 'light'));
	return { hub, api, first, second };
}

test('переход A→B→A по ссылкам сайдбара в том же документе не роняет чат', async ({ page }, testInfo) => {
	test.skip(test.info().project.name !== 'desktop', 'ссылки сайдбара проверяются на десктопе');

	const errors: string[] = [];
	page.on('pageerror', (err) => errors.push(`pageerror: ${String(err.stack ?? err).slice(0, 400)}`));
	page.on('console', (msg) => {
		if (msg.type() === 'error') errors.push(`console: ${msg.text().slice(0, 400)}`);
	});
	page.on('response', (res) => {
		if (res.status() >= 400) errors.push(`http ${res.status()}: ${new URL(res.url()).pathname}`);
	});

	const { first, second } = await bootTwoChats(page);
	const composer = page.locator('.composer textarea');

	await page.goto(`/c/${first}`);
	await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
	await expect(page.locator('.chat-header')).toContainText('Разбор очереди');
	await expect(composer).toBeVisible();
	await expect(page.getByText('строка 1', { exact: true }).first()).toBeVisible();

	// Черновик первого чата: при возврате он должен вернуться именно сюда.
	await composer.fill('черновик первого чата');

	for (const [target, title] of [
		[second, 'Второй чат'],
		[first, 'Разбор очереди'],
		[second, 'Второй чат']
	] as const) {
		await page.locator(`a[href="/c/${target}"]`).first().click();
		await expect(page).toHaveURL(new RegExp(`/c/${target}$`));
		await expect(page.locator('.chat-header')).toContainText(title);
		await expect(composer).toBeVisible();
		await expect(page.locator('h1:has-text("500")')).toHaveCount(0);
		if (target === second) {
			await expect(page.getByText('строка 4', { exact: true }).first()).toBeVisible();
			await expect(composer).toHaveValue('');
		} else {
			await expect(page.getByText('строка 1', { exact: true }).first()).toBeVisible();
			await expect(composer).toHaveValue('черновик первого чата');
		}
	}

	if (errors.length > 0) testInfo.attach('browser-errors', { body: errors.join('\n'), contentType: 'text/plain' });
	expect(errors).toEqual([]);
});
