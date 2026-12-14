import { mkdir } from 'node:fs/promises';
import type { Locator, Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedMachine, seedOpenRouterMachine } from '../../testing/fake-hub/seed';
import type { ListRow } from '../../src/lib/stores/list.svelte';
import type { MachineRecord } from '../../src/lib/stores/machines.svelte';
import { resizeViewport, test as base, expect } from './fixtures';

const test = base.extend<{ errors: string[] }>({
  errors: [
    async ({ page }, use) => {
      const errors: string[] = [];
      page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`));
      page.on('console', (message) => {
        if (message.type() === 'error' && !/^Failed to load resource: the server responded with a status of (409|422|500) \(/.test(message.text())) {
          const where = message.location();
          errors.push(`console: ${message.text()} @ ${where.url}:${where.lineNumber}`);
        }
      });
      await use(errors);
      expect(errors, errors.join('\n')).toEqual([]);
    },
    { auto: true }
  ]
});

test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000f3';
const G = (n: number) => `00000000-0000-4000-8000-${String(1000 + n).padStart(12, '0')}`;
const SHOTS = '../.superpowers/screenshots/task73-1760';
const NOW = Date.parse('2026-12-10T12:00:00.000Z');

type GroupSeed = { name: string };

type BootOptions = {
  groups?: GroupSeed[];
  rows?: Partial<ListRow>[];
  machine?: Partial<MachineRecord>;
  openrouter?: boolean;
  theme?: 'dark' | 'light';
  patch?: (api: FakeHubApi, hub: FakeHub) => void;
};

type NotificationRoute = {
  failNext: () => void;
  hold: () => () => void;
  calls: () => number;
};

async function installNotificationsRoute(page: Page, hub: FakeHub, api: FakeHubApi): Promise<NotificationRoute> {
  let calls = 0;
  let failing = false;
  let gate: Promise<void> | null = null;
  await page.route('**/api/v1/conversations/*/notifications', async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    calls += 1;
    if (gate) await gate;
    if (failing) {
      failing = false;
      await route.fulfill({
        status: 500,
        headers: { 'X-Server-Time-Ms': String(Date.now()) },
        json: {
          error: {
            code: 'db_unavailable',
            message: 'db_unavailable',
            scope: 'hub_db',
            retry: 'safe_same_key',
            correlation_id: '00000000-0000-4000-8000-0000000000a2'
          }
        }
      });
      return;
    }
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { muted?: boolean };
    const row = api.list.get(id);
    if (!row) return route.fulfill({ status: 404, json: { error: { code: 'not_found' } } });
    row.notifications_muted = Boolean(body.muted);
    const detail = api.details.get(id);
    if (detail) detail.notifications_muted = row.notifications_muted;
    api.counts = api.recount();
    hub.append('conversations', {
      kind: 'conversation_updated',
      conversation_id: id,
      payload: {
        id: row.id,
        title: row.title,
        title_source: row.title_source,
        color: row.color,
        pinned: row.pinned,
        archived: row.archived,
        groups: row.groups,
        group_pins: row.group_pins,
        machine: row.machine,
        harness: row.harness,
        workdir: row.workdir,
        created_at: row.created_at,
        counts: api.counts,
        notifications_muted: row.notifications_muted
      }
    });
    hub.flush();
    await route.fulfill({
      headers: { 'X-Server-Time-Ms': String(Date.now()) },
      json: { muted: row.notifications_muted }
    });
  });
  return {
    failNext: () => {
      failing = true;
    },
    hold: () => {
      let release: () => void = () => undefined;
      gate = new Promise<void>((resolve) => {
        release = () => {
          gate = null;
          resolve();
        };
      });
      return release;
    },
    calls: () => calls
  };
}

async function boot(page: Page, options: BootOptions = {}) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const machine = options.openrouter
    ? seedOpenRouterMachine(api, { name: 'workstation' })
    : seedMachine(api, { name: 'workstation', ...(options.machine ?? {}) });
  api.groups = (options.groups ?? []).map((group, index) => ({
    id: G(index + 1),
    name: group.name,
    position: index,
    icon: null,
    created_at: '2026-12-10T12:00:00.000Z'
  }));
  const ids: string[] = [];
  for (const [index, row] of (options.rows ?? [{}]).entries()) {
    const { notifications_muted: notificationsMuted, ...seedRow } = row;
    const id = seedConversation(api, {
      machine: { id: machine.id, name: machine.name },
      title: `Сессия ${index + 1}`,
      ...seedRow
    });
    if (notificationsMuted !== undefined) {
      api.list.get(id)!.notifications_muted = notificationsMuted;
      api.details.get(id)!.notifications_muted = notificationsMuted;
    }
    ids.push(id);
  }
  api.counts = api.recount();
  options.patch?.(api, hub);
  if (options.theme) {
    await page.addInitScript((theme) => {
      localStorage.setItem('canterlot.theme', theme);
    }, options.theme);
  }
  await installChatRoutes(page, hub, api, OWNER);
  await page.route('**/api/v1/model-benchmarks', (route) =>
    route.fulfill({ headers: { 'X-Server-Time-Ms': String(Date.now()) }, json: { enabled: false, fetched_at: null, last_attempt_at: null, last_error: null, next_refresh_at: null, budget: null } })
  );
  const notifications = await installNotificationsRoute(page, hub, api);
  return { hub, api, ids, notifications };
}

async function openList(page: Page, id: string) {
  await page.goto('/sessions');
  await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
  const row = page.locator(`[data-session="${id}"]`);
  await expect(row).toBeVisible({ timeout: 15_000 });
  return row;
}

function sessionDialog(page: Page, touch: boolean): Locator {
  return page.getByRole('dialog', { name: touch ? 'Меню сессии' : 'Сессия' });
}

function actionButton(row: Locator): Locator {
  return row.locator('button[aria-label^="Действия:"]');
}

async function expectUsable(page: Page, dialog: Locator, touch: boolean) {
  const report = await dialog.evaluate((root, isTouch) => {
    const viewport = { width: document.documentElement.clientWidth, height: document.documentElement.clientHeight };
    const rootRect = root.getBoundingClientRect();
    const shown = (element: Element) => {
      const style = getComputedStyle(element);
      const rect = element.getBoundingClientRect();
      return (
        rect.width > 0 &&
        rect.height > 0 &&
        style.display !== 'none' &&
        style.visibility !== 'hidden' &&
        rect.bottom > 0 &&
        rect.right > 0 &&
        rect.top < viewport.height &&
        rect.left < viewport.width
      );
    };
    const describe = (element: Element) => {
      const rect = element.getBoundingClientRect();
      return {
        name: element.getAttribute('aria-label') || (element.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 48),
        tag: element.tagName,
        width: Math.round(rect.width * 10) / 10,
        height: Math.round(rect.height * 10) / 10,
        left: Math.round(rect.left * 10) / 10,
        right: Math.round(rect.right * 10) / 10,
        top: Math.round(rect.top * 10) / 10,
        bottom: Math.round(rect.bottom * 10) / 10
      };
    };
    const directControls = [...root.querySelectorAll('button, select, textarea, input[type="datetime-local"], input[type="text"], input[type="search"]')]
      .filter(shown)
      .filter((element) => !element.closest('label'))
      .map(describe);
    const labels = [...root.querySelectorAll('label')]
      .filter((label) => label.querySelector('input, select, textarea'))
      .filter(shown)
      .map(describe);
    const small = [
      ...directControls.filter((item) => item.height < 43.5 || item.width < 43.5),
      ...(isTouch ? labels.filter((item) => item.height < 43.5 || item.width < 43.5) : [])
    ];
    const targets = [...directControls, ...labels];
    const clipped = targets.filter((item) => item.left < rootRect.left - 1 || item.right > rootRect.right + 1);
    const overlaps: string[] = [];
    for (let i = 0; i < targets.length; i += 1) {
      for (let j = i + 1; j < targets.length; j += 1) {
        const a = targets[i]!;
        const b = targets[j]!;
        const width = Math.min(a.right, b.right) - Math.max(a.left, b.left);
        const height = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
        if (width > 2 && height > 2) overlaps.push(`${a.name} / ${b.name}`);
      }
    }
    const pageOverflow = document.documentElement.scrollWidth - document.documentElement.clientWidth;
    const rootOverflow = root.scrollWidth - root.clientWidth;
    return {
      small,
      clipped,
      overlaps,
      pageOverflow,
      rootOverflow,
      root: { left: rootRect.left, top: rootRect.top, right: rootRect.right, bottom: rootRect.bottom },
      viewport
    };
  }, touch);
  expect(report.pageOverflow, 'горизонтальная прокрутка страницы').toBeLessThanOrEqual(0);
  expect(report.rootOverflow, 'горизонтальная прокрутка поверхности').toBeLessThanOrEqual(1);
  expect(report.small, 'мелкие цели нажатия').toEqual([]);
  expect(report.clipped, 'контролы обрезаны краем поверхности').toEqual([]);
  expect(report.overlaps, 'цели нажатия перекрываются').toEqual([]);
  expect(report.root.left).toBeGreaterThanOrEqual(-1);
  expect(report.root.right).toBeLessThanOrEqual(report.viewport.width + 1);
  expect(report.root.top).toBeGreaterThanOrEqual(-1);
  expect(report.root.bottom).toBeLessThanOrEqual(report.viewport.height + 1);
}

async function expectHeaderVisible(dialog: Locator) {
  await expect
    .poll(async () =>
      dialog.evaluate((root) => {
        const head = root.querySelector('.head');
        if (!head) return { inside: false, scrollTop: -1 };
        const rootRect = root.getBoundingClientRect();
        const headRect = head.getBoundingClientRect();
        return {
          inside: headRect.top >= rootRect.top - 1 && headRect.bottom <= rootRect.bottom + 1 && headRect.left >= rootRect.left - 1 && headRect.right <= rootRect.right + 1,
          scrollTop: root.scrollTop
        };
      })
    )
    .toEqual({ inside: true, scrollTop: 0 });
}

async function writesSince(page: Page, run: () => Promise<void>): Promise<string[]> {
  const writes: string[] = [];
  const listener = (request: import('@playwright/test').Request) => {
    if (!['PATCH', 'PUT', 'DELETE', 'POST'].includes(request.method())) return;
    if (!request.url().includes('/api/v1/conversations/')) return;
    writes.push(`${request.method()} ${new URL(request.url()).pathname}`);
  };
  page.on('request', listener);
  try {
    await run();
  } finally {
    page.off('request', listener);
  }
  return writes;
}

test('phone: компактный список, подстраницы, фокус и геометрия на 360/384/390/412 и 125% шрифта', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const { ids } = await boot(page, {
    theme: 'dark',
    groups: [{ name: 'Работа' }, { name: 'Личное' }],
    rows: [
      {
        title: 'Панель проекта с очень длинным названием, которое не должно ломать строку меню',
        color: 'accent',
        groups: [G(1)],
        notifications_muted: true,
        queue: {
          queued: 0,
          pause_reasons: [{ reason: 'limit_reached', resets_at: new Date(Date.now() + 3 * 60 * 60_000).toISOString() }],
          hold_reasons: []
        }
      }
    ]
  });
  const id = ids[0]!;
  const row = await openList(page, id);
  const dialog = sessionDialog(page, true);

  for (const config of [
    { width: 360, scale: 1.25 },
    { width: 384, scale: 1 },
    { width: 390, scale: 1.25 },
    { width: 412, scale: 1 }
  ]) {
    await resizeViewport(page, { width: config.width, height: 844 });
    await page.evaluate((scale) => {
      document.documentElement.style.fontSize = scale === 1 ? '' : `${scale * 100}%`;
    }, config.scale);
    await actionButton(row).tap();
    await expect(dialog).toBeVisible();
    await expectUsable(page, dialog, true);

    const keys = ['pin', 'snooze', 'notifications', 'groups', 'color', 'settings'];
    const boxes = [];
    for (const key of keys) {
      const line = dialog.locator(`[data-row="${key}"]`);
      await expect(line).toBeVisible();
      const box = await line.boundingBox();
      expect(box, `строка ${key}`).not.toBeNull();
      boxes.push(box!);
    }
    for (let i = 1; i < boxes.length; i += 1) {
      expect(boxes[i]!.y).toBeGreaterThanOrEqual(boxes[i - 1]!.y + boxes[i - 1]!.height - 1);
    }
    const surface = await dialog.boundingBox();
    expect(surface!.width).toBeLessThanOrEqual(config.width + 1);
    // Полные строки действий, а не плитки быстрых кнопок.
    for (const box of boxes) expect(box.width).toBeGreaterThan(surface!.width * 0.55);

    await expect(dialog.locator('[data-color-dot]')).toHaveAttribute('data-color', 'accent');
    await expect(dialog.getByRole('heading', { name: /Панель проекта/ })).toBeVisible();
    await expect(dialog.getByRole('button', { name: 'Переименовать' })).toBeVisible();

    if (config.width === 390) {
      const historyBefore = await page.evaluate(() => history.length);
      await dialog.locator('[data-root-action="groups"]').tap();
      await expect(dialog.getByRole('heading', { name: 'Группы' })).toBeVisible();
      await expectUsable(page, dialog, true);
      await page.keyboard.press('Escape');
      await expect(dialog.locator('[data-row="groups"]')).toBeVisible();
      await expect(dialog.locator('[data-root-action="groups"]')).toBeFocused();
      await dialog.locator('[data-root-action="groups"]').tap();
      await expect(dialog.getByRole('heading', { name: 'Группы' })).toBeVisible();
      await dialog.getByRole('button', { name: 'Назад' }).tap();
      await expect(dialog.locator('[data-row="groups"]')).toBeVisible();
      await expect(dialog.locator('[data-root-action="groups"]')).toBeFocused();
      expect(await page.evaluate(() => history.length)).toBe(historyBefore);
    }
    if (config.width === 360) {
      await mkdir(SHOTS, { recursive: true });
      await page.screenshot({ path: `${SHOTS}/phone-root-dark.png`, scale: 'css' });
      await dialog.locator('[data-row="settings"]').tap();
      await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
      await expectUsable(page, dialog, true);
      await page.screenshot({ path: `${SHOTS}/phone-settings-dark.png`, scale: 'css' });
      await dialog.getByRole('button', { name: 'Назад' }).tap();
    }
    if (config.width === 412) {
      const writes = await writesSince(page, async () => {
        await dialog.locator('[data-row="color"]').tap();
        await expect(dialog.getByRole('heading', { name: 'Цвет' })).toBeVisible();
        await expectUsable(page, dialog, true);
        await dialog.getByRole('button', { name: 'Назад' }).tap();
        await expect(dialog.locator('[data-row="color"]')).toBeVisible();
      });
      expect(writes, 'переходы по подстраницам не пишут на сервер').toEqual([]);
    }
    await dialog.getByRole('button', { name: 'Закрыть' }).tap();
    await expect(dialog).toBeHidden();
  }
});

test('phone: светлая тема, долгое нажатие строки и вход без клика по чату', async ({ page, browserName }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone' || browserName !== 'chromium', 'CDP touch dispatch is Chromium-only');
  const { ids } = await boot(page, {
    theme: 'light',
    rows: [{ title: 'Светлая сессия', groups: [G(1)] }],
    groups: [{ name: 'Работа' }]
  });
  const id = ids[0]!;
  await page.setViewportSize({ width: 390, height: 844 });
  const row = await openList(page, id);
  const dialog = sessionDialog(page, true);

  const box = await row.boundingBox();
  expect(box).not.toBeNull();
  const client = await page.context().newCDPSession(page);
  await client.send('Input.dispatchTouchEvent', {
    type: 'touchStart',
    touchPoints: [{ x: box!.x + box!.width / 2, y: box!.y + box!.height / 2 }]
  });
  await expect(dialog).toBeVisible({ timeout: 5000 });
  await client.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await expect(page).toHaveURL(/\/sessions$/);
  await expect(dialog.getByRole('heading', { name: 'Светлая сессия' })).toBeVisible();
  await expectUsable(page, dialog, true);
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/phone-root-light.png`, scale: 'css' });
  await page.touchscreen.tap(8, 8);
  await expect(dialog).toBeHidden();
});

