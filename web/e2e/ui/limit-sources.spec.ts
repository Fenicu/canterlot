import { mkdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import {
	FAKE_LIMIT_SOURCE_MACHINES,
	FakeHubApi,
	limitSourceKeyId
} from '../../testing/fake-hub';
import { seedConversation } from '../../testing/fake-hub/seed';
import { bootSecondary } from './secondary-fixture';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const SHOTS = resolve(process.cwd(), '../.superpowers/notes/quota-303/recheck');
const M1 = FAKE_LIMIT_SOURCE_MACHINES.workstation;
const M2 = FAKE_LIMIT_SOURCE_MACHINES.laptop;
const M4 = FAKE_LIMIT_SOURCE_MACHINES.openpc;

const key = (machine_id: string, harness: string, prefix?: string) =>
	limitSourceKeyId({
		machine_id,
		harness,
		group: prefix ? { kind: 'prefix', prefix } : { kind: 'native' }
	});

const PI_CODEX_M1 = key(M1, 'pi', 'openai-codex');
const PI_CODEX_M2 = key(M2, 'pi', 'openai-codex');
const PI_OPENAI_M1 = key(M1, 'pi', 'openai');
const PI_KIMI_M1 = key(M1, 'pi', 'kimi-coding');
const PI_GO_M1 = key(M1, 'pi', 'opencode-go');
const OPENCODE_GO_M1 = key(M1, 'opencode', 'opencode-go');
const OPENCODE_GO_M4 = key(M4, 'opencode', 'opencode-go');
const STUDIO_PI_CODEX = key(FAKE_LIMIT_SOURCE_MACHINES.studio, 'pi', 'openai-codex');
const CODEX_M1 = key(M1, 'codex');
const ANTHROPIC_OPENCODE_M1 = key(M1, 'opencode', 'anthropic');
const LEGACY_PROVIDER_M1 = key(M1, 'pi', 'legacy-provider');

function withLimits(api: FakeHubApi) {
	const observed = new Date(Date.now() - 60_000).toISOString();
	const resets = new Date(Date.now() + 2 * 3_600_000).toISOString();
	api.limits = [
		{
			provider: 'claude',
			account: 'owner',
			five_hour: { used_permille: 220, resets_at: resets, observed_at: observed },
			weekly: { used_permille: 450, resets_at: resets, observed_at: observed },
			weekly_reserve_active: false
		},
		{
			provider: 'codex',
			account: 'work',
			five_hour: { used_permille: 410, resets_at: resets, observed_at: observed },
			weekly: { used_permille: 710, resets_at: resets, observed_at: observed },
			weekly_reserve_active: true
		},
		{
			provider: 'opencode',
			account: 'work',
			five_hour: { used_permille: 120, resets_at: resets, observed_at: observed },
			weekly: { used_permille: 340, resets_at: resets, observed_at: observed },
			monthly: { used_permille: 500, resets_at: resets, observed_at: observed },
			weekly_reserve_active: false
		},
		{
			provider: 'kimi',
			account: 'work',
			five_hour: { used_permille: 50, resets_at: resets, observed_at: observed },
			monthly: { used_permille: 650, resets_at: resets, observed_at: observed },
			weekly_reserve_active: false
		}
	];
	api.limitSettings = {
		warn_remaining_pct: 20,
		danger_remaining_pct: 5,
		reserve_remaining_pct: 7
	};
}

function seedWait(api: FakeHubApi): string {
	const waitId = seedConversation(api, {
		title: 'Задача с ожиданием квоты',
		machine: { id: M1, name: 'workstation' },
		harness: { id: 'pi', title: 'Pi', provider: 'pi' },
		model: 'openai-codex/gpt-6.1-sol',
		queue: {
			queued: 2,
			pause_reasons: [],
			hold_reasons: [
				{
					reason: 'weekly_reserve',
					provider: 'codex',
					account: 'work',
					resets_at: new Date(Date.now() + 2 * 86_400_000).toISOString()
				}
			]
		}
	});
	api.bindLimitSourceWait(
		{ machine_id: M1, harness: 'pi', group: { kind: 'prefix', prefix: 'openai-codex' } },
		waitId,
		{
			title: 'Задача с ожиданием квоты',
			model: 'openai-codex/gpt-6.1-sol',
			queuedInputs: 2,
			wakesCancelled: 1,
			waitingLine: 'Удержание недельного резерва: ChatGPT@work',
			reserve: true
		}
	);
	return waitId;
}

async function bootSources(
	page: Page,
	path = '/settings?c=limits',
	patch?: (api: FakeHubApi) => void,
	waitSources = true
) {
	const booted = await bootSecondary(page, path, (api) => {
		withLimits(api);
		patch?.(api);
	});
	await expect(page.locator('main[data-settings]')).toHaveAttribute('data-secondary-ready', '');
	if (waitSources) await expect(page.locator('[data-limit-sources-pairs]')).toBeVisible();
	return booted;
}

function nav(page: Page) {
	return page.getByRole('navigation', { name: 'Разделы настроек' });
}

function consumer(page: Page, id: string) {
	return page.locator(`[data-consumer="${id}"]`);
}

function sourceCard(page: Page, pair: string) {
	return page.locator(`[data-source="${pair}"]`);
}

function editorDialog(page: Page) {
	return page.getByRole('dialog', { name: 'Настройка источника' });
}

async function openEditor(page: Page, id: string) {
	const card = consumer(page, id);
	const button = card.getByRole('button', { name: /Настроить|Исправить/ });
	await expect(button).toBeVisible();
	await tapOrClick(page, button);
	const dialog = editorDialog(page);
	await expect(dialog).toBeVisible();
	return { dialog, button };
}

async function tapOrClick(page: Page, locator: Locator) {
	const touch = await page.evaluate(() =>
		window.matchMedia('(pointer: coarse)').matches || navigator.maxTouchPoints > 0
	);
	if (touch) await locator.tap();
	else await locator.click();
}

function counts(api: FakeHubApi) {
	const calls = api.limitSources.calls;
	return {
		get: calls.filter((call) => call.kind === 'get').length,
		preview: calls.filter((call) => call.kind === 'preview').length,
		put: calls.filter((call) => call.kind === 'put').length
	};
}

function emitRefreshEvents(api: FakeHubApi) {
	api.hub.append('machines', {
		kind: 'machine_report_updated',
		payload: {
			machine_id: M1,
			worker_version: 'test',
			capabilities: [],
			limits_ok: true,
			home_dir: null,
			missing_harnesses: []
		}
	});
	api.hub.append('conversations', {
		kind: 'limits_providers_changed',
		payload: {
			providers: ['claude', 'codex', 'opencode', 'kimi'],
			accounts: [
				{ provider: 'claude', account: 'owner' },
				{ provider: 'codex', account: 'work' },
				{ provider: 'opencode', account: 'work' },
				{ provider: 'opencode', account: 'personal' },
				{ provider: 'kimi', account: 'work' }
			]
		}
	});
	api.hub.flush();
}

async function measureEditor(page: Page, dialog: Locator, label: string, actionName = 'Отмена') {
	const report = await dialog.evaluate((root) => {
		const viewportWidth = document.documentElement.clientWidth;
		const viewportHeight = document.documentElement.clientHeight;
		const rect = root.getBoundingClientRect();
		const body = root.querySelector<HTMLElement>('.body');
		const footer = root.querySelector<HTMLElement>('.sheet-footer');
		const controls = [...root.querySelectorAll<HTMLElement>('button, label.choice, summary')]
			.filter((node) => {
				const r = node.getBoundingClientRect();
				return r.width > 0 && r.height > 0 && getComputedStyle(node).visibility !== 'hidden';
			})
			.map((node) => {
				const r = node.getBoundingClientRect();
				const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
				const interactive = node.matches('button') ? node : node.querySelector<HTMLElement>('input, summary') ?? node;
				return {
					name: node.getAttribute('aria-label') || (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 40),
					tag: node.tagName,
					left: r.left,
					right: r.right,
					top: r.top,
					bottom: r.bottom,
					height: r.height,
					hit: Boolean(hit && (hit === interactive || node.contains(hit)))
				};
			});
		return {
			viewportWidth,
			viewportHeight,
			docOverflow: document.documentElement.scrollWidth - viewportWidth,
			left: rect.left,
			right: rect.right,
			top: rect.top,
			bottom: rect.bottom,
			dialogOverflow: root.scrollWidth - root.clientWidth,
			bodyOverflow: body ? body.scrollWidth - body.clientWidth : 0,
			footerVisible: footer ? footer.getBoundingClientRect().bottom <= viewportHeight + 1 : false,
			controls
		};
	});
	expect(report.docOverflow, `${label}: page overflow`).toBeLessThanOrEqual(1);
	expect(report.dialogOverflow, `${label}: dialog overflow`).toBeLessThanOrEqual(1);
	expect(report.bodyOverflow, `${label}: body overflow`).toBeLessThanOrEqual(1);
	expect(report.left, `${label}: left`).toBeGreaterThanOrEqual(-1);
	expect(report.right, `${label}: right`).toBeLessThanOrEqual(report.viewportWidth + 1);
	expect(report.top, `${label}: top`).toBeGreaterThanOrEqual(-1);
	expect(report.bottom, `${label}: bottom`).toBeLessThanOrEqual(report.viewportHeight + 1);
	expect(report.footerVisible, `${label}: footer visible`).toBe(true);
	for (const control of report.controls) {
		expect(control.height, `${label}: ${control.name} height`).toBeGreaterThanOrEqual(43.5);
		expect(control.left, `${label}: ${control.name} left`).toBeGreaterThanOrEqual(-1);
		expect(control.right, `${label}: ${control.name} right`).toBeLessThanOrEqual(report.viewportWidth + 1);
	}
	const action = report.controls.find((control) => control.tag === 'BUTTON' && control.name === actionName);
	expect(action, `${label}: action ${actionName}`).toBeTruthy();
	expect(action?.hit, `${label}: ${actionName} hit`).toBe(true);
	expect(action!.top, `${label}: ${actionName} top`).toBeGreaterThanOrEqual(0);
	expect(action!.bottom, `${label}: ${actionName} bottom`).toBeLessThanOrEqual(report.viewportHeight + 1);
}

async function expectReviewVisible(page: Page, dialog: Locator, label: string) {
	const report = await dialog.evaluate((root) => {
		const body = root.querySelector<HTMLElement>('.body')!;
		const bodyRect = body.getBoundingClientRect();
		const rect = (selector: string) => {
			const element = root.querySelector(selector);
			if (!element) return null;
			const r = element.getBoundingClientRect();
			return { top: r.top, bottom: r.bottom, left: r.left, right: r.right, height: r.height };
		};
		const warnings = [...root.querySelectorAll<HTMLElement>('[data-limit-source-impact-summary] .warning')]
			.map((element) => {
				const r = element.getBoundingClientRect();
				return { text: (element.textContent ?? '').trim(), top: r.top, bottom: r.bottom, left: r.left, right: r.right };
			});
		const save = [...root.querySelectorAll<HTMLButtonElement>('button')]
			.find((button) => (button.textContent ?? '').includes('Сохранить привязку'));
		const saveRect = save?.getBoundingClientRect();
		const hit = saveRect ? document.elementFromPoint(saveRect.left + saveRect.width / 2, saveRect.top + saveRect.height / 2) : null;
		return {
			viewportWidth: document.documentElement.clientWidth,
			viewportHeight: document.documentElement.clientHeight,
			scrollTop: body.scrollTop,
			bodyRect: { top: bodyRect.top, bottom: bodyRect.bottom, left: bodyRect.left, right: bodyRect.right },
			change: rect('[data-limit-source-change]'),
			action: rect('[data-limit-source-action-text]'),
			impact: rect('[data-limit-source-impact-summary]'),
			warnings,
			save: saveRect
				? {
						top: saveRect.top,
						bottom: saveRect.bottom,
						left: saveRect.left,
						right: saveRect.right,
						height: saveRect.height,
						hit: Boolean(hit && (hit === save || save!.contains(hit)))
					}
				: null
		};
	});
	expect(report.scrollTop, `${label}: review must be scrolled to top`).toBeLessThanOrEqual(1);
	for (const [name, box] of [
		['change', report.change],
		['action', report.action],
		['impact', report.impact]
	] as const) {
		expect(box, `${label}: ${name}`).not.toBeNull();
		expect(box!.top, `${label}: ${name} top`).toBeGreaterThanOrEqual(0);
		expect(box!.bottom, `${label}: ${name} bottom`).toBeLessThanOrEqual(report.bodyRect.bottom + 1);
		expect(box!.left, `${label}: ${name} left`).toBeGreaterThanOrEqual(report.bodyRect.left - 1);
		expect(box!.right, `${label}: ${name} right`).toBeLessThanOrEqual(report.bodyRect.right + 1);
	}
	for (const warning of report.warnings) {
		expect(warning.top, `${label}: warning ${warning.text} top`).toBeGreaterThanOrEqual(0);
		expect(warning.bottom, `${label}: warning ${warning.text} bottom`).toBeLessThanOrEqual(report.bodyRect.bottom + 1);
	}
	expect(report.save, `${label}: save`).not.toBeNull();
	expect(report.save!.height, `${label}: save height`).toBeGreaterThanOrEqual(43.5);
	expect(report.save!.top, `${label}: save top`).toBeGreaterThanOrEqual(0);
	expect(report.save!.bottom, `${label}: save bottom`).toBeLessThanOrEqual(report.viewportHeight + 1);
	expect(report.save!.hit, `${label}: save hit-test before scroll`).toBe(true);
}

async function expectWarningActionVisible(dialog: Locator, warningText: string, buttonName: string, label: string) {
	const report = await dialog.evaluate((root, expectedButton) => {
		const body = root.querySelector<HTMLElement>('.body')!;
		const bodyRect = body.getBoundingClientRect();
		const alert = [...root.querySelectorAll<HTMLElement>('[role="alert"]')]
			.find((element) => (element.textContent ?? '').includes(expectedButton.warning));
		const alertRect = alert?.getBoundingClientRect();
		const button = [...root.querySelectorAll<HTMLButtonElement>('button')]
			.find((item) => (item.textContent ?? '').includes(expectedButton.button));
		const buttonRect = button?.getBoundingClientRect();
		const hit = buttonRect
			? document.elementFromPoint(buttonRect.left + buttonRect.width / 2, buttonRect.top + buttonRect.height / 2)
			: null;
		return {
			viewportHeight: document.documentElement.clientHeight,
			scrollTop: body.scrollTop,
			bodyRect: { top: bodyRect.top, bottom: bodyRect.bottom },
			alert: alertRect ? { top: alertRect.top, bottom: alertRect.bottom } : null,
			button: buttonRect
				? {
						top: buttonRect.top,
						bottom: buttonRect.bottom,
						height: buttonRect.height,
						hit: Boolean(hit && (hit === button || button!.contains(hit)))
					}
				: null
		};
	}, { warning: warningText, button: buttonName });
	expect(report.scrollTop, `${label}: warning review scrolled to top`).toBeLessThanOrEqual(1);
	expect(report.alert, `${label}: warning visible`).not.toBeNull();
	expect(report.alert!.top, `${label}: warning top`).toBeGreaterThanOrEqual(0);
	expect(report.alert!.bottom, `${label}: warning bottom`).toBeLessThanOrEqual(report.bodyRect.bottom + 1);
	expect(report.button, `${label}: retry button`).not.toBeNull();
	expect(report.button!.height, `${label}: retry height`).toBeGreaterThanOrEqual(43.5);
	expect(report.button!.bottom, `${label}: retry bottom`).toBeLessThanOrEqual(report.viewportHeight + 1);
	expect(report.button!.hit, `${label}: retry hit`).toBe(true);
}

async function measureSources(page: Page, label: string) {
	const report = await page.locator('[data-limit-sources]').evaluate((root) => {
		const viewportWidth = document.documentElement.clientWidth;
		const frame = document.querySelector<HTMLElement>('.frame');
		const buttons = [...root.querySelectorAll<HTMLElement>('button, label.choice, summary')]
			.filter((node) => {
				const rect = node.getBoundingClientRect();
				return rect.width > 0 && rect.height > 0 && getComputedStyle(node).visibility !== 'hidden';
			})
			.map((node) => {
				const rect = node.getBoundingClientRect();
				return {
					name: node.getAttribute('aria-label') || (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 32),
					height: rect.height,
					left: rect.left,
					right: rect.right
				};
			});
		const cards = [...root.querySelectorAll<HTMLElement>('.card, .notice')].map((node) => {
			const rect = node.getBoundingClientRect();
			return { left: rect.left, right: rect.right };
		});
		return {
			viewportWidth,
			docOverflow: document.documentElement.scrollWidth - viewportWidth,
			rootOverflow: root.scrollWidth - root.clientWidth,
			frameOverflow: frame ? frame.scrollWidth - frame.clientWidth : 0,
			buttons,
			cards
		};
	});
	expect(report.docOverflow, `${label}: page overflow`).toBeLessThanOrEqual(1);
	expect(report.rootOverflow, `${label}: root overflow`).toBeLessThanOrEqual(1);
	expect(report.frameOverflow, `${label}: frame overflow`).toBeLessThanOrEqual(1);
	for (const button of report.buttons) {
		expect(button.height, `${label}: ${button.name} height`).toBeGreaterThanOrEqual(43.5);
		expect(button.left, `${label}: ${button.name} left`).toBeGreaterThanOrEqual(-1);
		expect(button.right, `${label}: ${button.name} right`).toBeLessThanOrEqual(report.viewportWidth + 1);
	}
	for (const card of report.cards) {
		expect(card.left, `${label}: card left`).toBeGreaterThanOrEqual(-1);
		expect(card.right, `${label}: card right`).toBeLessThanOrEqual(report.viewportWidth + 1);
	}
}

async function setTheme(page: Page, theme: 'dark' | 'light') {
	const button = page.getByRole('button', { name: 'Сменить тему' });
	if ((await page.locator('html').getAttribute('data-theme')) !== theme) await button.click();
	await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

test('источники лимитов внутри «Лимитов и делегирования»: поиск по синонимам, 11 разделов, черновик не сбрасывается', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'desktop panel and search');
	await page.setViewportSize({ width: 1440, height: 900 });
	const { api } = await bootSources(page, '/settings?c=limits');
	await expect(nav(page).locator('a[data-category]')).toHaveCount(11);
	await expect(nav(page).locator('[data-settings-group]')).toHaveCount(4);
	await expect(page.locator('[data-settings-pane="limits"] h2', { hasText: 'Источники лимитов' })).toBeVisible();
	await expect(page.getByRole('heading', { name: 'Источники лимитов' })).toBeVisible();

	const pane = page.locator('[data-settings-pane="limits"]');
	const draft = pane.locator('[data-limit-settings] input').first();
	await draft.fill('33');
	const input = page.getByRole('searchbox', { name: 'Найти настройку' });
	const before = counts(api);
	for (const query of ['аккаунты', 'источники', 'привязки', 'chatgpt', 'opencode go']) {
		await input.fill(query);
		expect(await nav(page).locator('a[data-category]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-category'))), query).toEqual(['limits']);
		await expect(nav(page).locator('[data-category="limits"]')).toContainText(query === 'chatgpt' ? 'chatgpt' : query);
		await expect(pane).toBeVisible();
		await expect(draft).toHaveValue('33');
	}
	await input.fill('подписки');
	expect(await nav(page).locator('a[data-category]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-category')))).toContain('limits');
	await input.fill('pi');
	expect(await nav(page).locator('a[data-category]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-category')))).toContain('limits');
	expect(counts(api)).toEqual(before);
	await input.fill('');
	await expect(nav(page).locator('a[data-category]')).toHaveCount(11);
	await expect(draft).toHaveValue('33');
	await expect(pane).toBeVisible();
});

