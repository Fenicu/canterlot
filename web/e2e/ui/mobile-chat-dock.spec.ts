import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import type { HistoryBlock, HistoryInput } from '../../src/lib/stores/chat.svelte';
import { expect, resizeViewport, test } from './fixtures';

// Совместная проверка нижнего ряда телефона и однострочного поля (#232 + #233):
// настоящая собранная PWA на FakeHub, синтетическая очередь сообщений (не очередь запусков).
// Снимки — только по явному запросу PW_234_SHOTS=1 в игнорируемую .superpowers/screenshots.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const AT = '2026-12-14T09:00:00.000Z';
const SHOTS = process.env.PW_234_SHOTS === '1';
const SHOT_DIR = resolve(import.meta.dirname, '../../../.superpowers/screenshots/task234');

async function shot(page: Page, name: string): Promise<void> {
	if (!SHOTS) return;
	await mkdir(SHOT_DIR, { recursive: true });
	await page.screenshot({ path: resolve(SHOT_DIR, name) });
}

interface Boot {
	hub: FakeHub;
	api: FakeHubApi;
	id: string;
}

const LONG_QUEUED = [
	'Добавь в сводку сравнение с прошлой неделей и отдельно покажи заказы со статусом «ожидает оплаты» за последние три дня',
	'Проверь, что даты в выгрузке идут в ISO 8601, а суммы — в рублях с копейками без пробелов внутри строки',
	'Собери график оплат по дням и поставь рядом число возвратов, чтобы было видно долю отмен к общему объёму продаж'
];

function queuedInput(api: FakeHubApi, text: string, seq: number): HistoryInput {
	return {
		kind: 'input',
		id: api.id(),
		idempotency_key: api.id(),
		state: 'queued',
		content: [{ type: 'text', text }],
		attachments: [],
		created_seq: String(seq),
		feed_seq: null,
		created_at: AT,
		retry_of: null,
		origin: null
	};
}

interface BootOpts {
	queued?: string[];
	context?: { tokens: number; window: number } | null;
	todo?: boolean;
	plan?: boolean;
	snippet?: { title: string; body: string };
}