test('phone: правка названия, уведомления с ожиданием и откатом, отложить и вернуть, цвет и очистка', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const { ids, api, notifications } = await boot(page, {
    rows: [
      {
        title: 'Исходное имя',
        color: 'blue',
        notifications_muted: false,
        queue: {
          queued: 0,
          pause_reasons: [{ reason: 'limit_reached', resets_at: new Date(Date.now() + 4 * 60 * 60_000).toISOString() }],
          hold_reasons: []
        }
      }
    ]
  });
  const id = ids[0]!;
  await page.setViewportSize({ width: 390, height: 844 });
  const row = await openList(page, id);
  const dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  await expect(dialog).toBeVisible();

  // Escape в правке названия остаётся внутри меню на карандаше и ничего не пишет.
  const cancelWrites = await writesSince(page, async () => {
    await dialog.getByRole('button', { name: 'Переименовать' }).tap();
    const cancelInput = dialog.getByRole('textbox', { name: 'Название' });
    await expect(cancelInput).toBeFocused();
    await cancelInput.fill('Не сохранять');
    await cancelInput.press('Escape');
    await expect(dialog.getByRole('button', { name: 'Переименовать' })).toBeFocused();
    expect(await dialog.evaluate((root) => root.contains(document.activeElement))).toBe(true);
    await expect(dialog.getByRole('heading', { name: 'Исходное имя' })).toBeVisible();
    await expect(dialog.getByRole('textbox', { name: 'Название' })).toHaveCount(0);
  });
  expect(cancelWrites).toEqual([]);
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(actionButton(row)).toBeFocused();
  await actionButton(row).tap();
  await expect(dialog).toBeVisible();

  // Переименование по карандашу: Enter сохраняет один раз, пустое имя не уходит.
  await dialog.getByRole('button', { name: 'Переименовать' }).tap();
  const name = dialog.getByRole('textbox', { name: 'Название' });
  await expect(name).toBeFocused();
  await name.fill('Новое имя');
  const rename = await writesSince(page, async () => {
    await name.press('Enter');
    await expect(dialog.getByRole('heading', { name: 'Новое имя' })).toBeVisible();
  });
  expect(rename).toEqual([`PATCH /api/v1/conversations/${id}`]);
  expect(api.list.get(id)?.title).toBe('Новое имя');
  await dialog.getByRole('button', { name: 'Переименовать' }).tap();
  const blank = dialog.getByRole('textbox', { name: 'Название' });
  await blank.fill('   ');
  const blankWrites = await writesSince(page, async () => {
    await blank.press('Enter');
    await expect(dialog.getByRole('heading', { name: 'Новое имя' })).toBeVisible();
  });
  expect(blankWrites).toEqual([]);

  // Уведомления: включено = не заглушено; пока запрос в полёте, переключатель выключен, повтор не уходит.
  const notificationsLabel = dialog.locator('label').filter({ hasText: 'Уведомления' });
  const notificationsInput = notificationsLabel.locator('input[role="switch"]');
  await expect(notificationsInput).toBeChecked();
  const release = notifications.hold();
  await notificationsLabel.tap();
  await expect(notificationsInput).toBeDisabled();
  await expect(notificationsInput).not.toBeChecked();
  await expect.poll(() => notifications.calls()).toBe(1);
  await notificationsInput.evaluate((node) => (node as HTMLInputElement).click());
  await expect.poll(() => notifications.calls()).toBe(1);
  release();
  await expect(notificationsInput).toBeEnabled();
  await expect(notificationsInput).not.toBeChecked();
  expect(api.list.get(id)?.notifications_muted).toBe(true);
  notifications.failNext();
  await notificationsLabel.tap();
  await expect(dialog.getByRole('alert')).toHaveText('База данных временно недоступна');
  await expect(notificationsInput).not.toBeChecked();
  expect(api.list.get(id)?.notifications_muted).toBe(true);

  // Цвет: все шесть оттенков и очистка.
  await dialog.locator('[data-row="color"]').tap();
  await expect(dialog.getByRole('heading', { name: 'Цвет' })).toBeVisible();
  for (const name of ['Бирюзовый', 'Синий', 'Янтарный', 'Зелёный', 'Красный', 'Серый']) {
    await expect(dialog.getByRole('radio', { name })).toBeVisible();
  }
  await dialog.getByRole('radio', { name: 'Красный' }).locator('..').tap();
  await expect.poll(() => api.list.get(id)?.color).toBe('danger');
  await dialog.getByRole('button', { name: 'Без цвета' }).tap();
  await expect.poll(() => api.list.get(id)?.color).toBeNull();
  await dialog.getByRole('button', { name: 'Назад' }).tap();
  await expect(dialog.locator('[data-row="color"]')).toBeVisible();

  // Отложить: пресеты, сброс лимита, своё время → закрытие листа, затем Вернуть.
  await dialog.locator('[data-row="snooze"]').tap();
  await expect(dialog.getByRole('heading', { name: 'Отложить' })).toBeVisible();
  for (const name of ['1 час', '3 часа', 'До утра', 'До сброса лимита', 'Выбрать время…']) {
    await expect(dialog.getByRole('menuitem', { name })).toBeVisible();
  }
  await dialog.getByRole('menuitem', { name: 'Выбрать время…' }).tap();
  const when = dialog.getByLabel('Время возврата');
  await expect(when).toBeVisible();
  expect(await when.inputValue()).not.toBe('');
  await dialog.getByRole('button', { name: 'Отложить', exact: true }).tap();
  await expect(dialog).toBeHidden();
  await expect.poll(() => api.list.get(id)?.snoozed_until ?? null).not.toBeNull();
  await page.locator('button.section-head').filter({ hasText: 'Отложенные' }).tap();
  await actionButton(row).tap();
  await expect(dialog.locator('[data-root-action="snooze"]')).toContainText('Вернуть');
  await dialog.locator('[data-root-action="snooze"]').tap();
  await expect(dialog).toBeHidden();
  await expect.poll(() => api.list.get(id)?.snoozed_until ?? null).toBeNull();
});

