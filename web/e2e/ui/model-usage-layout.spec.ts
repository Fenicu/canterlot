import { writeFile } from 'node:fs/promises';
import type { Locator, Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedMockupSessions } from '../../testing/fixtures/mockup-sessions';
import { expect, resizeViewport, test } from './fixtures';

// В проекте phone нужен тот же рабочий стол, что и в Firefox, до первого сужения окна.
test.use({
  viewport: { width: 1440, height: 900 }, isMobile: false, hasTouch: false, deviceScaleFactor: 1,
  reducedMotion: 'reduce', serviceWorkers: 'block'
});

function row(model: string, input: bigint, output: bigint, read = 0n, write = 0n) {
  return {
    model, input_tokens: String(input), output_tokens: String(output),
    cache_read_tokens: String(read), cache_write_tokens: String(write)
  };
}

const original = row('example/model', 190_000_000_000n, 173_900_000_000n, 4_600_000_000n);
const boundary = row('example/model', 999_949_999n, 0n, 1n);
const longName = 'МодельСОченьДлиннымИдентификаторомДляПроверкиПереносаБезПробелов';
const huge = row(`example/${longName}`, 194_600_000_000_000_003n, 0n, 11n, 7n);
const other = row('example/other', 0n, 173_900_000_000_000_005n);
const summary = (page: Page) => page.getByRole('region', { name: 'Итоги за период' });
const rating = (page: Page) => page.getByRole('list', { name: 'Модели по убыванию выбранной меры' });
const cache = (page: Page) => page.getByRole('switch', { name: 'С кэшем' });

async function openUsage(page: Page, theme: string, scale: number, models = [original]) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  await installChatRoutes(page, hub, api, seedMockupSessions(api).pinned);
  const requests: string[][] = [];
  await page.route(/\/api\/v1\/model-usage(?:\?|$)/, async (route) => {
    const url = new URL(route.request().url());
    requests.push([...url.searchParams.keys()].sort());
    await route.fulfill({ json: { models: url.search ? [boundary] : models, has_undated_usage: false } });
  });
  await page.addInitScript((value) => localStorage.setItem('canterlot.theme', value), theme);
  await page.goto('/sessions');
  await page.getByRole('button', { name: 'Ещё' }).first().click();
  await page.getByRole('menuitem', { name: 'Использование моделей' }).click();
  await expect(page.getByRole('heading', { name: 'Использование моделей' })).toBeVisible();
  await expect(page.getByRole('radio', { name: 'Всё время' })).toBeChecked();
  await expect(cache(page)).toBeChecked();
  await expect(rating(page).getByRole('button')).toHaveCount(models.length);
  expect(requests).toEqual([[]]);
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
  await page.evaluate((percent) => { document.documentElement.style.fontSize = `${percent}%`; }, scale);
  return requests;
}

// Колонка может быть уже своего текста. Измеряем каждый фрагмент, включая отдельные
// узлы единиц и строки перенесённого числа, с учётом отсечения всеми предками.
async function fragments(scope: Locator, text: string) {
  return scope.getByText(text, { exact: true }).evaluate((element, label) => {
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    const boxes = [];
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (!node.textContent?.trim()) continue;
      const parent = node.parentElement!;
      const range = document.createRange();
      // В точных итогах перенос допустим между тройками, но не внутри них.
      if (parent.closest('dd')) {
        for (const match of node.textContent.matchAll(/\d+/g)) {
          range.setStart(node, match.index);
          range.setEnd(node, match.index + match[0].length);
          if (range.getClientRects().length > 1) throw new Error(`Broken digit group: ${label}`);
        }
      }
      range.selectNodeContents(node);
      const rects = [...range.getClientRects()].filter((r) => r.width > 0 && r.height > 0);
      if (!rects.length) throw new Error(`Missing text fragment: ${label}`);
      for (const { left, right, top, bottom } of rects) {
        let clipped = left < 0 || right > document.documentElement.clientWidth;
        // Корневой html с фиксированной оболочкой имеет нулевую высоту; его окно проверяется отдельно.
        for (let el: HTMLElement | null = parent; el && el !== document.documentElement; el = el.parentElement) {
          const css = getComputedStyle(el);
          const box = el.getBoundingClientRect();
          if (css.visibility !== 'visible' || Number(css.opacity) === 0 || css.clipPath !== 'none') clipped = true;
          if (css.overflowX !== 'visible' && (left < box.left - 0.5 || right > box.right + 0.5)) clipped = true;
          if (['clip', 'hidden'].includes(css.overflowY) && (top < box.top - 0.5 || bottom > box.bottom + 0.5)) clipped = true;
        }
        boxes.push({ label, left, right, top, bottom, clipped, size: parseFloat(getComputedStyle(parent).fontSize) });
      }
    }
    if (!boxes.length) throw new Error(`Empty text: ${label}`);
    return boxes;
  }, text);
}