async function boot(page: Page, viewport: { width: number; height: number }, opts: BootOpts = {}): Promise<Boot> {
	const hub = new FakeHub();
	const api = new FakeHubApi(hub);
	hub.dictation.status = { available: true, reason: null, mode: 'gpu', engine: 'warm' };
	const machineId = api.id();
	seedMachine(api, {
		id: machineId,
		name: 'workstation',
		harnesses: [
			{
				id: 'claude_code',
				title: 'Claude Code',
				provider: 'claude',
				models: [{ id: 'opus-5.5', title: 'Opus 5.5', efforts: ['medium'] }],
				permission_modes: ['owner']
			}
		]
	});
	const queuedTexts = opts.queued ?? [];
	const firstInput = api.id();
	const id = seedConversation(api, {
		title: 'Сводка по заказам',
		harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
		activity: {
			state: 'working',
			evidence: { kind: 'working', phase: 'generating' },
			since: AT
		},
		queue: {
			queued: queuedTexts.length,
			pause_reasons: [],
			hold_reasons: []
		}
	});
	// Слот бегущего хода в событие создания не входит: его ставит снимок, как у настоящего хаба.
	for (const store of [api.list, api.details]) {
		const row = store.get(id);
		if (row) {
			row.machine = { id: machineId, name: 'workstation' };
			(row.queue as { run_slot?: unknown }).run_slot = { running: { input_id: firstInput } };
		}
	}
	const user: HistoryInput = {
		kind: 'input',
		id: firstInput,
		idempotency_key: 'dock-user-1',
		state: 'accepted',
		content: [{ type: 'text', text: 'Собери сводку по заказам за неделю и покажи график оплат по дням.' }],
		attachments: [],
		created_seq: '1',
		feed_seq: '1',
		created_at: AT,
		retry_of: null,
		origin: null
	};
	const answer: HistoryBlock = {
		kind: 'block',
		id: api.id(),
		block_kind: 'text',
		content: 'Сводка готова: 1284 заказа, из них оплачено 1190. График по дням ниже, а разбивку по статусам покажу таблицей после проверки выгрузки.',
		content_bytes: 140,
		content_truncated: false,
		created_seq: '2',
		created_at: AT,
		rev: 1,
		state: 'final',
		agent: 'агент',
		model: 'opus-5.5',
		tool_name: null,
		summary: null,
		parent_block_id: null,
		input_command_id: firstInput,
		line_count: 3
	};
	const call: HistoryBlock = {
		kind: 'block',
		id: api.id(),
		block_kind: 'tool_call',
		content: 'ok\n'.repeat(4),
		content_bytes: 12,
		content_truncated: false,
		created_seq: '3',
		created_at: AT,
		rev: 1,
		state: 'final',
		agent: 'агент',
		model: 'opus-5.5',
		tool_name: 'Read',
		summary: 'orders/report.rs',
		parent_block_id: null,
		input_command_id: firstInput,
		line_count: 4
	};
	api.histories.set(id, [
		user,
		answer,
		call,
		...queuedTexts.map((text, index) => queuedInput(api, text, 10 + index))
	]);
	api.blocks.set(answer.id, { text: answer.content, rev: 1, state: 'final' });
	api.blocks.set(call.id, { text: call.content, rev: 1, state: 'final' });
	api.bindConversation(id);
	if (opts.todo !== false) {
		api.pushTodo(id, [
			{ status: 'completed', text: 'Собрать выгрузку заказов' },
			{ status: 'in_progress', text: 'Проверить график оплат' },
			{ status: 'pending', text: 'Отправить сводку владельцу' }
		]);
	}
	if (opts.plan) {
		for (let i = 0; i < 168; i++) api.pushPlanTask({ orchestrator_id: id, title: `Готовый шаг сводки ${i + 1}`, state: 'done' });
		for (let i = 0; i < 37; i++) api.pushPlanTask({ orchestrator_id: id, title: `Ожидающий шаг сводки ${i + 1}`, state: 'waiting' });
		api.pushPlanTask({ orchestrator_id: id, title: 'Ждёт доступа к витрине оплат', state: 'blocked', blocker: 'Нужен доступ к витрине оплат' });
	}
	if (opts.context) api.pushContext(id, opts.context.tokens, opts.context.window);
	if (opts.snippet) api.createMessageSnippet({ scope: 'global', title: opts.snippet.title, body: opts.snippet.body });
	hub.flush();
	await installChatRoutes(page, hub, api, OWNER);
	await page.goto(`/c/${id}`);
	await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
	await resizeViewport(page, viewport);
	return { hub, api, id };
}

/** Новое сообщение в очереди (не запуск сессии): как хаб публикует input_queued. */
function arrive(booted: Boot, text: string, seq: number): void {
	const { hub, api, id } = booted;
	hub.append(`conversation:${id}`, {
		kind: 'input_queued',
		conversation_id: id,
		payload: {
			input_id: api.id(),
			input_seq: String(seq),
			idempotency_key: api.id(),
			state: 'queued',
			content: [{ type: 'text', text }]
		}
	});
	hub.flush();
}

function arriveScheduled(booted: Boot, text: string, state: 'pending' | 'failed'): string {
	const jobId = booted.api.id();
	booted.hub.append(`conversation:${booted.id}`, {
		kind: 'scheduled_changed',
		conversation_id: booted.id,
		payload: {
			id: jobId,
			conversation_id: booted.id,
			run_at: '2026-12-15T08:30:00.000Z',
			content: [{ type: 'text', text }],
			attachment_ids: [],
			state,
			input_id: null,
			attempts: state === 'failed' ? 1 : 0
		}
	});
	booted.hub.flush();
	return jobId;
}

interface Measure {
	dockH: number | null;
	lowerH: number;
	lowerTop: number;
	feedBottom: number | null;
	composerTop: number | null;
	ctx: { w: number; h: number } | null;
	overflowX: number;
	viewportH: number;
}

async function measure(page: Page): Promise<Measure> {
	return page.evaluate(() => {
		const rect = (sel: string) => {
			const el = document.querySelector(sel);
			if (!el) return null;
			const b = el.getBoundingClientRect();
			return { x: b.x, y: b.y, w: b.width, h: b.height, bottom: b.bottom };
		};
		const dock = rect('[data-role="mobile-chat-dock"]');
		const composer = rect('[data-composer]');
		const feed = rect('.feed-wrap') ?? rect('.feed');
		const ctx = rect('.ctx');
		const top = dock ? dock.y : composer?.y ?? document.documentElement.clientHeight;
		return {
			dockH: dock?.h ?? null,
			lowerH: document.documentElement.clientHeight - top,
			lowerTop: top,
			feedBottom: feed?.bottom ?? null,
			composerTop: composer?.y ?? null,
			ctx: ctx ? { w: ctx.w, h: ctx.h } : null,
			overflowX: document.documentElement.scrollWidth - document.documentElement.clientWidth,
			viewportH: document.documentElement.clientHeight
		};
	});
}

