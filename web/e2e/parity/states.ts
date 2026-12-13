import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import type { Page } from '@playwright/test';
import type { HistoryBlock } from '../../src/lib/stores/chat.svelte';
import { FakeHub, FakeHubApi, leaseEntry, seedCloud, seedLease, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedMockup04, seedMockup05, seedMockup06, seedMockup08, seedMockup11, seedMockupChat } from '../../testing/fixtures/mockup-chat';
import { seedMockupSessions } from '../../testing/fixtures/mockup-sessions';
import { expect as baseExpect, openNewSessionForm } from '../ui/fixtures';
import { bootSecondary } from '../ui/secondary-fixture';
import { seedConversation, seedMachineWatch } from '../../testing/fake-hub/seed';
import { seedFeedCards } from '../../testing/fixtures/feed-cards';
import { seedPlanCards } from '../../testing/fixtures/plan-cards';
import { seedTaigaCards } from '../../testing/fixtures/taiga-cards';
import { seedToolCards } from '../../testing/fixtures/tool-cards';
import { DEEPSEEK, seedQueue, seedRoutedSpawn, seedRoutingCatalog, seedRoutingWhitelist } from '../../testing/fixtures/routing';
import { openChat, settled, thumb, viewer } from '../ui/image-viewer-fixture';
import { seedPlan } from '../../testing/fixtures/plan';
import { seedSearch } from '../../testing/fixtures/search';
import { seedBookmarks } from '../../testing/fixtures/bookmarks';
import { seedSystemBubbles } from '../../testing/fixtures/system-bubbles';
import { seedSchedule, seedScheduleRun } from '../../testing/fixtures/schedules';

export type Theme = 'dark' | 'light';

export interface Screen {
  /** Имя экрана; для первых одиннадцати совпадает с именем PNG утверждённого макета. */
  name: string;
  mockup: boolean;
  viewport: { width: number; height: number };
  theme: Theme;
  /** Маршрут и состояние, которые пользователь видит на экране. */
  boot(page: Page): Promise<void>;
}

const OWNER = '00000000-0000-4000-8000-0000000000d1';
// Экран под полной нагрузкой гейта открывается дольше пяти секунд по умолчанию: докс и таблица
// разбираются в браузере, а очередь запусков рисуется после щелчка. Ожидание готовности идёт
// с запасом вдвое больше, чем у `[data-ready]` ниже, а не с пятисекундным сроком проверки.
const expect = baseExpect.configure({ timeout: 30_000 });
const PHONE = { width: 412, height: 892 };
const DESKTOP = { width: 1440, height: 900 };

const WORKSTATION = {
  id: 'workstation',
  name: 'workstation',
  harnesses: [
    {
      id: 'claude',
      title: 'Claude Code',
      provider: 'claude',
      models: [
        { id: 'opus-5.5', title: 'opus-5.5', efforts: ['low', 'medium', 'high'] },
        { id: 'sonnet-5', title: 'sonnet-5', efforts: ['low', 'medium'] },
        { id: 'haiku', title: 'haiku', efforts: ['low'] }
      ],
      permission_modes: ['owner', 'ask', 'bypass', 'read_only']
    }
  ]
};

function fresh() {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, WORKSTATION);
  return { hub, api };
}

async function chat(page: Page, seeder: (api: FakeHubApi) => string, afterOpen?: (page: Page, hub: FakeHub, api: FakeHubApi, id: string) => Promise<void>): Promise<void> {
  const { hub, api } = fresh();
  const id = seeder(api);
  const detail = api.details.get(id);
  if (detail && !detail.harness) {
    detail.harness = { id: 'claude', title: 'Claude Code', provider: 'claude' };
    detail.machine = { id: 'workstation', name: 'workstation' };
    detail.model = 'opus-5.5';
  }
  if (detail) {
    detail.effort = detail.effort || 'medium';
    detail.permission_mode = detail.permission_mode || 'owner';
  }
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  await afterOpen?.(page, hub, api, id);
}

async function menuItem(page: Page, item: string): Promise<void> {
  await page.getByRole('button', { name: 'Меню сессии' }).click();
  await page.getByRole('menuitem', { name: item }).click();
}

function openRequest(hub: FakeHub, api: FakeHubApi, id: string, kind: string, payload: unknown): void {
  hub.append(`conversation:${id}`, { kind: 'request_opened', conversation_id: id, payload: { request_id: api.id(), kind, payload } });
  hub.flush();
}