test('phone: длинные и многочисленные группы, пустое состояние, ошибка группы и список групп', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const { ids, api, hub } = await boot(page, {
    groups: [
      { name: 'Работа' },
      { name: 'Личное' },
      { name: 'Очень длинное название группы, которое обязано аккуратно обрезаться, а не ломать ширину' },
      { name: 'Четвёртая' },
      { name: 'Пятая' },
      { name: 'Шестая' },
      { name: 'Седьмая' }
    ],
    rows: [
      { title: 'С группами', groups: [G(1), G(3)] },
      { title: 'Без групп' }
    ]
  });
  const [withGroups, withoutGroups] = ids as [string, string];
  await page.setViewportSize({ width: 360, height: 740 });
  const row = await openList(page, withGroups);
  await page.evaluate(() => {
    document.documentElement.style.fontSize = '125%';
  });
  const dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  const summary = dialog.locator('[data-root-action="groups"]');
  await expect(summary).toContainText('Работа');
  await expectUsable(page, dialog, true);
  await summary.tap();
  await expect(dialog.getByRole('heading', { name: 'Группы' })).toBeVisible();
  await expectUsable(page, dialog, true);
  for (const group of api.groups) {
    await expect(dialog.getByText(group.name, { exact: true })).toBeVisible();
  }
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/phone-groups-detail.png`, scale: 'css' });
  const long = dialog.locator('label').filter({ hasText: 'Очень длинное название' });
  const longBox = await long.boundingBox();
  const dialogBox = await dialog.boundingBox();
  expect(longBox!.x).toBeGreaterThanOrEqual(dialogBox!.x - 1);
  expect(longBox!.x + longBox!.width).toBeLessThanOrEqual(dialogBox!.x + dialogBox!.width + 1);
  await dialog.locator('.body').evaluate((node) => {
    node.scrollTop = node.scrollHeight;
  });
  await expectUsable(page, dialog, true);

  // Ошибка изменения групп откатывает чип.
  let failGroup = true;
  await page.route('**/api/v1/conversations/*/groups', async (route) => {
    if (failGroup) {
      failGroup = false;
      await route.fulfill({
        status: 500,
        headers: { 'X-Server-Time-Ms': String(Date.now()) },
        json: { error: { code: 'db_unavailable', message: 'db_unavailable', scope: 'hub_db', retry: 'safe_same_key', correlation_id: '00000000-0000-4000-8000-0000000000a2' } }
      });
      return;
    }
    await route.fallback();
  });
  const personal = dialog.locator('label').filter({ hasText: 'Личное' }).locator('input');
  await dialog.locator('label').filter({ hasText: 'Личное' }).tap();
  await expect(dialog.getByRole('alert')).toHaveText('База данных временно недоступна');
  await expect(personal).not.toBeChecked();

  await dialog.getByRole('button', { name: 'Изменить список' }).tap();
  await expect(page.getByRole('dialog', { name: 'Группы' })).toBeVisible();
  await page.getByRole('dialog', { name: 'Группы' }).getByRole('button', { name: 'Закрыть' }).tap();
  await expect(page.getByRole('dialog', { name: 'Группы' })).toBeHidden();
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/phone-after-groups-manager.png`, scale: 'css' });

  // Пустое состояние: групп нет вовсе.
  api.groups = [];
  api.counts = api.recount();
  hub.append('conversations', { kind: 'group_changed', payload: { group: null, groups: [], counts: api.counts } });
  hub.flush();
  await page.evaluate(() => {
    document.documentElement.style.fontSize = '';
  });
  await resizeViewport(page, { width: 384, height: 800 });
  const emptyRow = page.locator(`[data-session="${withoutGroups}"]`);
  await expect(emptyRow).toBeVisible();
  const emptyDialog = sessionDialog(page, true);
  await actionButton(emptyRow).tap();
  await expect(emptyDialog.locator('[data-root-action="groups"]')).toContainText('Нет групп');
  await emptyDialog.locator('[data-root-action="groups"]').tap();
  await expect(emptyDialog.getByText('Групп пока нет')).toBeVisible();
  await expect(emptyDialog.getByRole('button', { name: 'Изменить список' })).toBeVisible();
  await expectUsable(page, emptyDialog, true);
});