const phoneOnly = (testInfo: { project: { name: string } }) => testInfo.project.name === 'phone';

test('нижний ряд не растёт с очередью: 0, 1, 3 и 20 сообщений, одна высота', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	const booted = await boot(page, { width: 384, height: 800 }, {
		queued: [],
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});

	const todo = page.locator('[data-dock="todo"]');
	const plan = page.locator('[data-dock="plan"]');
	await expect(todo).toContainText('Задачи');
	await expect(todo).toContainText('1/3');
	await expect(plan).toContainText('План');
	await expect(plan).toContainText('168/206');
	await expect(plan).toHaveAttribute('data-tone', 'warning');
	await expect(plan).toHaveAttribute('aria-label', /заблокирована/);
	await expect(page.locator('[data-dock="queue"]')).toHaveCount(0);

	const ctx = page.getByRole('button', { name: /^Контекст: ост\. 68%/ });
	await expect(ctx).toBeVisible();
	const ctxBox = await ctx.boundingBox();
	expect(ctxBox, 'кнопка контекста в покое').not.toBeNull();
	expect(ctxBox!.width).toBeGreaterThanOrEqual(44);
	expect(ctxBox!.height).toBeGreaterThanOrEqual(44);

	const at0 = await measure(page);
	expect(at0.overflowX).toBeLessThanOrEqual(1);
	expect(at0.lowerH).toBeGreaterThanOrEqual(104);
	expect(at0.lowerH).toBeLessThanOrEqual(124);

	arrive(booted, LONG_QUEUED[0]!, 100);
	await expect(page.locator('[data-dock="queue"]')).toContainText('1');
	const at1 = await measure(page);
	expect(Math.abs(at1.lowerH - at0.lowerH)).toBeLessThanOrEqual(1);

	arrive(booted, LONG_QUEUED[1]!, 101);
	arrive(booted, LONG_QUEUED[2]!, 102);
	await expect(page.locator('[data-dock="queue"]')).toContainText('3');
	const at3 = await measure(page);
	expect(Math.abs(at3.lowerH - at0.lowerH)).toBeLessThanOrEqual(1);
	// Итоговый снимок покоя: задачи 1/3, план 168/206 и ровно три сообщения в очереди.
	await shot(page, 'rest-384.png');
	// Лист очереди с верха: три настоящих сообщения, без прокрученного хвоста списка из двадцати.
	await page.locator('[data-dock="queue"]').click();
	const topSheet = page.getByRole('dialog', { name: 'Очередь сообщений' });
	await expect(topSheet).toBeVisible();
	await expect(topSheet.getByText(LONG_QUEUED[2]!)).toBeVisible();
	await shot(page, 'queue-sheet-384.png');
	await topSheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(topSheet).toBeHidden();

	for (let i = 0; i < 17; i++) {
		arrive(booted, `Уточнение к сводке номер ${i + 4}: сверь заказы по статусам и пришли короткий итог одной строкой`, 103 + i);
	}
	await expect(page.locator('[data-dock="queue"]')).toContainText('20');
	const at20 = await measure(page);
	expect(Math.abs(at20.lowerH - at0.lowerH)).toBeLessThanOrEqual(1);
	expect(at20.overflowX).toBeLessThanOrEqual(1);
	// Лента заканчивается не ниже верхней кромки нижнего блока: перекрытия нет.
	if (at20.feedBottom !== null) expect(at20.feedBottom).toBeLessThanOrEqual(at20.lowerTop + 1);

	await testInfo.attach('metrics', {
		body: JSON.stringify({ at0, at1, at3, at20 }, null, 1),
		contentType: 'application/json'
	});
	const sheet = page.getByRole('dialog', { name: 'Очередь сообщений' });
	await page.locator('[data-dock="queue"]').click();
	await expect(sheet).toBeVisible();
	await expect(sheet.getByText(LONG_QUEUED[0]!)).toBeVisible();
	const last = sheet.getByText(/Уточнение к сводке номер 20/);
	await last.scrollIntoViewIfNeeded();
	await expect(last).toBeVisible();
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();
});