type Box = Awaited<ReturnType<typeof fragments>>[number];

function collisions(boxes: Box[]) {
  return boxes.flatMap((a, i) => boxes.slice(i + 1).filter((b) =>
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
  ).map((b) => `${a.label} / ${b.label}`));
}

async function settled(page: Page) {
  return summary(page).evaluate(async (region) => {
    // Принудительный расчёт после смены данных запускает загрузку новых начертаний.
    region.getBoundingClientRect();
    await document.fonts.ready;
    const root = document.documentElement;
    const { left, right, top, bottom } = region.getBoundingClientRect();
    let overflow = root.scrollWidth - root.clientWidth;
    for (let el = region.parentElement; el; el = el.parentElement) {
      if (getComputedStyle(el).overflowX !== 'visible') overflow = Math.max(overflow, el.scrollWidth - el.clientWidth);
    }
    return {
      left, right, top, bottom, overflow, viewport: root.clientWidth, height: root.clientHeight,
      width: region.parentElement!.getBoundingClientRect().width, rem: parseFloat(getComputedStyle(root).fontSize)
    };
  });
}

async function measure(page: Page, name: string, input: string, output: string, total: string, count = '1 модель') {
  const region = summary(page);
  await expect(region.getByText(input, { exact: true })).toBeVisible();
  const area = await settled(page);
  const groups = await Promise.all([
    fragments(region, 'Вход'), fragments(region, 'Выход'), fragments(region, input), fragments(region, output),
    fragments(region, 'Итоги'), fragments(region, `Всего токенов: ${total} · ${count}`), fragments(region, 'Точные значения')
  ]);
  const boxes = groups.flat();
  const [inLabel, outLabel, incoming, outgoing] = groups;
  const left = (items: Box[]) => Math.min(...items.map((b) => b.left));
  const right = (items: Box[]) => Math.max(...items.map((b) => b.right));
  const top = (items: Box[]) => Math.min(...items.map((b) => b.top));
  const bottom = (items: Box[]) => Math.max(...items.map((b) => b.bottom));
  const vertical = top(outgoing) >= bottom(incoming);
  const first = [...inLabel, ...incoming];
  const second = [...outLabel, ...outgoing];
  const gap = vertical ? top(outgoing) - bottom(incoming) : left(outgoing) - right(incoming);
  const groupGap = vertical ? top(second) - bottom(first) : left(second) - right(first);
  const errors: string[] = [];
  if (gap < 4) errors.push(`${name}: ${vertical ? 'vertical' : 'horizontal'} gap ${gap} CSS px, expected >= 4`);
  if (groupGap < 4 && groupGap !== gap) errors.push(`${name}: gap including labels ${groupGap} CSS px, expected >= 4`);
  if (area.overflow || boxes.some((b) => b.clipped || b.left < area.left || b.right > area.right || b.top < area.top || b.bottom > area.bottom)) {
    errors.push(`${name}: clipped or overflowing text`);
  }
  // Нижняя граница — исходный размер в том же пространстве, а не размер уже уменьшенной ячейки.
  const size = Math.min(1.5 * area.rem, Math.max(0.8125 * area.rem, area.width * 0.048));
  for (const value of [incoming, outgoing, inLabel, outLabel]) {
    const minimum = value === incoming || value === outgoing ? size : 0.75 * area.rem;
    if (value.some((b) => b.size < minimum - 0.05 || b.top >= value[0]!.bottom)) {
      errors.push(`${name}: shrunk or split ${value[0]!.label}`);
    }
  }
  errors.push(...collisions(boxes).map((pair) => `${name}: overlap ${pair}`));
  await writeFile(test.info().outputPath(`${name}.json`), JSON.stringify({ area, boxes, vertical, gap, groupGap, errors }, null, 2));
  await page.screenshot({ path: test.info().outputPath(`${name}.png`), animations: 'disabled', scale: 'css' });
  return { area, errors, vertical };
}

