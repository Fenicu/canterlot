import type { Page } from '@playwright/test';
import type { FakeHubApi } from '../../testing/fake-hub';
import { bootSecondary } from './secondary-fixture';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const GROUPS = [
  { title: 'Агенты и расходы', ids: ['limits', 'routing', 'cloud'] },
  { title: 'Автоматизация и память', ids: ['schedules', 'memory'] },
  { title: 'Интерфейс', ids: ['appearance', 'input', 'home'] },
  { title: 'Приложение и доступ', ids: ['security', 'app', 'updates'] }
];
const ALL_IDS = GROUPS.flatMap((group) => group.ids);

async function bootSettings(page: Page, path = '/settings', patch?: (api: FakeHubApi) => void) {
  const booted = await bootSecondary(page, path, (api) => {
    api.hubRelease = {
      ...api.hubRelease,
      current: '1.75.1',
      latest: { version: '1.76.0', published_at: '2026-12-14T10:00:00.000Z', notes_markdown: '- обновление' }
    };
    patch?.(api);
  });
  await expect(page.locator('[data-layout]')).toBeVisible();
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-secondary-ready', '');
  return booted;
}

function nav(page: Page) {
  return page.getByRole('navigation', { name: 'Разделы настроек' });
}

function searchBox(page: Page) {
  return page.getByRole('searchbox', { name: 'Найти настройку' });
}

function categories(page: Page) {
  return nav(page).locator('a[data-category]');
}

async function visibleIds(page: Page): Promise<string[]> {
  return categories(page).evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-category') ?? ''));
}

async function groupHeadings(page: Page): Promise<string[]> {
  return nav(page).getByRole('heading').evaluateAll((nodes) => nodes.map((node) => (node.textContent ?? '').trim()));
}

test('группы разделов показывают все 11 разделов ровно один раз в утверждённом порядке', async ({ page }, testInfo) => {
  const desktop = testInfo.project.name === 'desktop';
  await bootSettings(page);
  await expect(page.locator('[data-category="app"] [role="img"][aria-label="Есть обновление"]')).toBeVisible();

  await expect(categories(page)).toHaveCount(11);
  expect(await visibleIds(page)).toEqual(ALL_IDS);
  expect(new Set(await visibleIds(page)).size).toBe(11);
  await expect(nav(page).locator('[data-settings-group]')).toHaveCount(4);
  await expect(nav(page).locator('[data-settings-card]')).toHaveCount(4);
  expect(await nav(page).locator('[data-settings-group]').evaluateAll((nodes) => nodes.map((node) => ({
    title: (node.querySelector('h3')?.textContent ?? '').trim(),
    ids: [...node.querySelectorAll('a[data-category]')].map((link) => link.getAttribute('data-category'))
  })))).toEqual(GROUPS);
  await expect(nav(page).getByRole('heading')).toHaveText(GROUPS.map((group) => group.title));
  expect(await nav(page).getByRole('heading').evaluateAll((nodes) => nodes.map((node) => node.tagName))).toEqual(['H3', 'H3', 'H3', 'H3']);
  await expect(nav(page).locator('h3 a, h3 button, h3 [role="link"], h3 [role="button"]')).toHaveCount(0);

  const rows = await categories(page).evaluateAll((nodes) => nodes.map((node) => ({
    id: node.getAttribute('data-category'),
    href: node.getAttribute('href'),
    title: (node.querySelector('.cat-title')?.textContent ?? '').trim(),
    hint: (node.querySelector('.cat-hint')?.textContent ?? '').trim(),
    icon: Boolean(node.querySelector('svg')),
    chevron: Boolean(node.querySelector('.chevron')),
    current: node.getAttribute('aria-current')
  })));
  for (const row of rows) {
    expect(row.title, row.id ?? '').not.toBe('');
    expect(row.hint, row.id ?? '').not.toBe('');
    expect(row.icon, row.id ?? '').toBe(true);
    expect(row.href).toBe(`/settings?c=${row.id}`);
    if (desktop) {
      expect(row.current, row.id ?? '').toBe(row.id === 'appearance' ? 'page' : null);
      expect(row.chevron, row.id ?? '').toBe(false);
    } else {
      expect(row.current, row.id ?? '').toBeNull();
      expect(row.chevron, row.id ?? '').toBe(true);
    }
  }

  const box = (await searchBox(page).boundingBox())!;
  const navBox = (await nav(page).boundingBox())!;
  expect(box.y + box.height, 'поиск должен стоять над списком разделов').toBeLessThanOrEqual(navBox.y + 1);
  await expect(page.getByRole('button', { name: 'Сменить тему' })).toBeVisible();
  if (!desktop) {
    await expect(page.locator('.foot')).toContainText('Canterlot');
    await expect(page.locator('.foot')).toContainText('owner');
  }
});