test('кнопка контекста не уже 44 px при масштабе 125% и остатках 0%, 68%, 100%', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	// 360 CSS px при масштабе 125% — окно 288 CSS px: ячейка 55 px, кнопка обязана быть не уже 44 px.
	const booted = await boot(page, { width: 288, height: 640 }, {
		queued: LONG_QUEUED.slice(0, 1),
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	const ctx = page.getByRole('button', { name: /^Контекст:/ });
	await expect(ctx).toBeVisible();

	for (const [tokens, label] of [
		[200_000, '0%'],
		[0, '100%'],
		[64_000, '68%']
	] as const) {
		booted.api.pushContext(booted.id, tokens, 200_000);
		booted.hub.flush();
		await expect(ctx).toHaveAttribute('aria-label', new RegExp(label.replace('%', '\\%')));
		const box = await ctx.boundingBox();
		expect(box, `остаток ${label} при окне 288`).not.toBeNull();
		expect(box!.width, `остаток ${label} при окне 288`).toBeGreaterThanOrEqual(44);
		expect(box!.height).toBeGreaterThanOrEqual(44);
		const m = await measure(page);
		expect(m.overflowX).toBeLessThanOrEqual(1);
	}
	await shot(page, 'zoom125-288.png');

	// Раскрытие и закрытие деталей контекста на узком окне.
	await ctx.click();
	const details = page.locator('[data-details]');
	await expect(details).toBeVisible();
	await expect(details).toContainText('из');
	await ctx.click();
	await expect(details).toBeHidden();

	// Узкий ряд: слова убраны целиком (не обрезаны посреди буквы), счётчики на месте,
	// приглашение покоя кончается многоточием, а не срезано браузером.
	await expect(page.locator('[data-dock="todo"] .word')).toBeHidden();
	await expect(page.locator('[data-dock="todo"]')).toContainText('1/3');
	await expect(page.locator('[data-dock="plan"]')).toContainText('168/206');
	await expect(page.locator('[data-dock="queue"]')).toContainText('1');
	const placeholder = await page.getByRole('textbox', { name: 'Сообщение' }).getAttribute('placeholder');
	expect(placeholder).toMatch(/…$/);
	expect(placeholder).not.toBe('В очередь…');
});

test('нет контекста и нет разделов — нет ни кнопки, ни пустого ряда', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	await boot(page, { width: 384, height: 800 }, { queued: [], todo: false, plan: false, context: null });
	await expect(page.locator('.ctx')).toHaveCount(0);
	await expect(page.locator('[data-role="mobile-chat-dock"]')).toHaveCount(0);
	const m = await measure(page);
	expect(m.dockH).toBeNull();
	expect(m.ctx).toBeNull();
	expect(m.lowerH).toBeLessThan(90);
});