test('phone: ленивый выбор модели в настройках, сохранение один раз, ошибка и откат', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const { ids, api } = await boot(page, {
    openrouter: true,
    rows: [
      {
        title: 'Длинный каталог',
        harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
        model: 'openrouter/acme/chat',
        effort: 'default',
        permission_mode: 'owner',
        groups: [G(1)]
      }
    ],
    groups: [{ name: 'Работа' }]
  });
  const id = ids[0]!;
  api.details.get(id)!.crunch = { enabled: false, resume_text: 'Старый текст' };
  for (const model of [...api.machines.values()][0]!.harnesses[0]!.models) model.efforts = ['default', 'high'];
  await page.setViewportSize({ width: 390, height: 844 });
  const row = await openList(page, id);
  const dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole('button', { name: /^Модель:/ })).toHaveCount(0);

  // Смена настроек без правок и возврат ничего не пишут.
  await dialog.locator('[data-row="settings"]').tap();
  await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
  const modelTrigger = dialog.getByRole('button', { name: 'Модель: Acme Chat' });
  await expect(modelTrigger).toBeVisible({ timeout: 15_000 });
  await expectUsable(page, dialog, true);
  await dialog.getByRole('button', { name: 'Назад' }).tap();
  await expect(dialog.locator('[data-row="settings"]')).toBeVisible();

  await dialog.locator('[data-row="settings"]').tap();
  await expect(modelTrigger).toBeVisible();
  const modelDialog = page.getByRole('dialog', { name: /Модель/ });
  await modelTrigger.focus();
  await page.keyboard.press('Enter');
  await expect(modelDialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(modelDialog).toBeHidden();
  await expect(modelTrigger).toBeFocused();
  await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
  await modelTrigger.tap();
  await expect(modelDialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(modelDialog).toBeHidden();
  await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
  await modelTrigger.tap();
  await expect(modelDialog).toBeVisible();
  const option = modelDialog.locator('button[data-model="openrouter/borealis/coder"]');
  await expect(option).toBeVisible({ timeout: 15_000 });
  await option.tap();
  await expect(modelDialog).toBeHidden();
  await expect.poll(() => api.list.get(id)?.model).toBe('openrouter/borealis/coder');

  // Ошибка усилия: alert и возврат значения.
  let failEffort = true;
  await page.route('**/api/v1/conversations/*/settings', async (route) => {
    if (failEffort) {
      failEffort = false;
      await route.fulfill({
        status: 500,
        headers: { 'X-Server-Time-Ms': String(Date.now()) },
        json: { error: { code: 'db_unavailable', message: 'db_unavailable', scope: 'hub_db', retry: 'safe_same_key', correlation_id: '00000000-0000-4000-8000-0000000000a2' } }
      });
      return;
    }
    await route.fallback();
  });
  const effort = dialog.locator('#sheet-effort');
  await effort.selectOption('high');
  await expect(dialog.getByRole('alert')).toHaveText('База данных временно недоступна');
  await expect(effort).toHaveValue('default');
  await effort.selectOption('high');
  await expect.poll(() => api.list.get(id)?.effort).toBe('high');

  // Автопродолжение и текст: сразу сохраняют с сохранённым текстом, затем правка текста один раз.
  const crunch = dialog.locator('label').filter({ hasText: 'Автопродолжение' }).locator('input[role="switch"]');
  await expect(crunch).not.toBeChecked();
  await dialog.locator('label').filter({ hasText: 'Автопродолжение' }).tap();
  await expect.poll(() => (api.details.get(id)?.crunch as { enabled?: boolean } | undefined)?.enabled).toBe(true);
  const text = dialog.locator('#sheet-resume');
  await expect(text).toHaveValue('Старый текст');
  await text.fill('Новый текст');
  const crunchWrites = await writesSince(page, async () => {
    await text.blur();
    await expect.poll(() => (api.details.get(id)?.crunch as { resume_text?: string } | undefined)?.resume_text).toBe('Новый текст');
  });
  expect(crunchWrites.filter((entry) => entry.endsWith('/crunch'))).toHaveLength(1);
});