test('поиск находит вложенные действия, показывает контекст, очищается и не оставляет пустых заголовков', async ({ page }) => {
  await bootSettings(page);
  const input = searchBox(page);
  await expect(input).toBeVisible();
  await expect(page.locator('[data-category="app"] [role="img"][aria-label="Есть обновление"]')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Очистить поиск' })).toHaveCount(0);

  const urlBefore = page.url();
  const historyBefore = await page.evaluate(() => history.length);
  const storageBefore = await page.evaluate(() => JSON.stringify({
    local: Object.entries(localStorage),
    session: Object.entries(sessionStorage)
  }));
  const requests: string[] = [];
  page.on('request', (request) => requests.push(`${request.method()} ${request.url()}`));

  await input.fill('белый список');
  expect(await visibleIds(page)).toEqual(['limits']);
  expect(await groupHeadings(page)).toEqual(['Агенты и расходы']);
  const limits = nav(page).locator('[data-category="limits"]');
  await expect(limits).toBeVisible();
  await expect(limits).toContainText('белый список');
  await expect(limits.locator('.cat-match')).toBeVisible();

  await input.fill('cron');
  expect(await visibleIds(page)).toEqual(['schedules']);
  expect(await groupHeadings(page)).toEqual(['Автоматизация и память']);
  await expect(nav(page).locator('[data-category="schedules"]')).toContainText('cron');

  await input.fill('версия');
  expect(await visibleIds(page)).toContain('app');
  expect(await groupHeadings(page)).toEqual(['Приложение и доступ']);
  await expect(nav(page).locator('[data-category="app"]')).toContainText('версия приложения');

  for (const [query, expected] of [
    ['оплата', 'limits'],
    ['подсказки', 'input'],
    ['маршрутизация', 'routing'],
    ['бюджет', 'cloud']
  ] as const) {
    await input.fill(query);
    expect(await visibleIds(page), query).toContain(expected);
    expect((await groupHeadings(page)).length, query).toBeGreaterThan(0);
  }

  await input.fill('модели');
  expect(await visibleIds(page)).toEqual(['routing', 'updates']);
  expect(await groupHeadings(page)).toEqual(['Агенты и расходы', 'Приложение и доступ']);

  await input.fill('  ТЁМНАЯ   ТЕМА ');
  expect(await visibleIds(page)).toEqual(['appearance']);
  expect(await groupHeadings(page)).toEqual(['Интерфейс']);

  await input.fill('owner');
  await expect(categories(page)).toHaveCount(0);
  await expect(nav(page).getByRole('heading')).toHaveCount(0);
  await expect(page.getByText('Ничего не найдено')).toBeVisible();
  await input.fill('workstation');
  await expect(categories(page)).toHaveCount(0);
  await expect(page.getByText('Ничего не найдено')).toBeVisible();

  await input.fill('zzzzzz');
  await expect(categories(page)).toHaveCount(0);
  await expect(nav(page).getByRole('heading')).toHaveCount(0);
  await expect(nav(page).locator('[data-settings-group]')).toHaveCount(0);
  await expect(page.getByRole('status').filter({ hasText: 'Ничего не найдено' })).toBeVisible();
  const clear = nav(page).getByRole('button', { name: 'Очистить поиск' });
  await expect(clear).toBeVisible();

  expect(page.url()).toBe(urlBefore);
  expect(new URL(page.url()).search).toBe('');
  expect(await page.evaluate(() => history.length)).toBe(historyBefore);
  expect(await page.evaluate(() => JSON.stringify({
    local: Object.entries(localStorage),
    session: Object.entries(sessionStorage)
  }))).toBe(storageBefore);
  expect(requests, 'поиск не должен ходить в сеть').toEqual([]);

  await clear.click();
  await expect(input).toHaveValue('');
  await expect(categories(page)).toHaveCount(11);
  expect(await visibleIds(page)).toEqual(ALL_IDS);
  expect(await groupHeadings(page)).toEqual(GROUPS.map((group) => group.title));

  await input.fill('cron');
  await input.press('Escape');
  await expect(input).toHaveValue('');
  await expect(categories(page)).toHaveCount(11);
  expect(await groupHeadings(page)).toEqual(GROUPS.map((group) => group.title));
  await expect(page.getByRole('button', { name: 'Очистить поиск' })).toHaveCount(0);
});

test('результат поиска открывается с клавиатуры и сбрасывает фильтр после перехода', async ({ page }, testInfo) => {
  const desktop = testInfo.project.name === 'desktop';
  await bootSettings(page);
  const input = searchBox(page);
  await input.fill('cron');
  await input.focus();
  await page.keyboard.press('Tab');
  await expect(page.getByRole('button', { name: 'Очистить поиск' })).toBeFocused();
  await page.keyboard.press('Tab');
  const schedules = nav(page).locator('[data-category="schedules"]');
  await expect(schedules).toBeFocused();
  await page.keyboard.press('Enter');

  await expect(page).toHaveURL(/\/settings\?c=schedules$/);
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'schedules');
  await expect(page.locator('[data-settings-pane="schedules"]')).toBeVisible();
  if (desktop) {
    await expect(nav(page).locator('[data-category="schedules"]')).toHaveAttribute('aria-current', 'page');
    await expect(searchBox(page)).toHaveValue('');
    await expect(categories(page)).toHaveCount(11);
  } else {
    await expect(searchBox(page)).toHaveCount(0);
    await page.getByRole('link', { name: 'К настройкам' }).click();
    await expect(page).toHaveURL(/\/settings$/);
    await expect(searchBox(page)).toHaveValue('');
    await expect(categories(page)).toHaveCount(11);
    await expect(nav(page).getByRole('heading')).toHaveText(GROUPS.map((group) => group.title));
  }
});