test('источники показывают пары вместе с их потребителями, Outside отдельно, внимание и независимый API', async ({
	page
}) => {
	const { api } = await bootSources(page);
	const codex = sourceCard(page, 'codex:work');
	await expect(codex).toContainText('ChatGPT · work');
	await expect(codex).toContainText('Показания есть');
	await expect(codex).toContainText('workstation, studio');
	await expect(codex).toContainText('осталось 59%');
	await expect(codex).toContainText('сброс через');
	await expect(codex).toContainText('Резерв владельца действует: оставить 7% недели');
	const personal = sourceCard(page, 'opencode:personal');
	await expect(personal).toContainText('Показаний пока нет');
	await expect(personal).toContainText('openpc');
	await expect(personal.locator(`[data-consumer="${OPENCODE_GO_M4}"]`)).toBeVisible();
	const kimi = sourceCard(page, 'kimi:work');
	await expect(kimi).toContainText('осталось 95%');
	await expect(kimi).not.toContainText('неделя');
	await expect(kimi).not.toContainText('Резерв владельца');

	const codexNative = codex.locator(`[data-consumer="${CODEX_M1}"]`);
	await expect(codexNative).toContainText('workstation · Codex · Штатные модели');
	await expect(codexNative).toContainText('Отправитель: Codex · work');
	await expect(codexNative.locator('details.models')).not.toHaveAttribute('open');
	await codexNative.locator('details.models summary').click();
	await expect(codexNative).toContainText('gpt-6.1-sol');
	const piCodex = codex.locator(`[data-consumer="${PI_CODEX_M1}"]`);
	await expect(piCodex).toContainText('workstation · Pi · openai-codex/*');
	await piCodex.locator('details.models summary').click();
	await expect(piCodex).toContainText('openai-codex/gpt-6.1-sol');
	await expect(piCodex).toContainText('ChatGPT@work (авто)');
	// Одинаковое имя модели у двух групп не сливается: полные id и привязки разные.
	expect(await codexNative.innerText()).not.toBe(await piCodex.innerText());
	// Машина только с Pi: её потребители лежат под своими источниками.
	const laptop = page.locator(`[data-machine="${M2}"]`);
	await expect(laptop).toHaveCount(2);
	expect(await laptop.evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-harness')))).toEqual(['pi', 'pi']);
	await expect(codex.locator(`[data-consumer="${PI_CODEX_M2}"]`)).toBeVisible();
	await expect(sourceCard(page, 'opencode:work').locator(`[data-consumer="${key(M2, 'pi', 'opencode-go')}"]`)).toBeVisible();
	// У одной группы не бывает двух строк.
	for (const id of [CODEX_M1, PI_CODEX_M1, PI_CODEX_M2, OPENCODE_GO_M1, PI_GO_M1, OPENCODE_GO_M4, STUDIO_PI_CODEX]) {
		await expect(consumer(page, id)).toHaveCount(1);
	}

	const outsideSection = page.locator('[data-limit-sources-outside]');
	const paidApi = outsideSection.locator(`[data-consumer="${PI_OPENAI_M1}"]`);
	await expect(paidApi).toContainText('Вне подписки');
	await expect(paidApi).toContainText('авто');
	await paidApi.locator('details.models summary').click();
	await expect(paidApi).toContainText('openai/gpt-6.1-sol');
	await expect(sourceCard(page, 'opencode:work').locator(`[data-consumer="${OPENCODE_GO_M1}"]`)).toBeVisible();
	await expect(sourceCard(page, 'opencode:work').locator(`[data-consumer="${PI_GO_M1}"]`)).toContainText('opencode-go/*');

	const attention = page.locator('[data-limit-sources-attention]');
	const conflict = attention.locator(`[data-consumer="${STUDIO_PI_CODEX}"]`);
	await expect(conflict).toContainText('Конфликт привязки');
	await expect(conflict).toContainText('Локальный источник сообщает другую метку (work)');
	await expect(conflict).not.toContainText('показаний пока нет');
	await expect(attention.locator(`[data-rule="${LEGACY_PROVIDER_M1}"]`)).toContainText('Ключа больше нет в каталоге машины');
	const unavailableRule = attention.locator(`[data-consumer="${ANTHROPIC_OPENCODE_M1}"]`);
	await expect(unavailableRule).toContainText('Выбранная пара OpenCode Go@old больше не предлагается');
	await expect(unavailableRule).toContainText('Цель правила больше не предлагается');
	await expect(attention.locator(`[data-rule="${ANTHROPIC_OPENCODE_M1}"]`)).toHaveCount(0);
	await expect(attention).toContainText('bare-model');
	await expect(attention).toContainText('Идентификатор модели без провайдера');

	// Сервер запрещает отвязку нативного источника от OpenCode Go / Kimi, и клиент не рисует Outside.
	const nativePreview = await page.evaluate(async (nativeKey) => {
		const response = await fetch('/api/v1/limit-sources/preview', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ revision: 0, key: nativeKey, action: { kind: 'outside' } })
		});
		return { status: response.status, body: await response.json() };
	}, {
		machine_id: M1,
		harness: 'pi',
		group: { kind: 'prefix', prefix: 'kimi-coding' }
	});
	expect(nativePreview.status).toBe(422);
	expect(nativePreview.body.error.details.detail).toBe('native_detachment');

	const kimiCard = sourceCard(page, 'kimi:work').locator(`[data-consumer="${PI_KIMI_M1}"]`);
	await expect(kimiCard).toBeVisible();
	await openEditor(page, PI_KIMI_M1);
	const kimiDialog = editorDialog(page);
	const kimiChoices = await kimiDialog.locator('[data-choice]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-choice')));
	expect(kimiChoices).toEqual(['pair:kimi:work']);
	await expect(kimiDialog.locator('[data-choice="auto"]')).toHaveCount(0);
	await kimiDialog.getByRole('button', { name: 'Отмена' }).click();
	await expect(kimiDialog).toBeHidden();

	const piOpenAiEditor = await openEditor(page, PI_OPENAI_M1);
	await expect(piOpenAiEditor.dialog.locator('[data-choice="outside"]')).toContainText('Вне подписки');
	await expect(piOpenAiEditor.dialog.locator('[data-choice="outside"]')).toContainText('Не привязывать проверки лимитов группы к подписке');
	await piOpenAiEditor.dialog.getByRole('button', { name: 'Отмена' }).click();
	await expect(piOpenAiEditor.dialog).toBeHidden();

	// Автоконфликт тоже открывается на исправление из блока внимания.
	const conflictEditor = await openEditor(page, STUDIO_PI_CODEX);
	await expect(conflictEditor.dialog.locator('[data-choice="outside"]')).toBeVisible();
	await conflictEditor.dialog.getByRole('button', { name: 'Отмена' }).click();
	await expect(conflictEditor.dialog).toBeHidden();
	expect(counts(api).put).toBe(0);
});