async function constrain(page: Page, width: string) {
  await rating(page).evaluate((list, value) => { list.parentElement!.style.maxWidth = value; }, width);
  if (width) expect(await rating(page).evaluate((list) => list.getBoundingClientRect().width)).toBeCloseTo(parseFloat(width), 1);
}

async function checkRow(button: Locator, name: string, input: string, output: string) {
  const boxes = (await Promise.all([name, input, output].map((text) => fragments(button, text)))).flat();
  expect(boxes.filter((b) => b.clipped)).toEqual([]);
  expect(collisions(boxes)).toEqual([]);
}

async function exactLabels(page: Page, input: string, output: string) {
  for (const text of [`Вход, точно: ${input} токенов.`, `Выход, точно: ${output} токенов.`]) {
    const label = summary(page).getByText(text, { exact: true });
    await expect(label).toBeVisible();
    expect(await label.evaluate((el) => !!el.closest('[aria-hidden="true"], [inert]'))).toBe(false);
  }
}

for (const theme of ['dark', 'light']) {
  for (const scale of [100, 125]) {
    test(`Итоги с кэшем: рабочий стол, граница 40rem и телефон, ${theme} ${scale}%`, async ({ page }) => {
      const requests = await openUsage(page, theme, scale);
      const head = rating(page).getByRole('button', { name: 'Model Вход 194 600 000 000 Выход 173 900 000 000' });
      await expect(head).toBeVisible();
      await exactLabels(page, '194 600 000 000', '173 900 000 000');
      const errors: string[] = [];
      const sample = async (name: string) => {
        const result = await measure(page, name, '194,6 млрд', '173,9 млрд', '368,5 млрд');
        errors.push(...result.errors);
        await checkRow(head, 'Model', '194,6 млрд', '173,9 млрд');
        return result.area;
      };
      const desktop = await sample('desktop');
      expect([desktop.viewport, desktop.height]).toEqual([1440, 900]);
      expect(desktop.rem).toBe(16 * scale / 100);
      // Сужаем область отчёта, а не само окно: у оболочки свои пороги и боковая панель.
      for (const delta of [-1, 0, 1]) {
        const target = 40 * desktop.rem + delta;
        await constrain(page, `${target}px`);
        await sample(`threshold-${target}`);
      }
      await constrain(page, '');
      for (const width of [412, 360]) {
        await resizeViewport(page, { width, height: 900 });
        await sample(`phone-${width}`);
      }
      await cache(page).press('Space');
      await expect(cache(page)).not.toBeChecked();
      errors.push(...(await measure(page, 'uncached', '190 млрд', '173,9 млрд', '363,9 млрд')).errors);
      await page.getByRole('radiogroup', { name: 'Период' }).getByText('Сегодня').click();
      errors.push(...(await measure(page, 'below', '999,9 млн', '0', '999,9 млн')).errors);
      await cache(page).press('Space');
      errors.push(...(await measure(page, 'rounded', '1 млрд', '0', '1 млрд')).errors);
      await exactLabels(page, '999 950 000', '0');
      await resizeViewport(page, { width: 1440, height: 900 });
      await page.getByRole('radiogroup', { name: 'Период' }).getByText('Всё время').click();
      await sample('restored');
      expect(requests).toEqual([[], ['from', 'to'], []]);
      expect(errors).toEqual([]);
    });
  }
}