test('на столе поиск не трогает открытую панель, правку формы и активный раздел', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'Сценарий открытой панели на столе');
  const booted = await bootSettings(page, '/settings?c=limits');
  const pane = page.locator('[data-settings-pane="limits"]');
  await expect(pane).toBeVisible();
  const field = pane.locator('[data-limit-settings] input').first();
  await expect(field).toBeVisible();
  await field.fill('33');
  await expect(field).toHaveValue('33');
  const save = pane.locator('[data-limit-settings]').getByRole('button', { name: 'Сохранить', exact: true });
  await expect(save).toBeEnabled();
  await field.evaluate((element) => { (element as HTMLElement).dataset.probe = 'kept'; });

  const mutations: string[] = [];
  page.on('request', (request) => {
    if (request.method() !== 'GET' && request.method() !== 'HEAD') mutations.push(`${request.method()} ${request.url()}`);
  });

  const input = searchBox(page);
  await input.fill('cron');
  expect(await visibleIds(page)).toEqual(['schedules']);
  expect(await groupHeadings(page)).toEqual(['Автоматизация и память']);
  await expect(pane).toBeVisible();
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'limits');
  await expect(page).toHaveURL(/\/settings\?c=limits$/);
  await expect(field).toHaveValue('33');
  expect(await field.evaluate((element) => (element as HTMLElement).dataset.probe)).toBe('kept');
  await expect(save).toBeEnabled();
  await expect(nav(page).locator('[data-category="schedules"]')).toBeVisible();
  await expect(nav(page).locator('[data-category="limits"]')).toHaveCount(0);

  await input.fill('белый список');
  expect(await visibleIds(page)).toEqual(['limits']);
  await expect(nav(page).locator('[data-category="limits"]')).toHaveAttribute('aria-current', 'page');
  await expect(pane).toBeVisible();
  await expect(field).toHaveValue('33');
  expect(await field.evaluate((element) => (element as HTMLElement).dataset.probe)).toBe('kept');
  await expect(save).toBeEnabled();

  await page.getByRole('button', { name: 'Очистить поиск' }).click();
  await expect(input).toHaveValue('');
  await expect(categories(page)).toHaveCount(11);
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'limits');
  await expect(field).toHaveValue('33');
  expect(await field.evaluate((element) => (element as HTMLElement).dataset.probe)).toBe('kept');
  await expect(save).toBeEnabled();

  expect(mutations, 'поиск не должен отправлять изменения').toEqual([]);
  expect(booted.api.limitSettingsKeys).toEqual([]);
});

test('телефон: список, поиск, открытый раздел, Back и прямые ссылки', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'Сценарий телефона');
  await bootSettings(page);
  const input = searchBox(page);
  await input.fill('оплата');
  expect(await visibleIds(page)).toEqual(['limits']);
  await nav(page).locator('[data-category="limits"]').click();
  await expect(page).toHaveURL(/\/settings\?c=limits$/);
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'limits');
  await expect(page.locator('[data-settings-pane="limits"]')).toBeVisible();
  await expect(page.locator('[data-limit-settings] input').first()).toBeVisible();

  await page.getByRole('link', { name: 'К настройкам' }).click();
  await expect(page).toHaveURL(/\/settings$/);
  await expect(input).toHaveValue('');
  await expect(categories(page)).toHaveCount(11);
  await expect(nav(page).getByRole('heading')).toHaveText(GROUPS.map((group) => group.title));
  await expect(page.locator('[data-category="app"] [role="img"][aria-label="Есть обновление"]')).toBeVisible();

  await page.goto('/settings?c=schedules');
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'schedules');
  await expect(page.locator('[data-schedules]')).toBeVisible();
  await page.reload();
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'schedules');
  await expect(page.locator('[data-schedules]')).toBeVisible();
  await page.getByRole('link', { name: 'К настройкам' }).click();
  await expect(page).toHaveURL(/\/settings$/);
  await expect(searchBox(page)).toHaveValue('');
  await expect(categories(page)).toHaveCount(11);

  await page.goto('/settings?c=unknown');
  await expect(page.locator('main[data-settings]')).toHaveAttribute('data-settings', 'index');
  await expect(page.locator('[data-settings-pane]')).toHaveCount(0);
  await expect(categories(page)).toHaveCount(11);
  await expect(nav(page).getByRole('heading')).toHaveText(GROUPS.map((group) => group.title));
});