test('phone: отказ архива, подтверждение корзины, отмена и тост возврата', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const { ids, api } = await boot(page, {
    rows: [
      { title: 'Занятая кранчем', crunch: { enabled: true } },
      { title: 'Тихая сессия' }
    ]
  });
  const [busy, quiet] = ids as [string, string];
  await page.setViewportSize({ width: 390, height: 844 });
  let row = await openList(page, busy);
  let dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  await dialog.getByRole('button', { name: 'В архив' }).tap();
  await expect(dialog.getByText('Сначала подтвердите: кранч')).toBeVisible();
  const force = dialog.getByRole('button', { name: 'Всё равно архивировать' });
  await expect(force).toBeVisible();
  await expectUsable(page, dialog, true);
  await force.tap();
  await expect(dialog).toBeHidden();
  await expect.poll(() => api.list.get(busy)?.archived).toBe(true);

  row = await openList(page, quiet);
  dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  await dialog.getByRole('button', { name: 'Переместить в корзину' }).tap();
  const confirm = page.getByRole('dialog', { name: 'Переместить сессию в корзину?' });
  await expect(confirm).toBeVisible();
  await expect(confirm).toContainText('Тихая сессия');
  await expectUsable(page, confirm, true);
  await confirm.getByRole('button', { name: 'Отмена' }).tap();
  await expect(confirm).toBeHidden();
  expect(api.list.get(quiet)?.trashed_at ?? null).toBeNull();
  await expect(dialog).toBeVisible();

  await dialog.getByRole('button', { name: 'Переместить в корзину' }).tap();
  const confirmAgain = page.getByRole('dialog', { name: 'Переместить сессию в корзину?' });
  await expect(confirmAgain).toBeVisible();
  await confirmAgain.getByRole('button', { name: 'В корзину' }).tap();
  await expect.poll(() => api.list.get(quiet)?.trashed_at ?? null).not.toBeNull();
  await expect(page.getByRole('status').filter({ hasText: 'Сессия в корзине' })).toBeVisible();
  await page.getByRole('status').filter({ hasText: 'Сессия в корзине' }).getByRole('button', { name: 'Вернуть' }).tap();
  await expect.poll(() => api.list.get(quiet)?.trashed_at ?? null).toBeNull();
});