async function expand(button: Locator, expanded: boolean) {
  await button.press('Enter');
  await expect(button).toHaveAttribute('aria-expanded', String(expanded));
  await expect(button).toBeFocused();
}

async function exact(scope: Locator, labels: string[], values: string[]) {
  await expect(scope.locator('dt')).toHaveText(labels);
  await expect(scope.locator('dd')).toHaveText(values);
  const boxes = (await Promise.all([...labels, ...values].map((text) => fragments(scope, text)))).flat();
  expect(boxes.filter((b) => b.clipped)).toEqual([]);
  expect(collisions(boxes)).toEqual([]);
}

for (const theme of ['light', 'dark']) {
  test(`Точные итоги за 2^53 и длинный id при переносе, ${theme}`, async ({ page }) => {
    const requests = await openUsage(page, theme, 125, [huge, other]);
    const list = rating(page);
    const first = list.getByRole('button', { name: `${longName} Вход 194 600 000 000 000 021 Выход 0` });
    const second = list.getByRole('button', { name: 'Other Вход 0 Выход 173 900 000 000 000 005' });
    await expect(first).toBeVisible();
    await expect(second).toBeVisible();
    const errors: string[] = [];
    for (const width of [1440, 412, 360]) {
      await resizeViewport(page, { width, height: 900 });
      const result = await measure(page, `long-${width}`, '194,6 квадрлн', '173,9 квадрлн', '368,5 квадрлн', '2 модели');
      errors.push(...result.errors);
      await checkRow(first, longName, '194,6 квадрлн', '0');
      await checkRow(second, 'Other', '0', '173,9 квадрлн');
    }
    // В панели, где помещается одна величина, но не две, проверяем зазор именно по вертикали.
    await resizeViewport(page, { width: 1440, height: 900 });
    await constrain(page, '218px');
    const narrow = await measure(page, 'reflow', '194,6 квадрлн', '173,9 квадрлн', '368,5 квадрлн', '2 модели');
    errors.push(...narrow.errors);
    if (!narrow.vertical) errors.push('Expected vertical reflow');
    await constrain(page, '');
    await resizeViewport(page, { width: 360, height: 900 });
    await exactLabels(page, '194 600 000 000 000 021', '173 900 000 000 000 005');
    const totals = summary(page);
    const toggle = totals.getByRole('button', { name: 'Точные значения' });
    await expand(toggle, true);
    await exact(totals.locator('dl'), ['Вход (с кэшем)', 'Выход', 'Всего'],
      ['194 600 000 000 000 021', '173 900 000 000 000 005', '368 500 000 000 000 026']);
    await page.screenshot({ path: test.info().outputPath('exact.png'), scale: 'css' });
    await expand(toggle, false);
    await expect(totals.locator('dl')).toBeHidden();
    await expand(first, true);
    await exact(list.locator('dl'), ['Вход без кэша', 'Чтение кэша', 'Запись в кэш', 'Выход'],
      ['194 600 000 000 000 003', '11', '7', '0']);
    const id = list.getByText(huge.model, { exact: true });
    await id.scrollIntoViewIfNeeded();
    expect((await fragments(list, huge.model)).some((b) => b.clipped)).toBe(false);
    await page.screenshot({ path: test.info().outputPath('row.png'), scale: 'css' });
    await expand(first, false);
    const sort = page.getByRole('combobox', { name: 'Сортировка' });
    for (const option of ['output', 'input']) {
      await sort.selectOption(option);
      await expect(list.getByRole('button').first()).toContainText(option === 'output' ? 'Other' : longName);
    }
    expect(requests).toEqual([[]]);
    expect(errors).toEqual([]);
  });
}
