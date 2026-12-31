import { mkdir } from 'node:fs/promises';
import { FakeHub, FakeHubApi, changeMaintenance, seedMaintenance } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { changeJob, seedJob } from '../../testing/fake-hub/jobs';
import { seedConversation, seedHistory, seedMachine } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Обслуживание на синтетическом стенде: плашка видна в списке и чате даже без задач,
// подробности называют охват и что продолжает работать, задачи в очереди ждут обновления,
// неизвестная передача требует проверки, а потеря связи сохраняет возраст данных.
test.use({ reducedMotion: 'reduce', serviceWorkers: 'block' });

const OWNER = '00000000-0000-4000-8000-0000000000e3';
const SHOTS = 'e2e/tmp/maintenance-status';

test('обслуживание видно в списке и чате, подробности и очередь на месте', async ({ page }, testInfo) => {
	const project = testInfo.project.name;
	const desktop = project === 'desktop';
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	const machine = seedMachine(api, {
		name: 'workstation',
		role: 'worker',
		is_carrier: true,
		accepts_remote_work: true
	});
	const runner = seedMachine(api, {
		name: 'runner-b',
		role: 'runner',
		parent_machine_id: machine.id,
		accepts_remote_work: true
	});
	const conversation = seedConversation(api, {
		title: 'Сборка релиза',
		machine: { id: machine.id, name: machine.name }
	});
	seedHistory(api, conversation, 2);
	await installChatRoutes(page, hub, api, OWNER);
	await mkdir(SHOTS, { recursive: true });
	const listBanner = page.locator('[data-maintenance-banner][data-context="list"]');
	const chatBanner = page.locator('[data-maintenance-banner][data-context="chat"]');

	const scope = [
		{ id: machine.id, name: machine.name, role: 'carrier' },
		{ id: runner.id, name: runner.name, role: 'runner' }
	];
	seedMaintenance(api, {
		active: true,
		handoff_unknown: false,
		scope_changed: false,
		machines: scope,
		queued_jobs: []
	});

	// Список с пустой очередью: плашка на месте, задачи не нужны.
	await page.goto('/sessions');
	await expect(listBanner).toContainText('Ожидает завершения обновления', { timeout: 15_000 });
	await expect(listBanner).toContainText('Очередь пуста');
	await expect(chatBanner).toHaveCount(0);
	await page.screenshot({ path: `${SHOTS}/${project}-01-list-empty.png` });

	// Раскрытые подробности: охват, что продолжает работать и следующее действие.
	await listBanner.locator('summary').click();
	await expect(listBanner).toContainText('workstation (несущая)');
	await expect(listBanner).toContainText('runner-b (раннер)');
	await expect(listBanner).toContainText('Продолжают работать');
	await expect(listBanner).toContainText('отмена задач');
	await expect(listBanner).toContainText('Действий не требуется');
	await page.screenshot({ path: `${SHOTS}/${project}-02-list-expanded.png` });

	// Чат без задач: та же плашка над лентой, поле ввода доступно.
	await page.goto(`/c/${conversation}`);
	await expect(chatBanner).toContainText('Ожидает завершения обновления', { timeout: 15_000 });
	await expect(chatBanner).toContainText('Очередь пуста');
	if (desktop) {
		await expect(listBanner).toBeVisible();
		await expect(chatBanner).toBeVisible();
		await expect(listBanner).toContainText('Очередь пуста');
	} else {
		await expect(listBanner).toHaveCount(0);
		await expect(chatBanner).toBeVisible();
	}
	const composer = page.locator('[data-composer] textarea');
	await expect(composer).toBeEnabled();
	await composer.fill('Проверка ввода при обслуживании');
	await expect(composer).toHaveValue('Проверка ввода при обслуживании');
	await composer.fill('');
	await page.screenshot({ path: `${SHOTS}/${project}-03-chat-empty.png` });

	await chatBanner.locator('summary').click();
	await expect(chatBanner).toContainText('Продолжают работать');
	await expect(chatBanner).toContainText('Действий не требуется');
	await page.screenshot({ path: `${SHOTS}/${project}-04-chat-expanded.png` });

	// Задача в очереди на затронутой машине ждёт завершения обновления.
	const job = seedJob(api, machine, {
		conversation_id: conversation,
		state: 'queued',
		machine_id: machine.id,
		machine_name: machine.name,
		title: 'Сборка релиза',
		shell: 'npm run build'
	});
	changeJob(hub, api, job.id, { title: 'Сборка релиза' });
	changeMaintenance(api, { queued_jobs: [{ id: job.id, conversation_id: conversation }] });
	await page.evaluate(() => window.dispatchEvent(new Event('focus')));
	await expect(chatBanner).toContainText('Задачи в очереди (1)');
	if (desktop) await expect(listBanner).toContainText('Задачи в очереди (1)');
	await expect(page.locator('.chat-header [data-role="header-jobs"]')).toContainText(
		'Ожидает завершения обновления'
	);
	await page.screenshot({ path: `${SHOTS}/${project}-05-chat-waiting-job.png` });

	await page.goto('/sessions');
	await expect(chatBanner).toHaveCount(0);
	await expect(listBanner).toContainText('Задачи в очереди (1)');
	await expect(page.locator(`[data-session="${conversation}"]`)).toContainText(
		'Ожидает завершения обновления',
		{ timeout: 15_000 }
	);
	await page.screenshot({ path: `${SHOTS}/${project}-06-list-waiting-job.png` });

	// Неизвестная передача: плашка требует проверки и безопасно сообщает о дрейфе состава.
	changeMaintenance(api, {
		handoff_unknown: true,
		scope_changed: true,
		queued_jobs: [{ id: job.id, conversation_id: conversation }]
	});
	await page.evaluate(() => window.dispatchEvent(new Event('focus')));
	await expect(listBanner).toContainText('Требуется проверка обновления');
	await listBanner.locator('summary').click();
	await expect(listBanner).toContainText('Состав затронутых машин изменился');
	await expect(listBanner).toContainText('Проверьте результат обновления на хабе');
	await expect(listBanner).toContainText('таймера нет');
	await page.screenshot({ path: `${SHOTS}/${project}-07-list-check-required.png` });

	await page.goto(`/c/${conversation}`);
	await expect(chatBanner).toContainText('Требуется проверка обновления', { timeout: 15_000 });
	if (desktop) {
		await expect(listBanner).toBeVisible();
		await expect(listBanner).toContainText('Требуется проверка обновления');
	} else {
		await expect(listBanner).toHaveCount(0);
	}
	await page.screenshot({ path: `${SHOTS}/${project}-08-chat-check-required.png` });

	// Потеря связи: последнее известное состояние с очередью остаётся с видимым возрастом.
	changeMaintenance(api, {
		handoff_unknown: false,
		scope_changed: false,
		queued_jobs: [{ id: job.id, conversation_id: conversation }]
	});
	await page.evaluate(() => window.dispatchEvent(new Event('focus')));
	await expect(chatBanner).toContainText('Ожидает завершения обновления');
	await expect(chatBanner).toContainText('Задачи в очереди (1)');
	if (desktop) await expect(listBanner).toContainText('Задачи в очереди (1)');
	await expect(page.locator('.chat-header [data-role="header-jobs"]')).toContainText(
		'Ожидает завершения обновления'
	);
	hub.acceptConnections = false;
	hub.chaos.cut();
	const stale = chatBanner.locator('[data-maintenance-stale]');
	await expect(stale).toBeVisible({ timeout: 15_000 });
	await expect(stale).toContainText('Данные устарели');
	await expect(chatBanner).toContainText('Задачи в очереди (1)');
	await expect(composer).toBeEnabled();
	await expect(page.locator('.chat-header [data-role="header-jobs"]')).toContainText(
		'Ожидает завершения обновления'
	);
	await page.screenshot({ path: `${SHOTS}/${project}-09-chat-stale.png` });
});