test('phone: много строк и края экрана не ломают размещение листа', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'phone scenario');
  const rows = Array.from({ length: 18 }, (_, index) => ({
    title: `Проект ${index + 1}`,
    last_activity_at: new Date(NOW - index * 60_000).toISOString()
  }));
  const { ids } = await boot(page, { rows });
  await page.setViewportSize({ width: 360, height: 640 });
  await page.goto('/sessions');
  await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
  const row = page.locator(`[data-session="${ids.at(-1)}"]`);
  await row.scrollIntoViewIfNeeded();
  await expect(row).toBeVisible();
  const dialog = sessionDialog(page, true);
  await actionButton(row).tap();
  await expect(dialog).toBeVisible();
  await expectUsable(page, dialog, true);
  await dialog.locator('[data-row="settings"]').tap();
  await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
  await expectUsable(page, dialog, true);
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/phone-settings-bottom.png`, scale: 'css' });
});

test('desktop: правый клик, клавиатура, видимый фокус, Escape и возврат фокуса', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'desktop Firefox scenario');
  const { ids } = await boot(page, {
    theme: 'dark',
    groups: [{ name: 'Работа' }],
    rows: [{ title: 'Панель проекта', color: 'blue', groups: [G(1)] }]
  });
  const id = ids[0]!;
  await page.setViewportSize({ width: 1280, height: 800 });
  const row = await openList(page, id);
  const dialog = sessionDialog(page, false);
  const trigger = actionButton(row);

  await row.click({ button: 'right' });
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('[data-color-dot]')).toHaveAttribute('data-color', 'blue');
  await expectUsable(page, dialog, false);
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();

  // Клавиатурный вход: фокус уходит внутрь, кольцо видно, Escape возвращает фокус на строку.
  await trigger.focus();
  await page.keyboard.press('Enter');
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole('heading', { name: 'Панель проекта' })).toBeFocused();
  await page.keyboard.press('Tab');
  const focused = await page.evaluate(() => {
    const node = document.activeElement as HTMLElement | null;
    if (!node) return null;
    const style = getComputedStyle(node);
    return {
      label: node.getAttribute('aria-label') || node.textContent?.trim(),
      outlineStyle: style.outlineStyle,
      outlineWidth: parseFloat(style.outlineWidth)
    };
  });
  expect(focused?.label).toBe('Переименовать');
  expect(focused?.outlineStyle).not.toBe('none');
  expect(focused?.outlineWidth).toBeGreaterThanOrEqual(2);

  // Escape в правке названия возвращает фокус на карандаш внутри меню и не сохраняет.
  const renameWrites = await writesSince(page, async () => {
    await page.keyboard.press('Enter');
    const nameInput = dialog.getByRole('textbox', { name: 'Название' });
    await expect(nameInput).toBeFocused();
    await nameInput.fill('Не сохранять');
    await nameInput.press('Escape');
    await expect(dialog.getByRole('button', { name: 'Переименовать' })).toBeFocused();
    expect(await dialog.evaluate((root) => root.contains(document.activeElement))).toBe(true);
    await expect(dialog.getByRole('heading', { name: 'Панель проекта' })).toBeVisible();
    await expect(dialog.getByRole('textbox', { name: 'Название' })).toHaveCount(0);
  });
  expect(renameWrites).toEqual([]);
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(trigger).toBeFocused();

  // Вторая правка с клавиатуры: подстраница и возврат фокуса по Escape.
  await page.keyboard.press('Enter');
  await expect(dialog).toBeVisible();
  const groups = dialog.locator('[data-root-action="groups"]');
  await groups.focus();
  await page.keyboard.press('Enter');
  await expect(dialog.getByRole('heading', { name: 'Группы' })).toBeVisible();
  await expect(dialog.getByRole('button', { name: 'Назад' })).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(dialog.locator('[data-root-action="groups"]')).toBeVisible();
  await expect(dialog.locator('[data-root-action="groups"]')).toBeFocused();
  await expect(dialog).toBeVisible();

  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(trigger).toBeFocused();
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/desktop-list.png` });
});