test('касание поля раскрывает ввод один раз: фокус, заготовки, вложение, позднее без отправки', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'нужен сенсорный телефонный проект');
	await boot(page, { width: 384, height: 800 }, {
		queued: LONG_QUEUED,
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 },
		snippet: {
			title: 'Сверка оплат',
			body: 'Сверь оплаты за неделю с выгрузкой и покажи расхождения одной таблицей.'
		}
	});

	const composer = page.locator('[data-composer]');
	const field = page.getByRole('textbox', { name: 'Сообщение' });
	await expect(composer).toHaveAttribute('data-compact-phone', '');
	// В покое доступны скрепка, микрофон, остаток контекста и отправка; заготовок нет.
	await expect(page.getByRole('button', { name: 'Прикрепить файл' })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Диктовка' })).toBeVisible();
	await expect(page.getByRole('button', { name: /^Контекст:/ })).toBeVisible();
	await expect(page.getByRole('button', { name: /В очередь|Отправить/ })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Заготовки' })).toBeHidden();

	// Одно реальное касание: фокус в том же textarea, ввод раскрыт, сообщения не отправлено.
	await field.tap();
	await expect(field).toBeFocused();
	await expect(composer).not.toHaveAttribute('data-compact-phone', /.*/);
	await field.pressSequentially('Проверь заказы без оплаты');
	await expect(field).toHaveValue('Проверь заказы без оплаты');
	await expect(page.locator('[data-dock="queue"]')).toContainText('3');
	await shot(page, 'focused-384.png');

	// Уход в лист задач не теряет набранный текст и не отправляет его.
	await page.locator('[data-dock="todo"]').tap();
	const todoSheet = page.getByRole('dialog', { name: 'Задачи' });
	await expect(todoSheet).toBeVisible();
	await expect(todoSheet.getByText('Проверить график оплат')).toBeVisible();
	await todoSheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(todoSheet).toBeHidden();
	await expect(field).toHaveValue('Проверь заказы без оплаты');

	// План открывается своим листом из той же полосы ряда.
	await page.locator('[data-dock="plan"]').tap();
	await expect(page.locator('[data-role="plan-tab"]')).toBeVisible({ timeout: 15_000 });
	await page.keyboard.press('Escape');
	await expect(page.locator('[data-role="plan-tab"]')).toBeHidden();

	// Заготовки доступны без набора: поле раскрыто фокусом, текст заготовки встаёт в поле.
	await field.tap();
	await page.getByRole('button', { name: 'Заготовки' }).click();
	const snippets = page.getByRole('dialog', { name: 'Заготовки' });
	await expect(snippets).toBeVisible();
	await snippets.getByRole('button', { name: 'Сверка оплат' }).click();
	await expect(field).toBeFocused();
	await expect(field).toHaveValue(/Сверь оплаты за неделю/);

	// Вложение раскрывает поле и показывает лоток; убрать возвращают покой только после очистки текста.
	await page.setInputFiles('input[type=file]', {
		name: 'заметка.txt',
		mimeType: 'text/plain',
		buffer: Buffer.from('Сверка оплат за неделю')
	});
	await expect(page.locator('.tray')).toContainText('заметка.txt');
	await page.locator('.tray').getByRole('button', { name: 'Убрать' }).click();
	await expect(page.locator('.tray')).toBeHidden();

	// Удержание отправки открывает «Отправить позже», но не ставит сообщение в очередь:
	// настоящее нажатие мышью с удержанием, а не синтетическое событие.
	const sendButton = page.getByRole('button', { name: /В очередь|Отправить/ });
	const sendBox = await sendButton.boundingBox();
	expect(sendBox).not.toBeNull();
	await page.mouse.move(sendBox!.x + sendBox!.width / 2, sendBox!.y + sendBox!.height / 2);
	await page.mouse.down();
	const later = page.getByRole('dialog', { name: 'Отправить позже' });
	await expect(later).toBeVisible({ timeout: 15_000 });
	await page.mouse.up();
	await expect(page.locator('[data-dock="queue"]')).toContainText('3');
	await later.getByRole('button', { name: 'Закрыть' }).click();
	await expect(later).toBeHidden();
	await expect(page.locator('[data-dock="queue"]')).toContainText('3');

	// Клавиатура (уменьшенная высота) не прячет поле и отправку.
	await resizeViewport(page, { width: 384, height: 500 });
	const sendBoxSmall = await page.getByRole('button', { name: /В очередь|Отправить/ }).boundingBox();
	const fieldBox = await field.boundingBox();
	expect(sendBoxSmall?.y ?? 9999).toBeLessThan(500);
	expect(fieldBox?.y ?? 9999).toBeLessThan(500);
	await resizeViewport(page, { width: 384, height: 800 });
});