async function sessions(page: Page, route: string, ready: string): Promise<void> {
  const { hub, api } = fresh();
  seedMockupSessions(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(route);
  await expect(page.locator(ready)).toBeVisible({ timeout: 15_000 });
}

/** Экран расписания: список, редактор с предпросмотром или история с разными исходами. */
async function schedulesScreen(page: Page, state: 'list' | 'editor' | 'history', viewport = PHONE): Promise<void> {
  const { api, ids } = await bootSecondary(page, '/settings?c=schedules');
  const target = { kind: 'new_session' as const, machine_id: ids.machine, workdir: '/srv/canterlot', route: { task_type: 'review' } };
  const schedule = seedSchedule(api, { target });
  seedScheduleRun(api, schedule.id, { state: 'skipped_precheck', detail: { precheck_exit_code: 3, precheck_tail: 'нет изменений с прошлого раза' }, delay_ms: null });
  seedScheduleRun(api, schedule.id, { state: 'failed', detail: { reason: 'машина не ответила' }, session_id: ids.pinned, delay_ms: 5200 });
  seedScheduleRun(api, schedule.id, { state: 'started', detail: {}, session_id: ids.pinned, delay_ms: 1200 });
  await page.setViewportSize(viewport);
  await page.reload();
  await expect(page.locator('[data-schedules-list] [data-schedule-row]').first()).toBeVisible({ timeout: 15_000 });
  if (state !== 'list') {
    await page.locator('[data-schedules-list]').getByRole('link', { name: 'Открыть' }).first().click();
    await expect(page.locator('[data-schedule-detail]')).toBeVisible();
    if (state === 'editor') {
      await page.locator('[data-schedule-detail]').getByRole('button', { name: 'Изменить' }).click();
      await expect(page.locator('[data-schedule-editor]')).toBeVisible();
      await page.locator('[data-schedule-editor] [data-role="schedule-preview"]').getByRole('button', { name: 'Показать' }).click();
      await expect(page.locator('[data-schedule-editor] [data-role="schedule-preview"] li').first()).toBeVisible();
    } else {
      await expect(page.locator('[data-schedule-history] [data-run-row]').first()).toBeVisible();
    }
  }
}

/** Экран машин с облачным разделом: живое окно и история, пусто, или облако не настроено. */
async function cloudMachines(page: Page, state: 'live' | 'empty' | 'off'): Promise<void> {
  await bootSecondary(page, '/machines', (api) => {
    seedCloud(api, {
      configured: state !== 'off',
      live: state === 'live' ? {} : false,
      ended: state === 'off' ? 0 : 3,
      card: false
    });
  });
  await expect(page.locator('[data-cloud-section]')).toBeVisible({ timeout: 15_000 });
  if (state === 'live') await expect(page.locator('[data-cloud-window-card]')).toBeVisible();
  if (state === 'empty') await expect(page.locator('[data-cloud-launch] summary')).toBeVisible();
  if (state === 'off') await expect(page.locator('[data-cloud-off]')).toBeVisible();
}

/** Настройки облака: бюджет с профилями или он же с блоком провайдера. */
async function cloudBudget(page: Page, state: 'plain' | 'block'): Promise<void> {
  await bootSecondary(page, '/settings?c=cloud', (api) => {
    seedCloud(api, {
      live: false,
      card: false,
      block: state === 'block' ? 'billing_blocked' : null,
      budget: { monthly_budget_kopecks: 300_000, spent_kopecks: 240_000, auto_mode: true }
    });
  });
  await expect(page.locator('[data-cloud-settings]')).toBeVisible({ timeout: 15_000 });
  if (state === 'block') await expect(page.locator('[data-cloud-block]')).toBeVisible();
}

/** Карточка запуска облачного окна в чате служебного разговора. */
async function cloudCard(page: Page, over: boolean): Promise<void> {
  const { hub, api } = fresh();
  const seeded = seedCloud(api, {
    live: false,
    ended: 0,
    card: { over_budget: over, remaining_kopecks: over ? 4_000 : 200_000 }
  });
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seeded.conversation}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-cloud-window]')).toBeVisible();
}

/** Баннер оболочки над чатом: открытая карточка ждёт решения. */
async function cloudBanner(page: Page): Promise<void> {
  const { hub, api } = fresh();
  const id = seedMockupChat(api);
  seedCloud(api, { live: false, ended: 0, card: {} });
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-banner="cloud"]')).toBeVisible();
}