test('desktop: края списка, изменение размера окна и высоты подстраницы', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'desktop Firefox scenario');
  const rows = Array.from({ length: 16 }, (_, index) => ({
    title: `Проект ${index + 1}`,
    groups: [G(1)],
    last_activity_at: new Date(NOW - index * 60_000).toISOString()
  }));
  const { ids } = await boot(page, {
    theme: 'dark',
    groups: [{ name: 'Работа' }],
    rows
  });
  await page.setViewportSize({ width: 1280, height: 760 });
  await page.goto('/sessions');
  await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
  const dialog = sessionDialog(page, false);
  const pane = page.locator('.list').first();
  const expectInsidePane = async () => {
    const box = await dialog.boundingBox();
    const paneBox = await pane.boundingBox();
    expect(box).not.toBeNull();
    expect(paneBox).not.toBeNull();
    expect(box!.y).toBeGreaterThanOrEqual(paneBox!.y - 1);
    expect(box!.y + box!.height).toBeLessThanOrEqual(paneBox!.y + paneBox!.height + 1);
    expect(box!.x).toBeGreaterThanOrEqual(paneBox!.x - 1);
    expect(box!.x + box!.width).toBeLessThanOrEqual(paneBox!.x + paneBox!.width + 1);
  };

  // Нижняя строка: окно раскрывается в пределах списка, затем уменьшаем окно и раскрываем высокие настройки.
  const lower = page.locator(`[data-session="${ids.at(-1)}"]`);
  await lower.scrollIntoViewIfNeeded();
  await actionButton(lower).click();
  await expect(dialog).toBeVisible();
  await expectInsidePane();
  await expectHeaderVisible(dialog);
  await expectUsable(page, dialog, false);
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/desktop-root-bottom.png` });

  await resizeViewport(page, { width: 1280, height: 540 });
  await expectInsidePane();
  await expectHeaderVisible(dialog);
  await expectUsable(page, dialog, false);
  await dialog.locator('[data-root-action="settings"]').click();
  await expect(dialog.getByRole('heading', { name: 'Настройки сессии' })).toBeVisible();
  await expectInsidePane();
  await expectHeaderVisible(dialog);
  await expectUsable(page, dialog, false);
  await page.screenshot({ path: `${SHOTS}/desktop-settings-detail.png` });
  await dialog.getByRole('button', { name: 'Назад' }).click();
  await dialog.getByRole('button', { name: 'Закрыть' }).click();
  await expect(dialog).toBeHidden();

  // Верхняя строка: окно не уезжает за верхний край.
  await page.locator('.scroll').first().evaluate((node) => {
    node.scrollTop = 0;
  });
  const top = page.locator(`[data-session="${ids[0]}"]`);
  await expect(top).toBeVisible();
  await actionButton(top).click();
  await expect(dialog).toBeVisible();
  await expectInsidePane();
  await expectUsable(page, dialog, false);
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/desktop-root.png` });
});