test('отправка в очередь одна и вливание видно при живом ходе', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	const booted = await boot(page, { width: 384, height: 800 }, {
		queued: LONG_QUEUED.slice(0, 1),
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	// Вливание: перехваченный запрос называет ровно то сообщение, чью кнопку нажали.
	const steeredIds: string[] = [];
	await page.route(/\/api\/v1\/conversations\/[^/]+\/inputs\/[^/]+\/send-now$/, async (route) => {
		if (route.request().method() !== 'POST') return route.fallback();
		steeredIds.push(new URL(route.request().url()).pathname.split('/').at(-2) ?? '');
		await route.fulfill({ headers: { 'content-type': 'application/json' }, json: 'requested' });
	});
	const field = page.getByRole('textbox', { name: 'Сообщение' });
	await field.tap();
	await field.fill('Покажи заказы без оплаты за сегодня одной строкой');
	await expect(page.getByRole('button', { name: 'Влить в ход' })).toBeVisible();
	await page.getByRole('button', { name: 'В очередь', exact: true }).click();
	await expect(field).toHaveValue('');
	await expect(page.locator('[data-dock="queue"]')).toContainText('2', { timeout: 15_000 });

	// Одно касание по ряду сразу после отправки (поле пусто и в фокусе) открывает лист:
	// нажатие по ряду держит поле развёрнутым до отпускания, ряд не уезжает из-под пальца.
	await page.locator('[data-dock="queue"]').tap();
	const sheet = page.getByRole('dialog', { name: 'Очередь сообщений' });
	await expect(sheet).toBeVisible();
	await expect(sheet.getByText('Покажи заказы без оплаты за сегодня одной строкой')).toBeVisible();

	const original = (booted.api.histories.get(booted.id) ?? []).find(
		(item) => item.kind === 'input' && item.content.some((block) => block.type === 'text' && block.text === LONG_QUEUED[0])
	);
	expect(original?.kind).toBe('input');
	const row = sheet.locator('.item').filter({ hasText: LONG_QUEUED[0]! }).first();
	await row.getByRole('button', { name: new RegExp(`Влить.*${LONG_QUEUED[0]!.slice(0, 20)}`) }).click();
	await expect.poll(() => steeredIds).toEqual([original!.id]);
	await expect(sheet.getByText('Вливается в идущий ход')).toBeVisible();

	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();
});

test('касание каждой зоны ряда при пустом поле в фокусе открывает лист с первого касания', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'нужен сенсорный телефонный проект');
	// Регрессия совмещения: потеря фокуса по касанию не складывала поле под пальцем,
	// и клик доставался экрану. Нажатие по ряду держит размер поля до отпускания.
	await boot(page, { width: 384, height: 800 }, {
		queued: LONG_QUEUED,
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	const field = page.getByRole('textbox', { name: 'Сообщение' });
	const composer = page.locator('[data-composer]');

	await field.tap();
	await expect(field).toBeFocused();
	await page.locator('[data-dock="queue"]').tap();
	const queueSheet = page.getByRole('dialog', { name: 'Очередь сообщений' });
	await expect(queueSheet).toBeVisible();
	await queueSheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(queueSheet).toBeHidden();
	// После отпускания удержание снято: пустое поле вернулось в покой.
	await expect(composer).toHaveAttribute('data-compact-phone', '');

	await field.tap();
	await expect(field).toBeFocused();
	await page.locator('[data-dock="todo"]').tap();
	const todoSheet = page.getByRole('dialog', { name: 'Задачи' });
	await expect(todoSheet).toBeVisible();
	await todoSheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(todoSheet).toBeHidden();
	await expect(composer).toHaveAttribute('data-compact-phone', '');

	await field.tap();
	await expect(field).toBeFocused();
	await page.locator('[data-dock="plan"]').tap();
	await expect(page.locator('[data-role="plan-tab"]')).toBeVisible({ timeout: 15_000 });
	await page.keyboard.press('Escape');
	await expect(page.locator('[data-role="plan-tab"]')).toBeHidden();
});

test('очередь: правка переживает закрытие, отмена меняет счётчик, отложенная правка уходит назад по Back', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'нужен телефонный проект с историей браузера');
	const booted = await boot(page, { width: 412, height: 850 }, {
		queued: LONG_QUEUED,
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	// Сохранение правки: фейковый хаб не умеет PATCH ввода, поэтому маршрут пишет текст
	// в историю и повторяет input_queued с тем же ключом — как настоящий хаб после правки.
	await page.route(/\/api\/v1\/conversations\/[^/]+\/inputs\/[^/]+$/, async (route) => {
		if (route.request().method() !== 'PATCH') return route.fallback();
		const parts = new URL(route.request().url()).pathname.split('/');
		const inputId = parts.at(-1) ?? '';
		const body = route.request().postDataJSON() as { text?: string };
		const items = booted.api.histories.get(booted.id) ?? [];
		const found = items.find((item) => item.kind === 'input' && item.id === inputId);
		if (found?.kind === 'input' && typeof body.text === 'string') {
			found.content = [{ type: 'text', text: body.text }];
			booted.hub.append(`conversation:${booted.id}`, {
				kind: 'input_queued',
				conversation_id: booted.id,
				payload: {
					input_id: inputId,
					input_seq: found.created_seq,
					idempotency_key: found.idempotency_key,
					state: 'queued',
					content: found.content
				}
			});
			booted.hub.flush();
		}
		await route.fulfill({ headers: { 'content-type': 'application/json' }, json: { ok: true } });
	});

	const queueSeg = page.locator('[data-dock="queue"]');
	await expect(queueSeg).toContainText('3');

	// Правка первого сообщения: набор переживает закрытие и повторное открытие листа, затем сохраняется.
	await queueSeg.click();
	const sheet = page.getByRole('dialog', { name: 'Очередь сообщений' });
	await expect(sheet).toBeVisible();
	const firstRow = sheet.locator('.item').filter({ hasText: 'Добавь в сводку' }).first();
	await firstRow.getByRole('button', { name: /^Действия с сообщением/ }).click();
	await sheet.getByRole('menuitem', { name: 'Изменить' }).click();
	const editor = sheet.getByRole('textbox', { name: 'Текст сообщения' });
	await expect(editor).toBeVisible();
	await editor.fill('Добавь в сводку сравнение с прошлой неделей одной таблицей');
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();
	await queueSeg.click();
	await expect(sheet).toBeVisible();
	await expect(sheet.getByRole('textbox', { name: 'Текст сообщения' })).toHaveValue('Добавь в сводку сравнение с прошлой неделей одной таблицей');
	await sheet.getByRole('button', { name: 'Сохранить' }).click();
	await expect(sheet.getByText('Добавь в сводку сравнение с прошлой неделей одной таблицей')).toBeVisible();
	await expect(queueSeg).toContainText('3');

	// Отмена второго сообщения снимает его со счётчика и из списка.
	const secondRow = sheet.locator('.item').filter({ hasText: 'Проверь, что даты' }).first();
	await secondRow.getByRole('button', { name: /^Действия с сообщением/ }).click();
	await sheet.getByRole('menuitem', { name: 'Отменить' }).click();
	await expect(queueSeg).toContainText('2');
	await sheet.getByRole('button', { name: 'Закрыть' }).click();
	await expect(sheet).toBeHidden();

	// Отложенная отправка: правка вложенным листом; Back закрывает сначала её, потом очередь, чат остаётся выбранным.
	arriveScheduled(booted, 'Пришли сводку утром владельцу одной строкой', 'pending');
	await expect(queueSeg).toContainText('3');
	await queueSeg.click();
	await expect(sheet).toBeVisible();
	const scheduledRow = sheet.locator('.item').filter({ hasText: 'Пришли сводку утром' }).first();
	await scheduledRow.getByRole('button', { name: /^Действия с сообщением/ }).click();
	await sheet.getByRole('menuitem', { name: 'Изменить' }).click();
	const scheduledEdit = page.getByRole('dialog', { name: 'Изменить отправку' });
	await expect(scheduledEdit).toBeVisible();
	await scheduledEdit.getByRole('textbox', { name: 'Текст отложенного сообщения' }).fill('Пришли сводку утром владельцу двумя строками');
	await page.goBack();
	await expect(scheduledEdit).toBeHidden();
	await expect(sheet).toBeVisible();
	await page.goBack();
	await expect(sheet).toBeHidden();
	await expect(page.locator('[data-ready]')).toBeVisible();
	await expect(page.getByRole('textbox', { name: 'Сообщение' })).toBeVisible();
	expect(page.url()).toContain(`/c/${booted.id}`);

	// Неушедшая отложенная: видна снаружи предупреждением, возврат ставит текст в поле.
	arriveScheduled(booted, 'Неушедшая утренняя сводка', 'failed');
	await expect(queueSeg).toContainText('4');
	await expect(queueSeg).toHaveAttribute('data-problem', 'true');
	await queueSeg.click();
	await expect(sheet).toBeVisible();
	await expect(sheet.getByText('Не отправлено')).toBeVisible();
	await sheet.getByRole('button', { name: 'Вернуть в черновик' }).click();
	await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveValue('Неушедшая утренняя сводка');
});

test('карточка разрешения видна при свёрнутой очереди и не прячется под счётчик', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	const booted = await boot(page, { width: 384, height: 800 }, {
		queued: LONG_QUEUED,
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	booted.hub.append(`conversation:${booted.id}`, {
		kind: 'request_opened',
		conversation_id: booted.id,
		payload: {
			request_id: booted.api.id(),
			kind: 'permission',
			payload: { tool_name: 'Bash', description: 'Применить миграцию оплат', command: 'sqlx migrate run' }
		}
	});
	booted.hub.flush();
	await expect(page.locator('.permission-card')).toBeVisible();
	await expect(page.locator('[data-dock="queue"]')).toContainText('3');
	await expect(page.getByRole('dialog', { name: 'Очередь сообщений' })).toBeHidden();
});

test('размеры окна 360/390/412 в тёмной и светлой темах: высота и перенос не ломают ряд', async ({ page }, testInfo) => {
	test.skip(!phoneOnly(testInfo), 'телефонная раскладка только в телефонном проекте');
	await boot(page, { width: 360, height: 780 }, {
		queued: LONG_QUEUED,
		todo: true,
		plan: true,
		context: { tokens: 64_000, window: 200_000 }
	});
	for (const viewport of [
		{ width: 360, height: 780 },
		{ width: 390, height: 844 },
		{ width: 412, height: 850 }
	]) {
		await resizeViewport(page, viewport);
		await expect(page.locator('[data-dock="queue"]')).toContainText('3');
		const m = await measure(page);
		expect(m.overflowX).toBeLessThanOrEqual(1);
		expect(m.lowerH).toBeGreaterThanOrEqual(104);
		expect(m.lowerH).toBeLessThanOrEqual(124);
		if (m.feedBottom !== null) expect(m.feedBottom).toBeLessThanOrEqual(m.lowerTop + 1);
	}
	// Обычный масштаб на 360: подписи зон читаются; корневой шрифт 125% на 360/390/412:
	// цели касания не уже 44 px, счётчики целы, горизонтального переполнения нет.
	await resizeViewport(page, { width: 360, height: 780 });
	await expect(page.locator('[data-dock="todo"] .word')).toBeVisible();
	await expect(page.locator('[data-dock="plan"] .word')).toBeVisible();
	for (const width of [360, 390, 412]) {
		await resizeViewport(page, { width, height: 800 });
		await page.evaluate(() => {
			document.documentElement.style.fontSize = '20px';
		});
		const ctxBox = await page.getByRole('button', { name: /^Контекст:/ }).boundingBox();
		expect(ctxBox, `контекст при корневом 125% и ширине ${width}`).not.toBeNull();
		expect(ctxBox!.width).toBeGreaterThanOrEqual(44);
		expect(ctxBox!.height).toBeGreaterThanOrEqual(44);
		await expect(page.locator('[data-dock="plan"]')).toContainText('168/206');
		await expect(page.locator('[data-dock="todo"]')).toContainText('1/3');
		const m = await measure(page);
		expect(m.overflowX).toBeLessThanOrEqual(1);
		if (width === 360) await shot(page, 'root125-360.png');
		await page.evaluate(() => {
			document.documentElement.style.fontSize = '';
		});
	}

	// Светлая тема тем же путём, что на телефоне владельца.
	await page.locator('.chat-header').getByRole('button', { name: 'Меню сессии' }).click();
	await page.getByRole('menuitem', { name: /Светлая тема|Тёмная тема/ }).click();
	await expect(page.locator('html')).toHaveAttribute('data-theme', /light|dark/);
	const light = await measure(page);
	expect(light.overflowX).toBeLessThanOrEqual(1);
	expect(light.lowerH).toBeLessThanOrEqual(124);
});

test('стол: ряд телефона не появляется, поле развёрнуто, диктовка и контекст на месте', async ({ page }, testInfo) => {
	test.skip(testInfo.project.name !== 'desktop', 'проверка только в настольном проекте');
	await boot(page, { width: 1280, height: 800 }, {
		queued: LONG_QUEUED.slice(0, 1),
		todo: true,
		plan: false,
		context: { tokens: 64_000, window: 200_000 }
	});
	await expect(page.locator('[data-role="mobile-chat-dock"]')).toHaveCount(0);
	await expect(page.locator('[data-composer]')).not.toHaveAttribute('data-compact-phone', /.*/);
	await expect(page.getByRole('button', { name: 'Заготовки' })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Диктовка' })).toBeVisible();
	const ctx = page.getByRole('button', { name: /^Контекст:/ });
	await expect(ctx).toBeVisible();
	const box = await ctx.boundingBox();
	expect(box!.width).toBeGreaterThanOrEqual(44);
	expect(box!.height).toBeGreaterThanOrEqual(44);
	await shot(page, 'desktop-1280.png');
});