test('редактор: обзор до и после с ожидающим ходом без записи, сохранение с двойным нажатием и обновлением', async ({
	page
}) => {
	mkdirSync(SHOTS, { recursive: true });
	const { api } = await bootSources(page, '/settings?c=limits', seedWait);
	const before = counts(api);
	expect(before.put).toBe(0);
	const { dialog } = await openEditor(page, PI_CODEX_M1);
	expect(counts(api)).toEqual(before);
	const choices = await dialog.locator('[data-choice]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-choice')));
	expect(choices).toEqual([
		'pair:claude:owner',
		'pair:codex:work',
		'pair:opencode:personal',
		'pair:opencode:work',
		'pair:kimi:work',
		'outside'
	]);
	await expect(dialog.locator('[data-choice="auto"]')).toHaveCount(0);
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toBeDisabled();
	await expect(dialog).toContainText('Сначала выберите вариант');
	await dialog.locator('[data-choice="pair:kimi:work"]').click();
	const preview = dialog.locator('[data-limit-source-preview]');
	await expect(preview).toBeVisible();
	// Варианты скрыты, пока идёт обзор: сначала видно «было → станет» и последствия.
	await expect(dialog.locator('[data-choice]')).toHaveCount(0);
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Авто: ChatGPT · work');
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Вручную: Kimi · work');
	await expect(preview.locator('[data-limit-source-action-text]')).toContainText('Учитывать при проверке лимитов как Kimi · work');
	await expect(preview.locator('[data-limit-source-action-text]')).toContainText('Оплата, вход, модель и доступ не меняются');
	await expect(preview.locator('[data-limit-source-action-text]')).not.toContainText('не расходовать квоту');
	const impactSummary = preview.locator('[data-limit-source-impact-summary]');
	await expect(impactSummary).toContainText('Затронуто ожидающих сессий: 1');
	await expect(impactSummary).toContainText('снимутся удержания');
	await expect(impactSummary).toContainText('Разрешение тратить резерв будет отозвано');
	await expect(impactSummary).toContainText('Текущие запланированные пробуждения будут отменены: 1');
	await expect(impactSummary).toContainText('новые условия могут создать новые');
	await expect(impactSummary).not.toContainText('навсегда');
	const impacts = preview.locator('[data-limit-source-impacts]');
	await impacts.locator('summary').click();
	await expect(impacts).toContainText('Задача с ожиданием квоты');
	await expect(impacts).toContainText('Ожидания снимутся');
	await expect(impacts).toContainText('Удержание недельного резерва: ChatGPT@work');
	await expect(impacts).toContainText('В очереди ждёт сообщений: 2');
	await expect(impacts).toContainText('Разрешение тратить резерв будет отозвано');
	await expect(impacts).toContainText('Отмена касается текущих пробуждений');
	await expect(impacts.locator('[data-effect]')).toHaveAttribute('data-effect', 'holds_removed');
	const models = preview.locator('.review-models');
	await models.locator('summary').click();
	await expect(models).toContainText('openai-codex/gpt-6.1-sol');
	await expect(models).toContainText('ChatGPT@work (авто)');
	await expect(models).toContainText('Kimi@work (вручную');
	expect(counts(api)).toEqual({ ...before, preview: before.preview + 1 });
	expect(api.limitSourcesSaveApplied).toBe(0);
	await dialog.getByRole('button', { name: 'Изменить вариант' }).click();
	await expect(dialog.locator('[data-step="choices"]')).toBeVisible();
	await expect(dialog.locator('[data-choice="pair:kimi:work"] input')).toBeFocused();
	await dialog.getByRole('button', { name: 'Отмена' }).click();
	await expect(dialog).toBeHidden();
	expect(counts(api).put).toBe(0);
	expect(api.limitSourcesSaveApplied).toBe(0);

	await openEditor(page, PI_CODEX_M1);
	await dialog.locator('[data-choice="pair:kimi:work"]').click();
	await expect(preview).toBeVisible();
	const save = dialog.getByRole('button', { name: 'Сохранить привязку' });
	await expect(save).toBeEnabled();
	await save.evaluate((element) => {
		(element as HTMLButtonElement).click();
		(element as HTMLButtonElement).click();
	});
	await expect(dialog).toBeHidden();
	await expect.poll(() => ({ applied: api.limitSourcesSaveApplied, puts: counts(api).put })).toEqual({
		applied: 1,
		puts: 1
	});
	const putCall = api.limitSources.calls.find((call) => call.kind === 'put');
	expect(putCall?.key).toEqual(expect.any(String));
	const waitId = [...api.limitSourceWaits.values()][0]!.conversationId;
	expect((api.details.get(waitId) as { queue?: { hold_reasons?: unknown[] } }).queue?.hold_reasons).toEqual([]);
	expect((api.list.get(waitId)?.queue.hold_reasons ?? []).length).toBe(0);
	await expect(page.locator('[data-limit-sources] [role="status"]').first()).toContainText('Привязка сохранена');
	// После сохранения потребитель переехал под новый источник и помечен как ручной.
	await expect(sourceCard(page, 'codex:work').locator(`[data-consumer="${PI_CODEX_M1}"]`)).toHaveCount(0);
	const moved = sourceCard(page, 'kimi:work').locator(`[data-consumer="${PI_CODEX_M1}"]`);
	await expect(moved).toBeVisible();
	await expect(moved).toContainText('вручную');
	await moved.locator('details.models summary').click();
	await expect(moved).toContainText('Kimi@work (вручную');
	await expect.poll(() => counts(api).get).toBeGreaterThanOrEqual(before.get + 1);

	// Повторное открытие: явный сброс к авто доступен, а та же ручная цель заблокирована как no-op.
	await openEditor(page, PI_CODEX_M1);
	await expect(dialog.locator('[data-choice="auto"]')).toBeVisible();
	await expect(dialog.locator('[data-choice="pair:kimi:work"]')).toHaveAttribute('data-disabled', 'true');
	await expect(dialog.locator('[data-choice="pair:kimi:work"] input')).toBeDisabled();
	await expect(dialog.locator('[data-choice="pair:codex:work"] input')).toBeEnabled();
	await dialog.getByRole('button', { name: 'Отмена' }).click();
	await expect(dialog).toBeHidden();
});