async function routingEditor(page: Page, viewport = PHONE): Promise<{ api: FakeHubApi }> {
  const { hub, api } = fresh();
  seedRoutingCatalog(api);
  seedRoutingWhitelist(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.setViewportSize(viewport);
  await page.goto('/settings/routing');
  await expect(page.locator('[data-routing-editor][data-secondary-ready]')).toBeVisible({ timeout: 15_000 });
  return { api };
}

/** Оркестратор с лентой запусков, очередью и делегатом, выбранным маршрутом. */
async function orchestrator(page: Page, afterOpen?: (page: Page, hub: FakeHub, api: FakeHubApi, id: string, child: string) => Promise<void>, open?: 'child'): Promise<void> {
  const { hub, api } = fresh();
  seedRoutingCatalog(api);
  const id = seedConversation(api, { title: 'Оркестратор', harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' } });
  const child = seedRoutedSpawn(api, id);
  seedQueue(api, id);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${open === 'child' ? child : id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await afterOpen?.(page, hub, api, id, child);
}

/** Оркестратор с планом во всех состояниях: вкладка «План» открыта полосой, задача на проверке раскрыта. */
async function planTab(page: Page): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedPlan(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seed.orchestrator}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  // На телефоне полосу плана заменяет зона «План» в нижнем ряде (#232).
  await page.locator('[data-role="plan-strip"] button, [data-dock="plan"]').first().click();
  const task = page.locator('[data-role="plan-tab"] [data-plan-task="2"]');
  await task.getByRole('button', { name: /#2/ }).click();
  await expect(task.locator('[data-role="plan-report"]')).toBeVisible();
}

/** Список планов из меню «Ещё» и план оркестратора отдельным экраном. */
async function planScreen(page: Page, path: 'list' | 'plan'): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedPlan(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(path === 'list' ? '/plan' : `/plan/${seed.orchestrator}`);
  await expect(page.locator('[data-secondary-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator(path === 'list' ? '[data-plan-orchestrator]' : '[data-plan-task]').first()).toBeVisible();
}

/** Поиск по истории с совпадениями: экран телефона из списка или панель стола из меню сессии. */
async function historySearch(page: Page, scoped = false): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedSearch(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seed.migration}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await menuItem(page, 'Искать в этой сессии');
  if (!scoped) await page.getByRole('button', { name: 'Искать во всех сессиях' }).click();
  await page.getByRole('searchbox', { name: 'Поиск по сообщениям' }).fill('индекс');
  await expect(page.locator('[data-search-hit]').first()).toBeVisible();
}

/** Общее избранное: строки журнала, архивная сессия и курсор на вторую страницу. */
async function allBookmarks(page: Page): Promise<void> {
  const { hub, api } = fresh();
  seedBookmarks(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto('/bookmarks');
  await expect(page.locator('[data-bookmarks-screen][data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-bookmark-row]').first()).toBeVisible();
}

/** Лента оркестратора со всеми карточками инструментов: низ ленты или её начало с раскрытыми строками. */
async function feedCards(page: Page, at: 'bottom' | 'top'): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedFeedCards(api);
  await installChatRoutes(page, hub, api, OWNER);
  // Однопиксельная картинка: проверке нужен вид плитки, а не содержимое снимка.
  await page.route(`**/api/v1/attachments/${seed.imageId}/content`, (route) => route.fulfill({ contentType: 'image/png', body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEklEQVR4nGPQmNbz//9/BggFADYPCI8NpaO2AAAAAElFTkSuQmCC', 'base64') }));
  await page.route(`**/api/v1/attachments/${seed.imageId}/preview`, (route) => route.fulfill({ contentType: 'image/png', body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEklEQVR4nGPQmNbz//9/BggFADYPCI8NpaO2AAAAAElFTkSuQmCC', 'base64') }));
  await page.goto(`/c/${seed.id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('.feed-card').first()).toBeVisible();
  if (at === 'top') {
    // Уход вверх — жест владельца: колесо приходит раньше сдвига, иначе лента у низа вернётся к нему.
    await page.locator('.feed').evaluate((node) => { node.dispatchEvent(new WheelEvent('wheel', { deltaY: -100 })); node.scrollTop = 0; });
    await page.locator('[data-role="step-group"] .head').click();
    await page.locator('.feed-card[data-card="todo.write"] .hit').first().click();
    await expect(page.locator('[data-role="card-raw"]').first()).toBeVisible();
  }
}

/** Лента с карточками Taiga: правка, раскрытый комментарий или раскрытый список. */
async function toolCards(page: Page, at: 'bottom' | 'top' | 'diff'): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedToolCards(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seed.id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('.feed-card').first()).toBeVisible();
  if (at === 'bottom') return;
  // Верх ленты — первая команда с раскрытым выводом; «diff» — правка на два файла с разницей.
  const target = at === 'top' ? seed.blocks.shellLong : seed.blocks.patchEnvelope;
  const feed = page.locator('.feed');
  await feed.evaluate((node) => { node.dispatchEvent(new WheelEvent('wheel', { deltaY: -100 })); node.scrollTop = 0; });
  const head = page.locator(`[data-key="block:${target}"] .feed-card .head .hit`);
  for (let step = 0; step < 60 && (await head.count()) === 0; step++) {
    await feed.evaluate((node) => { node.scrollTop += node.clientHeight * 0.6; });
    await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
  }
  await head.scrollIntoViewIfNeeded();
  await head.click();
  if (at === 'top') {
    await expect(page.locator('[data-role="card-fold"] pre').first()).toBeVisible();
  } else {
    await expect(page.locator('[data-role="card-fold"] pre.code .row[data-kind="add"]').first()).toBeVisible();
    await expect(page.locator('[data-role="card-fold"] pre.code [class*="hljs-"]').first()).toBeAttached();
  }
}

async function taigaCards(page: Page, at: 'update' | 'comment' | 'list'): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedTaigaCards(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seed.id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('.feed-card').first()).toBeVisible();
  await page.locator('.feed').evaluate((node) => {
    node.dispatchEvent(new WheelEvent('wheel', { deltaY: -100 }));
    node.scrollTop = 0;
  });
  const selector = `.feed-card[data-card="taiga.${at === 'update' ? 'userstory_update' : at === 'comment' ? 'comment_add' : 'userstory_list'}"]`;
  for (let step = 0; step < 80; step++) {
    const found = page.locator(selector).first();
    if ((await found.count()) > 0) {
      await found.scrollIntoViewIfNeeded();
      break;
    }
    await page.locator('.feed').evaluate((node) => {
      node.scrollTop += node.clientHeight * 0.6;
    });
    await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
  }
  if (at === 'comment') await page.locator(`${selector} [data-role="taiga-comment-toggle"]`).click();
  if (at === 'list') await page.locator(`${selector} [data-role="taiga-more"]`).click();
  await expect(page.locator(selector).first()).toBeVisible();
}

/** Лента оркестратора с вызовами доски плана: низ ленты или её начало с раскрытыми списками. */
async function planCards(page: Page, at: 'bottom' | 'top'): Promise<void> {
  const { hub, api } = fresh();
  const seed = seedPlanCards(api);
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${seed.id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('.feed-card').first()).toBeVisible();
  if (at === 'top') {
    // Уход вверх — жест владельца: колесо приходит раньше сдвига, иначе лента у низа вернётся к нему.
    await page.locator('.feed').evaluate((node) => { node.dispatchEvent(new WheelEvent('wheel', { deltaY: -100 })); node.scrollTop = 0; });
    await page.getByRole('button', { name: /^Все задачи · 5$/ }).first().click();
    await expect(page.locator('[data-role="plan-add-tasks"] [data-plan-task]')).toHaveCount(5);
  }
}

const screen = (name: string, mockup: boolean, viewport: Screen['viewport'], theme: Theme, boot: Screen['boot']): Screen => ({ name, mockup, viewport, theme, boot });

/** Просмотр картинки из присланного файла. Фокус на «Закрыть» держит кнопки на экране, иначе они спрячутся до проверки. */
async function imageViewer(page: Page): Promise<void> {
  await openChat(page, 'shared');
  await thumb(page, 'shared', 0).click();
  await expect(viewer(page).locator('.slide[data-current] .frame[data-ready]')).toBeVisible();
  await settled(page);
  await page.keyboard.press('Tab');
  await expect(viewer(page).getByRole('button', { name: 'Закрыть' })).toBeFocused();
}

const OFFICE_DOCX = 'application/vnd.openxmlformats-officedocument.wordprocessingml.document';
const OFFICE_XLSX = 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet';
const officeFixture = (name: string) => readFileSync(resolve(import.meta.dirname, '../../testing/fixtures/office', name));

/** Просмотрщик Word или Excel из вложения share_file: документ и таблица лежат в одной карточке. */
async function officeViewer(page: Page, kind: 'word' | 'excel'): Promise<void> {
  const { hub, api } = fresh();
  const id = seedConversation(api);
  const blockId = api.id();
  const content = JSON.stringify({ path: '/tmp/office/report.docx', title: 'Документы проверки' });
  api.blocks.set(blockId, { text: content, rev: 1, state: 'final' });
  const share: HistoryBlock = {
    kind: 'block',
    id: blockId,
    block_kind: 'tool_call',
    content,
    content_bytes: content.length,
    content_truncated: false,
    created_seq: '1',
    created_at: '2026-11-07T12:00:00.000Z',
    rev: 1,
    state: 'final',
    agent: 'агент',
    model: 'opus',
    tool_name: 'mcp__canterlot__share_file',
    summary: 'mcp__canterlot__share_file',
    parent_block_id: null,
    input_command_id: null,
    line_count: 0,
    files: [
      { attachment_id: 'parity-docx', name: 'report.docx', mime: OFFICE_DOCX, size: officeFixture('report.docx').length, title: '', note: '', width: null, height: null },
      { attachment_id: 'parity-xlsx', name: 'table.xlsx', mime: OFFICE_XLSX, size: officeFixture('table.xlsx').length, title: '', note: '', width: null, height: null }
    ]
  };
  api.histories.set(id, [share]);
  api.bindConversation(id);
  await installChatRoutes(page, hub, api, OWNER);
  await page.route('**/api/v1/attachments/*/content', async (route) => {
    const attachment = decodeURIComponent(new URL(route.request().url()).pathname.split('/')[4] ?? '');
    if (attachment === 'parity-docx') return route.fulfill({ contentType: OFFICE_DOCX, body: officeFixture('report.docx') });
    if (attachment === 'parity-xlsx') return route.fulfill({ contentType: OFFICE_XLSX, body: officeFixture('table.xlsx') });
    return route.fulfill({ status: 404 });
  });
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  const card = page.locator(`[data-key="block:${blockId}"]`);
  const tile = card.getByRole('button', { name: kind === 'word' ? 'Открыть документ report.docx' : 'Открыть таблицу table.xlsx' });
  await tile.scrollIntoViewIfNeeded();
  await tile.click();
  const dialog = page.getByRole('dialog', { name: kind === 'word' ? 'report.docx' : 'table.xlsx' });
  await expect(dialog).toBeVisible();
  if (kind === 'word') {
    await expect(dialog.locator('.document-text h1')).toBeVisible();
  } else {
    await expect(dialog.getByRole('tabpanel').locator('thead th').first()).toBeVisible();
  }
}

export const SCREENS: Screen[] = [
  screen('01-sessions', true, PHONE, 'dark', (page) => sessions(page, '/sessions', '[data-list-ready]')),
  screen('02-chat', true, PHONE, 'dark', (page) => chat(page, seedMockupChat)),
  screen('03-chat-light', true, PHONE, 'light', (page) => chat(page, seedMockupChat)),
  screen('04-info-sheet', true, PHONE, 'dark', (page) => chat(page, (api) => seedMockup04(api).id, async (opened) => {
    await opened.getByRole('button', { name: 'Сведения о ходе' }).first().click();
    await expect(opened.getByRole('dialog', { name: 'Об ответе' })).toBeVisible();
  })),
  screen('05-subagent-lane', true, PHONE, 'dark', async (page) => {
    const { hub, api } = fresh();
    const { id, rootBlockId } = seedMockup05(api);
    await installChatRoutes(page, hub, api);
    await page.goto(`/c/${id}/lane/${rootBlockId}`);
    await expect(page.locator('.lane-screen[data-ready]')).toBeVisible({ timeout: 15_000 });
  }),
  screen('06-question', true, PHONE, 'dark', (page) => chat(page, seedMockup06)),
  screen('07-new-session', true, PHONE, 'dark', async (page) => {
    await sessions(page, '/sessions', '[data-list-ready]');
    await openNewSessionForm(page, { expanded: true });
  }),
  // Свёрнутая форма: прошлая сессия целиком подставилась, выборы спрятаны за «Изменить».
  screen('07-new-session-collapsed', false, PHONE, 'dark', async (page) => {
    const hub = new FakeHub();
    const api = new FakeHubApi(hub);
    const ids = seedMockupSessions(api);
    seedConversation(api, {
      title: 'Прошлая сессия',
      machine: { id: ids.machine, name: 'workstation' },
      harness: { id: 'claude', title: 'Claude Code', provider: 'claude' },
      workdir: '/srv/canterlot',
      model: 'opus',
      effort: 'medium',
      created_at: '2026-11-10T10:00:00.000Z'
    });
    await installChatRoutes(page, hub, api, OWNER);
    await page.goto('/sessions');
    await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
    await openNewSessionForm(page);
    await expect(page.locator('[data-role="new-session-summary"]')).toBeVisible();
    await expect(page.getByRole('combobox', { name: 'Машина' })).toHaveCount(0);
  }),
  screen('08-quota-paused', true, PHONE, 'dark', (page) => chat(page, seedMockup08)),
  screen('09-machine', true, PHONE, 'dark', async (page) => {
    await bootSecondary(page, '/machines');
    await expect(page.locator('[data-secondary-ready]')).toBeVisible();
  }),
  screen('09-machine-lease-queue', false, PHONE, 'dark', async (page) => {
    await bootSecondary(page, '/machines', (api) => {
      const rows = [...api.list.values()];
      const machine = [...api.machines.values()].find((item) => item.name === 'workstation')!;
      const since = new Date(Date.now() - 12 * 60_000).toISOString();
      seedLease(api, machine.id, [
        leaseEntry({ lease_id: 'h1', conversation_id: rows[0]!.id, since }),
        leaseEntry({ lease_id: 'h2', label: 'check.sh --fast', since })
      ], [leaseEntry({ lease_id: 'w1', kind: 'gate', conversation_id: rows[1]!.id, position: 1 })]);
    });
    await expect(page.locator('[data-lease-queue]')).toBeVisible();
  }),
  screen('10-limits-history', true, PHONE, 'dark', async (page) => {
    await bootSecondary(page, '/limits');
    await expect(page.locator('[data-secondary-ready]')).toBeVisible();
  }),
  // Широкий экран лимитов: карточки, недели и расход стоят рядами, а не колонкой телефона.
  screen('limits-desktop', false, DESKTOP, 'dark', async (page) => {
    await bootSecondary(page, '/limits');
    await expect(page.locator('[data-secondary-ready]')).toBeVisible();
  }),
  ...([['schedules-list', 'list', PHONE, 'dark'], ['schedules-editor', 'editor', PHONE, 'light'], ['schedules-history', 'history', PHONE, 'dark'], ['schedules-list-desktop', 'list', DESKTOP, 'light'], ['schedules-editor-desktop', 'editor', DESKTOP, 'dark'], ['schedules-history-desktop', 'history', DESKTOP, 'light']] as const).map(([name, state, viewport, theme]) =>
    screen(name, false, viewport, theme, (page) => schedulesScreen(page, state, viewport))),
  screen('11-desktop', true, DESKTOP, 'dark', async (page) => {
    const { hub, api } = fresh();
    const { id } = seedMockup11(api);
    await installChatRoutes(page, hub, api);
    await page.goto(`/c/${id}`);
    await expect(page.locator('[data-layout="desktop"]')).toBeVisible({ timeout: 15_000 });
    await page.getByRole('button', { name: 'Делегирование' }).click();
    await expect(page.locator('[data-pane="lane"]')).toBeVisible();
    await page.locator('[data-pane="lane"]').getByText('Explore').first().click();
    await expect(page.locator('[data-pane="lane"] .selected-lane')).toBeVisible();
  }),
  // Экраны без утверждённого макета строятся из тех же компонентов.
  // Отчёт сторожа машины: кэши сборки, нехватка памяти, процессы без сессий, сборки мимо очереди.
  ...([['machine-watch', PHONE], ['machine-watch-desktop', DESKTOP]] as const).map(([name, viewport]) => screen(name, false, viewport, 'dark', async (page) => {
    const { api, ids } = await bootSecondary(page, '/machines');
    seedMachineWatch(api, ids.machine);
    await page.reload();
    await expect(page.locator('[data-secondary-ready]')).toBeVisible({ timeout: 15_000 });
    await expect(page.getByRole('region', { name: 'Крупные кэши сборки' })).toBeVisible();
  })),
  // Облачные окна: живое окно с историей, пустой раздел и выключенное облако.
  screen('cloud-live', false, PHONE, 'dark', (page) => cloudMachines(page, 'live')),
  screen('cloud-empty', false, PHONE, 'light', (page) => cloudMachines(page, 'empty')),
  screen('cloud-off', false, PHONE, 'dark', (page) => cloudMachines(page, 'off')),
  screen('cloud-live-desktop', false, DESKTOP, 'light', (page) => cloudMachines(page, 'live')),
  // Бюджет облака: с профилями и с блоком провайдера.
  screen('cloud-budget', false, PHONE, 'dark', (page) => cloudBudget(page, 'plain')),
  screen('cloud-budget-block', false, PHONE, 'light', (page) => cloudBudget(page, 'block')),
  screen('cloud-budget-desktop', false, DESKTOP, 'dark', (page) => cloudBudget(page, 'plain')),
  // Карточка запуска: обычная и сверх бюджета, плюс баннер оболочки над чатом.
  screen('cloud-card', false, PHONE, 'dark', (page) => cloudCard(page, false)),
  screen('cloud-card-over', false, PHONE, 'light', (page) => cloudCard(page, true)),
  screen('cloud-card-desktop', false, DESKTOP, 'light', (page) => cloudCard(page, false)),
  screen('cloud-banner', false, PHONE, 'dark', cloudBanner),
  screen('cloud-banner-desktop', false, DESKTOP, 'light', cloudBanner),
  // Служебные пузыри ленты: будильники, сторож машины, контекст, лимиты и чужая сессия.
  screen('system-bubbles', false, PHONE, 'dark', async (page) => {
    const { hub, api } = fresh();
    const id = seedConversation(api, { title: 'Оркестратор' });
    seedSystemBubbles(api, id);
    api.bindConversation(id);
    await installChatRoutes(page, hub, api, OWNER);
    await page.goto(`/c/${id}`);
    await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
    await expect(page.locator('article.system').first()).toBeVisible();
  }),
  screen('settings', false, PHONE, 'dark', async (page) => {
    await bootSecondary(page, '/settings');
    await expect(page.locator('[data-secondary-ready]')).toBeVisible();
  }),
  screen('share', false, PHONE, 'dark', async (page) => {
    await bootSecondary(page, '/share');
    await expect(page.locator('main')).toBeVisible();
  }),
  // Состояния поверх экранов: листы, меню, очередь и карточки, которые не видны при обычном открытии.
  screen('session-sheet', false, PHONE, 'dark', async (page) => {
    await sessions(page, '/sessions', '[data-list-ready]');
    await page.getByRole('button', { name: /^Действия:/ }).first().click();
    await expect(page.getByRole('dialog').first()).toBeVisible();
  }),
  screen('session-popover', false, DESKTOP, 'dark', async (page) => {
    await sessions(page, '/sessions', '[data-list-ready]');
    await page.getByRole('button', { name: /^Действия:/ }).first().click();
    await expect(page.getByRole('dialog').first()).toBeVisible();
  }),
  screen('trash', false, PHONE, 'dark', async (page) => {
    const { hub, api } = fresh();
    const ids = seedMockupSessions(api);
    api.trashConversation(ids.plain);
    await installChatRoutes(page, hub, api, OWNER);
    await page.addInitScript(() => localStorage.setItem('canterlot.list-tab', JSON.stringify({ kind: 'trash' })));
    await page.goto('/sessions');
    await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
    await expect(page.getByRole('heading', { name: /Корзина/ })).toBeVisible();
  }),
  screen('chat-trashed', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened, _hub, api, id) => {
    api.trashConversation(id);
    await expect(opened.getByRole('heading', { name: 'Сессия в корзине' })).toBeVisible();
  })),
  screen('group-manager', false, PHONE, 'dark', async (page) => {
    await sessions(page, '/sessions', '[data-list-ready]');
    await page.getByRole('button', { name: 'Ещё' }).click();
    await page.getByRole('menuitem', { name: 'Группы' }).click();
    await expect(page.getByRole('dialog', { name: 'Группы' })).toBeVisible();
  }),
  screen('session-menu', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    await opened.getByRole('button', { name: 'Меню сессии' }).click();
    await expect(opened.getByRole('menu')).toBeVisible();
  })),
  screen('settings-sheet', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    await menuItem(opened, 'Настройки сессии');
    await expect(opened.getByRole('dialog', { name: 'Настройки сессии' })).toBeVisible();
  })),
  screen('settings-pane', false, DESKTOP, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    await menuItem(opened, 'Настройки сессии');
    await expect(opened.locator('[data-pane="lane"] #model')).toBeVisible();
  })),
  screen('diagnostics', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    await menuItem(opened, 'Диагностика');
    await expect(opened.getByRole('dialog', { name: 'Диагностика' })).toBeVisible();
  })),
  screen('send-later', false, DESKTOP, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    const field = opened.getByRole('textbox', { name: 'Сообщение' });
    await field.fill('Черновик');
    await field.press('Control+Shift+Enter');
    await expect(opened.getByRole('dialog', { name: 'Отправить позже' })).toBeVisible();
  })),
  screen('queue', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened, hub, api, id) => {
    for (const [index, text] of ['Проверь гонку двух подписок', 'Собери итог', 'Обнови README', 'Закрой задачу'].entries()) {
      hub.append(`conversation:${id}`, { kind: 'input_queued', conversation_id: id, payload: { input_id: api.id(), input_seq: String(index + 50), idempotency_key: api.id(), state: 'queued', content: [{ type: 'text', text }] } });
    }
    hub.flush();
    // На телефоне очередь — счётчик в нижнем ряде, список открывается листом (#232).
    const dock = opened.locator('[data-dock="queue"]');
    await expect(dock).toBeVisible({ timeout: 15_000 });
    await dock.click();
    const sheet = opened.getByRole('dialog', { name: 'Очередь сообщений' });
    await expect(sheet).toBeVisible({ timeout: 15_000 });
    await expect(sheet.getByText('Закрой задачу')).toBeVisible();
  })),
  screen('attachments', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened) => {
    await opened.setInputFiles('input[type=file]', { name: 'hub.log', mimeType: 'text/plain', buffer: Buffer.from('журнал') });
    await expect(opened.locator('.tray')).toBeVisible();
  })),
  screen('markdown-viewer', false, PHONE, 'dark', async (page) => {
    const { hub, api } = fresh();
    const id = seedConversation(api);
    const blockId = api.id();
    api.blocks.set(blockId, { text: '', rev: 1, state: 'final' });
    api.histories.set(id, [{
      kind: 'block',
      id: blockId,
      block_kind: 'tool_call',
      content: '',
      content_bytes: 0,
      content_truncated: false,
      created_seq: '1',
      created_at: '2026-11-05T12:00:00.000Z',
      rev: 1,
      state: 'final',
      agent: 'агент',
      model: 'opus',
      tool_name: 'share_file',
      summary: 'Документы',
      parent_block_id: null,
      input_command_id: null,
      line_count: 0,
      files: [{ attachment_id: 'parity-doc', name: 'report.md', mime: 'text/markdown', size: 1024, title: 'Отчёт', note: '', width: null, height: null }]
    }]);
    api.bindConversation(id);
    await installChatRoutes(page, hub, api, OWNER);
    await page.route('**/api/v1/attachments/*/content', async (route) => {
      await route.fulfill({
        contentType: 'text/markdown; charset=utf-8',
        body: '# Отчёт по сборке\n\nСборка прошла успешно.\n\n| Шаг | Время |\n| --- | --- |\n| Сборка | 12 с |\n| Тесты | 40 с |\n\n- [x] Проверки\n- [ ] Выкладка\n\n```rust\nfn main() {\n    println!("готово");\n}\n```\n\n[Локальный файл](docs/readme.md)'
      });
    });
    await page.goto(`/c/${id}`);
    await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
    await page.getByRole('button', { name: 'Открыть документ report.md' }).click();
    const dialog = page.getByRole('dialog', { name: 'report.md' });
    await expect(dialog).toBeVisible();
    await expect(dialog.locator('h1')).toBeVisible();
  }),
  screen('permission-request', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened, hub, api, id) => {
    openRequest(hub, api, id, 'permission', { tool_name: 'Bash', description: 'Запустить тесты', command: 'cargo test' });
    await expect(opened.locator('.permission-card')).toBeVisible();
  })),
  screen('url-request', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened, hub, api, id) => {
    openRequest(hub, api, id, 'permission', { tool_name: 'mcp_elicitation', server: 'github', mode: 'url', message: 'Подтвердите доступ', url: 'https://github.com/login/device?code=WDJB' });
    await expect(opened.locator('.permission-card')).toBeVisible();
  })),
  screen('routing-editor', false, PHONE, 'dark', async (page) => {
    await routingEditor(page);
    await page.locator('[data-task-key="bugfix"] details.more').first().locator('summary').click();
  }),
  screen('routing-preview', false, PHONE, 'dark', async (page) => {
    const { api } = await routingEditor(page);
    api.routingSkips.set(`opencode/${DEEPSEEK}`, { verdict: 'parallel_busy', reason: `4 of 4 ${DEEPSEEK} sessions busy` });
    api.routingGuard = { stale: false, blocked: true, violations: ['disk 12 GB free < 30 GB'], detail: 'disk 12 GB free < 30 GB.' };
    const preview = page.locator('[data-role="routing-preview"]');
    await preview.getByRole('button', { name: 'Проверить' }).click();
    await expect(preview.locator('[data-role="preview-result"]')).toBeVisible();
    await preview.scrollIntoViewIfNeeded();
  }),
  screen('spawn-queue', false, PHONE, 'dark', (page) => orchestrator(page, async (opened) => {
    await opened.getByRole('button', { name: /В очереди запуска/ }).click();
    await expect(opened.locator('[data-queue-item]')).toHaveCount(2);
  })),
  screen('delegation-queued', false, PHONE, 'dark', (page) => orchestrator(page, async (opened) => {
    await opened.getByRole('button', { name: 'Делегирование' }).click();
    await expect(opened.locator('[data-queue-node]').first()).toBeVisible();
  })),
  screen('route-sheet', false, PHONE, 'dark', (page) => orchestrator(page, async (opened) => {
    // Маршрут живёт среди первых пунктов меню сессии, а не строкой шапки.
    await opened.getByRole('button', { name: 'Меню сессии' }).click();
    await opened.getByRole('menuitem', { name: /^Маршрут:/ }).click();
    await expect(opened.getByRole('dialog', { name: 'Выбор маршрута' })).toBeVisible();
    // Уходящее меню гаснет переходом: проверка смотрит на устоявшийся экран.
    await opened.waitForFunction(() => document.getAnimations().every((animation) => animation.playState !== 'running'));
  }, 'child')),
  screen('search', false, PHONE, 'dark', (page) => historySearch(page)),
  screen('search-session', false, PHONE, 'light', (page) => historySearch(page, true)),
  screen('search-desktop', false, DESKTOP, 'light', (page) => historySearch(page)),
  screen('bookmarks', false, PHONE, 'dark', allBookmarks),
  screen('bookmarks-desktop', false, DESKTOP, 'light', allBookmarks),
  screen('plan-tab', false, PHONE, 'dark', planTab),
  screen('plan-tab-desktop', false, DESKTOP, 'light', planTab),
  screen('plans-list', false, PHONE, 'dark', (page) => planScreen(page, 'list')),
  screen('plan-screen-desktop', false, DESKTOP, 'light', (page) => planScreen(page, 'plan')),
  screen('image-viewer', false, PHONE, 'dark', imageViewer),
  screen('image-viewer-desktop', false, DESKTOP, 'light', imageViewer),
  screen('feed-cards', false, PHONE, 'dark', (page) => feedCards(page, 'bottom')),
  screen('feed-cards-top', false, PHONE, 'dark', (page) => feedCards(page, 'top')),
  screen('feed-cards-desktop', false, DESKTOP, 'light', (page) => feedCards(page, 'bottom')),
  screen('tool-cards', false, PHONE, 'dark', (page) => toolCards(page, 'bottom')),
  screen('tool-cards-top', false, PHONE, 'dark', (page) => toolCards(page, 'top')),
  screen('tool-cards-diff', false, PHONE, 'dark', (page) => toolCards(page, 'diff')),
  screen('tool-cards-desktop', false, DESKTOP, 'light', (page) => toolCards(page, 'bottom')),
  screen('taiga-cards', false, PHONE, 'dark', (page) => taigaCards(page, 'update')),
  screen('taiga-cards-comment', false, PHONE, 'dark', (page) => taigaCards(page, 'comment')),
  screen('taiga-cards-list', false, PHONE, 'light', (page) => taigaCards(page, 'list')),
  screen('taiga-cards-desktop', false, DESKTOP, 'light', (page) => taigaCards(page, 'update')),
  screen('plan-cards', false, PHONE, 'dark', (page) => planCards(page, 'bottom')),
  screen('plan-cards-top', false, PHONE, 'dark', (page) => planCards(page, 'top')),
  screen('plan-cards-desktop', false, DESKTOP, 'light', (page) => planCards(page, 'bottom')),
  screen('docx-viewer', false, PHONE, 'dark', (page) => officeViewer(page, 'word')),
  screen('docx-viewer-light', false, PHONE, 'light', (page) => officeViewer(page, 'word')),
  screen('docx-viewer-desktop', false, DESKTOP, 'light', (page) => officeViewer(page, 'word')),
  screen('xlsx-viewer', false, PHONE, 'dark', (page) => officeViewer(page, 'excel')),
  screen('xlsx-viewer-light', false, PHONE, 'light', (page) => officeViewer(page, 'excel')),
  screen('xlsx-viewer-desktop', false, DESKTOP, 'light', (page) => officeViewer(page, 'excel')),
  screen('question-request', false, PHONE, 'dark', (page) => chat(page, seedMockupChat, async (opened, hub, api, id) => {
    openRequest(hub, api, id, 'question', { truncated: true, questions: [{ id: 'q0', text: 'Что делать?', options: ['Да', 'Нет'] }, { id: 'q1', text: 'Какие тесты?', options: ['Сон', 'Сеть'], multi_select: true, allow_custom: true }] });
    await expect(opened.locator('.question-card')).toBeVisible();
  }))
];

export async function bootScreen(page: Page, target: Screen, theme: Theme = target.theme, viewport = target.viewport): Promise<void> {
  await page.setViewportSize(viewport);
  await page.addInitScript((value) => localStorage.setItem('canterlot.theme', value), theme);
  await target.boot(page);
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}