test('desktop: ожидающая копия и обычная строка — свой якорь, повторное нажатие, фокус и края списка', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'desktop Firefox scenario');
  const since = new Date(NOW).toISOString();
  const rows = [
    {
      title: 'Ждущая сессия',
      activity: { state: 'waiting_for_user', evidence: { question: 'Выбрать вариант' }, since }
    },
    ...Array.from({ length: 14 }, (_, index) => ({ title: `Обычная строка ${index + 1}` }))
  ];
  const { ids } = await boot(page, { theme: 'dark', rows });
  const waitingId = ids[0]!;
  const otherId = ids[1]!;
  await page.setViewportSize({ width: 1450, height: 1030 });
  await page.goto('/sessions');
  await expect(page.locator('[data-list-ready]')).toBeVisible({ timeout: 15_000 });
  const waiting = page.locator(`[data-waiting="${waitingId}"]`);
  const main = page.locator(`[data-session="${waitingId}"]`);
  const other = page.locator(`[data-session="${otherId}"]`);
  await expect(waiting).toBeVisible();
  await expect(main).toBeVisible();
  await expect(other).toBeVisible();
  const waitingBox = (await waiting.boundingBox())!;
  const mainBox = (await main.boundingBox())!;
  expect(waitingBox.y).toBeLessThan(mainBox.y);
  const dialog = sessionDialog(page, false);
  const waitTrigger = actionButton(waiting);
  const mainTrigger = actionButton(main);
  const otherTrigger = actionButton(other);
  const list = page.locator('.list').first();
  const listBox = (await list.boundingBox())!;
  const insideList = async () => {
    const box = await dialog.boundingBox();
    expect(box).not.toBeNull();
    expect(box!.y).toBeGreaterThanOrEqual(listBox.y - 1);
    expect(box!.y + box!.height).toBeLessThanOrEqual(listBox.y + listBox.height + 1);
    expect(box!.x).toBeGreaterThanOrEqual(listBox.x - 1);
    expect(box!.x + box!.width).toBeLessThanOrEqual(listBox.x + listBox.width + 1);
  };

  // Клик по ожидающей копии ставит окно под ней, а не под обычной строкой с тем же id.
  await waitTrigger.click();
  await expect(dialog).toBeVisible();
  const firstPop = (await dialog.boundingBox())!;
  if (waitingBox.y + waitingBox.height + firstPop.height < listBox.y + listBox.height) {
    expect(Math.abs(firstPop.y - (waitingBox.y + waitingBox.height))).toBeLessThan(3);
  }
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: `${SHOTS}/desktop-waiting.png` });
  await insideList();
  await expectUsable(page, dialog, false);

  // Та же кнопка закрывает меню, а не закрывает снаружи и открывает заново.
  await waitTrigger.click();
  await expect(dialog).toBeHidden();

  // Обычная строка открывается у себя и закрывается тем же нажатием.
  await mainTrigger.click();
  await expect(dialog).toBeVisible();
  await insideList();
  await mainTrigger.click();
  await expect(dialog).toBeHidden();

  // Клавиатура и правый клик возвращают фокус на триггер именно этой строки.
  await waitTrigger.focus();
  await page.keyboard.press('Enter');
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(waitTrigger).toBeFocused();
  await expect(mainTrigger).not.toBeFocused();

  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await waiting.click({ button: 'right' });
  await expect(dialog).toBeVisible();
  const contextPop = (await dialog.boundingBox())!;
  if (waitingBox.y + waitingBox.height + contextPop.height < listBox.y + listBox.height) {
    expect(Math.abs(contextPop.y - (waitingBox.y + waitingBox.height))).toBeLessThan(3);
  }
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(waitTrigger).toBeFocused();

  await mainTrigger.click();
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(mainTrigger).toBeFocused();

  // Якорь вне списка и отсоединённая строка не уводят окно за границы списка.
  const last = page.locator(`[data-session="${ids.at(-1)}"]`);
  await last.scrollIntoViewIfNeeded();
  await actionButton(last).click();
  await expect(dialog).toBeVisible();
  await page.locator('.scroll').first().evaluate((node) => {
    node.scrollTop = 0;
  });
  await expect.poll(async () => {
    const box = await dialog.boundingBox();
    return box ? box.y >= listBox.y - 1 && box.y + box.height <= listBox.y + listBox.height + 1 : false;
  }).toBe(true);
  await waiting.evaluate((node) => node.remove());
  await page.setViewportSize({ width: 1450, height: 900 });
  await expect(page.locator('.shell')).toHaveAttribute('data-layout', 'desktop');
  await expect.poll(async () => {
    const box = await dialog.boundingBox();
    const pane = await list.boundingBox();
    return Boolean(box && pane && box.y >= pane.y - 1 && box.y + box.height <= pane.y + pane.height + 1);
  }).toBe(true);
  await void otherTrigger;
});