test('редактор: осиротевшее правило сбрасывается к авто только после предпросмотра', async ({
	page
}) => {
	const { api } = await bootSources(page);
	const attention = page.locator('[data-limit-sources-attention]');
	const ruleCard = attention.locator(`[data-rule="${LEGACY_PROVIDER_M1}"]`);
	await expect(ruleCard).toBeVisible();
	await ruleCard.getByRole('button', { name: /Открыть правило/ }).click();
	const dialog = editorDialog(page);
	await expect(dialog).toBeVisible();
	await expect(dialog).toContainText('Ключа больше нет в каталоге машины');
	const choices = await dialog.locator('[data-choice]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-choice')));
	expect(choices).toEqual(['auto']);
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toBeDisabled();
	await dialog.locator('[data-choice="auto"]').click();
	const preview = dialog.locator('[data-limit-source-preview]');
	await expect(preview).toBeVisible();
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Вручную: Kimi · work');
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Ключ отсутствует в каталоге машины');
	await expect(preview.locator('[data-limit-source-action-text]')).toContainText('Вернуть проверки лимитов по правилам харнесса и модели');
	expect(counts(api).put).toBe(0);
	await dialog.getByRole('button', { name: 'Сохранить привязку' }).click();
	await expect(dialog).toBeHidden();
	await expect.poll(() => api.limitSourcesSaveApplied).toBe(1);
	await expect(attention.locator(`[data-rule="${LEGACY_PROVIDER_M1}"]`)).toHaveCount(0);
	await expect(api.limitSources.calls.filter((call) => call.kind === 'put')).toHaveLength(1);
});

test('редактор: потерянный ответ сохраняется тем же ключом, повтор не применяет дважды', async ({
	page
}) => {
	const { api } = await bootSources(page);
	const { dialog } = await openEditor(page, PI_CODEX_M2);
	await dialog.locator('[data-choice="pair:codex:work"]').click();
	const preview = dialog.locator('[data-limit-source-preview]');
	await expect(preview).toBeVisible();
	await expect(preview.locator('[data-limit-source-action-text]')).toContainText('Учитывать при проверке лимитов как ChatGPT · work');
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Авто: ChatGPT · work');
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Вручную: ChatGPT · work');
	api.limitSourcesDropPutResponseOnce = true;
	const save = dialog.getByRole('button', { name: 'Сохранить привязку' });
	await save.click();
	await expect(dialog.getByRole('alert')).toContainText('Связь прервалась');
	await expect(preview).toBeVisible();
	expect(api.limitSourcesSaveApplied).toBe(1);
	expect(counts(api).put).toBe(1);
	await save.click();
	await expect(dialog).toBeHidden();
	await expect.poll(() => ({ applied: api.limitSourcesSaveApplied, puts: counts(api).put })).toEqual({
		applied: 1,
		puts: 2
	});
	const puts = api.limitSources.calls.filter((call) => call.kind === 'put');
	expect(puts).toHaveLength(2);
	expect(puts[0]!.key).toBe(puts[1]!.key);
	expect(puts[0]!.body).toEqual(puts[1]!.body);
});

test('редактор: устаревший предпросмотр и конфликт сохранения требуют нового предпросмотра', async ({
	page
}) => {
	const { api } = await bootSources(page);
	const { dialog } = await openEditor(page, PI_CODEX_M1);
	api.bumpLimitSourcesRevision();
	await dialog.locator('[data-choice="pair:kimi:work"]').click();
	await expect(dialog.getByRole('alert')).toContainText('Данные для предпросмотра уже изменились');
	await expect(dialog.getByRole('button', { name: 'Проверить выбранный вариант заново' })).toBeVisible();
	await expect(dialog.locator('[data-limit-source-preview]')).toHaveCount(0);
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toHaveCount(0);
	expect(counts(api).put).toBe(0);
	await dialog.getByRole('button', { name: 'Проверить выбранный вариант заново' }).click();
	await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toBeEnabled();
	await dialog.getByRole('button', { name: 'Закрыть' }).click();
	await expect(dialog).toBeHidden();

	const second = await openEditor(page, PI_CODEX_M2);
	await second.dialog.locator('[data-choice="outside"]').click();
	await expect(second.dialog.locator('[data-limit-source-preview]')).toBeVisible();
	api.bumpLimitSourcesRevision();
	const putsBefore = counts(api).put;
	await second.dialog.getByRole('button', { name: 'Сохранить привязку' }).click();
	await expect(second.dialog.getByRole('alert')).toContainText('Сохранение не выполнено');
	await expect(second.dialog.getByRole('button', { name: 'Проверить выбранный вариант заново' })).toBeVisible();
	await expect(second.dialog.locator('[data-limit-source-preview]')).toHaveCount(0);
	expect(counts(api).put).toBe(putsBefore + 1);
	expect(api.limitSourcesSaveApplied).toBe(0);
	await second.dialog.getByRole('button', { name: 'Проверить выбранный вариант заново' }).click();
	await expect(second.dialog.locator('[data-limit-source-preview]')).toBeVisible();
	await second.dialog.getByRole('button', { name: 'Сохранить привязку' }).click();
	await expect(second.dialog).toBeHidden();
	await expect(api.limitSourcesSaveApplied).toBe(1);
	expect(counts(api).put).toBe(putsBefore + 2);
});

test('редактор: быстрый A→B→A, возврат к выбору, клавиатура, Back и поздний ответ не перетирают выбор', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'desktop keyboard and history');
	await page.setViewportSize({ width: 1440, height: 900 });
	const { api } = await bootSources(page);
	let releasePreview: () => void = () => undefined;
	const previewGate = new Promise<void>((resolveGate) => {
		releasePreview = resolveGate;
	});
	api.limitSourcesGates.preview.push(previewGate);
	const trigger = consumer(page, PI_CODEX_M1).getByRole('button', { name: /Настроить/ });
	await trigger.focus();
	await page.keyboard.press('Enter');
	const dialog = editorDialog(page);
	await expect(dialog).toBeVisible();
	await dialog.locator('[data-choice="outside"]').click();
	await expect(dialog.locator('[data-limit-source-review]')).toContainText('Проверяем изменения на сервере');
	// Возврат к варианту очищает ожидающий предпросмотр и ставит фокус на выбранный пункт.
	await dialog.getByRole('button', { name: 'Изменить вариант' }).click();
	await expect(dialog.locator('[data-choice="outside"] input')).toBeFocused();
	// Клавиатура выбирает второй вариант; поздний ответ первого не перетирает обзор.
	await dialog.locator('[data-choice="pair:kimi:work"] input').focus();
	await page.keyboard.press('Space');
	const preview = dialog.locator('[data-limit-source-preview]');
	await expect(preview).toBeVisible();
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Вручную: Kimi · work');
	releasePreview();
	await expect.poll(() => counts(api).preview).toBe(2);
	await expect(preview.locator('[data-limit-source-change]')).toContainText('Вручную: Kimi · work');
	await expect(preview.locator('[data-limit-source-change]')).not.toContainText('Вне подписки');
	expect(counts(api).put).toBe(0);

	await page.goBack();
	await expect(dialog).toBeHidden();
	await expect(trigger).toBeFocused();
	await expect(page).toHaveURL(/\/settings\?c=limits$/);
	expect(counts(api).put).toBe(0);
	await expect(page.locator('[data-settings-pane="limits"]')).toBeVisible();
});

test('обновления каналов перечитывают источники, а конфликт ревизии обновляет экран без старого предпросмотра', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'desktop channel events');
	await page.setViewportSize({ width: 1440, height: 900 });
	const { api } = await bootSources(page);
	await expect.poll(() => counts(api).get).toBe(1);
	emitRefreshEvents(api);
	await expect.poll(() => counts(api).get).toBeGreaterThanOrEqual(2);
	const { dialog } = await openEditor(page, PI_CODEX_M1);
	await dialog.locator('[data-choice="pair:kimi:work"]').click();
	await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
	api.bumpLimitSourcesRevision();
	emitRefreshEvents(api);
	await expect(dialog.getByRole('alert')).toContainText('Данные изменились после предпросмотра');
	await expect(dialog.locator('[data-limit-source-preview]')).toHaveCount(0);
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toHaveCount(0);
	await dialog.getByRole('button', { name: 'Закрыть' }).click();
	await expect(dialog).toBeHidden();
});

test('телефон: обзор до и после и предупреждения видны до сохранения для первого и последнего выбора', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'phone', 'phone geometry');
	mkdirSync(SHOTS, { recursive: true });
	await bootSources(page, '/settings?c=limits', seedWait);
	const trigger = consumer(page, PI_CODEX_M1).getByRole('button', { name: /Настроить/ });
	const dialog = editorDialog(page);
	for (const config of [
		{ width: 360, font: '125%', theme: 'dark' as const },
		{ width: 384, font: '125%', theme: 'light' as const },
		{ width: 390, font: '100%', theme: 'dark' as const },
		{ width: 412, font: '125%', theme: 'dark' as const }
	]) {
		await page.setViewportSize({ width: config.width, height: 800 });
		await page.evaluate((font) => {
			document.documentElement.style.fontSize = font;
		}, config.font);
		await setTheme(page, config.theme);
		await trigger.scrollIntoViewIfNeeded();
		await trigger.tap();
		await expect(dialog).toBeVisible();
		const label = `${config.width}/${config.font}/${config.theme}`;
		// Первый вариант: важные предупреждения о резерве и пробуждениях должны быть видны до Save.
		await dialog.locator('[data-choice="pair:claude:owner"]').tap();
		await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
		await expect(dialog.locator('[data-limit-source-impact-summary]')).toContainText('Разрешение тратить резерв будет отозвано');
		await expect(dialog.locator('[data-limit-source-impact-summary]')).toContainText('Текущие запланированные пробуждения будут отменены: 1');
		await expectReviewVisible(page, dialog, `${label}/first`);
		if (config.width === 360 && config.font === '125%') {
			await page.screenshot({ path: join(SHOTS, 'limit-sources-review-360-125-dark.png') });
		}
		await dialog.getByRole('button', { name: 'Изменить вариант' }).tap();
		await expect(dialog.locator('[data-choice="outside"]')).toBeVisible();
		// Последний вариант прокручен вниз перед касанием; обзор снова открывается сверху.
		const last = dialog.locator('[data-choice="outside"]');
		await last.scrollIntoViewIfNeeded();
		await last.tap();
		await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
		await expect(dialog.locator('[data-limit-source-change]')).toContainText('Авто: ChatGPT · work');
		await expect(dialog.locator('[data-limit-source-change]')).toContainText('Вне подписки');
		await expect(dialog.locator('[data-limit-source-action-text]')).toContainText('Не привязывать к подписке при проверке лимитов');
		await expectReviewVisible(page, dialog, `${label}/last`);
		if (config.width === 412 && config.font === '125%') {
			await page.screenshot({ path: join(SHOTS, 'limit-sources-review-412-125-dark.png') });
		}
		await dialog.getByRole('button', { name: 'Закрыть' }).tap();
		await expect(dialog).toBeHidden();
	}
});

test('телефон: после прокрутки к последнему выбору предупреждение 409 и повтор видны сразу', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'phone', 'phone geometry');
	await page.setViewportSize({ width: 360, height: 800 });
	await page.evaluate(() => {
		document.documentElement.style.fontSize = '125%';
	});
	const { api } = await bootSources(page);
	const trigger = consumer(page, PI_CODEX_M1).getByRole('button', { name: /Настроить/ });
	await trigger.scrollIntoViewIfNeeded();
	await trigger.tap();
	const dialog = editorDialog(page);
	await expect(dialog).toBeVisible();
	const body = dialog.locator('.body');
	await body.evaluate((element) => {
		element.scrollTop = element.scrollHeight;
	});
	expect(await body.evaluate((element) => element.scrollTop)).toBeGreaterThan(0);
	api.bumpLimitSourcesRevision();
	await dialog.locator('[data-choice="outside"]').tap();
	await expect(dialog.getByRole('alert')).toContainText('Данные для предпросмотра уже изменились');
	await expectWarningActionVisible(dialog, 'Данные для предпросмотра уже изменились', 'Проверить выбранный вариант заново', '409');
	await expect(dialog.locator('[data-limit-source-preview]')).toHaveCount(0);
	await expect(dialog.getByRole('button', { name: 'Сохранить привязку' })).toHaveCount(0);
	expect(counts(api).put).toBe(0);
	await dialog.getByRole('button', { name: 'Проверить выбранный вариант заново' }).tap();
	await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
	await expectReviewVisible(page, dialog, '409-repreview');
	await dialog.getByRole('button', { name: 'Закрыть' }).tap();
	await expect(dialog).toBeHidden();
});

test('телефон: источники и редактор на 360/384/390/412, 125% шрифта и в обеих темах без переполнения', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'phone', 'phone geometry');
	await page.setViewportSize({ width: 360, height: 800 });
	await bootSources(page, '/settings', undefined, false);
	const search = page.getByRole('searchbox', { name: 'Найти настройку' });
	await search.fill('opencode go');
	expect(await nav(page).locator('a[data-category]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-category')))).toEqual(['limits']);
	await nav(page).locator('[data-category="limits"]').click();
	await expect(page.locator('[data-limit-sources-pairs]')).toBeVisible();
	mkdirSync(SHOTS, { recursive: true });

	const configs = [
		{ width: 360, font: '125%', theme: 'dark' as const },
		{ width: 360, font: '100%', theme: 'light' as const },
		{ width: 384, font: '125%', theme: 'light' as const },
		{ width: 390, font: '100%', theme: 'dark' as const },
		{ width: 412, font: '125%', theme: 'dark' as const },
		{ width: 412, font: '100%', theme: 'light' as const }
	];
	for (const config of configs) {
		await page.setViewportSize({ width: config.width, height: 800 });
		await page.evaluate((font) => {
			document.documentElement.style.fontSize = font;
		}, config.font);
		await setTheme(page, config.theme);
		await expect(page.locator('[data-limit-sources-pairs]')).toBeVisible();
		await measureSources(page, `${config.width}/${config.font}/${config.theme}`);
		if (config.width === 360 && config.font === '125%') {
			await page.locator('[data-limit-sources] h2').evaluate((element) => {
				element.scrollIntoView({ block: 'start' });
			});
			await page.screenshot({ path: join(SHOTS, 'limit-sources-settings-360-125-dark.png') });
		}
	}
	const trigger = consumer(page, PI_CODEX_M1).getByRole('button', { name: /Настроить/ });
	const dialog = editorDialog(page);
	for (const config of [
		{ width: 360, font: '125%', theme: 'dark' as const },
		{ width: 384, font: '125%', theme: 'light' as const },
		{ width: 390, font: '100%', theme: 'dark' as const },
		{ width: 412, font: '125%', theme: 'dark' as const }
	]) {
		await page.setViewportSize({ width: config.width, height: 800 });
		await page.evaluate((font) => {
			document.documentElement.style.fontSize = font;
		}, config.font);
		await setTheme(page, config.theme);
		await expect(page.locator('[data-limit-sources-pairs]')).toBeVisible();
		await trigger.scrollIntoViewIfNeeded();
		await trigger.tap();
		await expect(dialog).toBeVisible();
		await expect(dialog.getByRole('button', { name: 'Отмена' })).toBeVisible();
		await measureEditor(page, dialog, `${config.width}/${config.font}/${config.theme}`);
		if (config.width === 360 && config.font === '125%') {
			await page.screenshot({ path: join(SHOTS, 'limit-sources-editor-360-125-dark.png') });
		}
		await dialog.getByRole('button', { name: 'Отмена' }).tap();
		await expect(dialog).toBeHidden();
	}
	await expect(page.locator('[data-limit-sources-pairs]')).toBeVisible();
});

test('стол Firefox: источники и обзор редактора в светлой и тёмной темах', async ({
	page
}, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'desktop browser check');
	await page.setViewportSize({ width: 1440, height: 900 });
	await bootSources(page, '/settings?c=limits', seedWait);
	mkdirSync(SHOTS, { recursive: true });
	for (const theme of ['dark', 'light'] as const) {
		await setTheme(page, theme);
		await measureSources(page, `desktop/${theme}`);
		if (theme === 'light') {
			await page.screenshot({ path: join(SHOTS, 'limit-sources-settings-desktop-light.png') });
		}
	}
	const { dialog } = await openEditor(page, PI_CODEX_M1);
	await measureEditor(page, dialog, 'desktop/editor-choices');
	await dialog.locator('[data-choice="pair:kimi:work"]').click();
	await expect(dialog.locator('[data-limit-source-preview]')).toBeVisible();
	await expectReviewVisible(page, dialog, 'desktop/editor-review');
	await measureEditor(page, dialog, 'desktop/editor-review', 'Сохранить привязку');
	await page.screenshot({ path: join(SHOTS, 'limit-sources-editor-desktop-light.png') });
	await dialog.getByRole('button', { name: 'Закрыть' }).click();
	await expect(dialog).toBeHidden();
});
