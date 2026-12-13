import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedMockupSessions } from '../../testing/fixtures/mockup-sessions';
import type { ModelUsageReport, ModelUsageRow } from '../../src/lib/screens/model-usage/model.js';
import { expect, test, resizeViewport } from './fixtures';

// Владелец смотрит расход с телефона и со стола; пояс устройства нарочно не UTC,
// чтобы полуночи периода проверялись по местному времени, а не по UTC.
const TZ = 'Asia/Kolkata';
const OUT = resolve(import.meta.dirname, '../../../.superpowers/screenshots/task204');

test.use({ timezoneId: TZ, reducedMotion: 'reduce' });

function usageRow(model: string, input: string, output: string, cacheRead = '0', cacheWrite = '0'): ModelUsageRow {
  return {
    model,
    input_tokens: input,
    output_tokens: output,
    cache_read_tokens: cacheRead,
    cache_write_tokens: cacheWrite
  };
}

function reportOf(models: ModelUsageRow[], hasUndated = false): ModelUsageReport {
  return { models, has_undated_usage: hasUndated };
}

const count = (value: string): bigint => BigInt(value);

/** Основной набор: правдоподобные 4–7-значные счётчики, разные лидеры по сумме, входу и выходу. */
const REAL: ModelUsageRow[] = [
  usageRow('anthropic/claude-opus-4-5', '412890', '68450', '5120330', '812400'),
  usageRow('openai/gpt-6.1', '188240', '92110', '2304800', '0'),
  usageRow('opencode-go/deepseek-v4.1-flash', '96540', '41020', '1204000', '60200'),
  usageRow('kimi-coding/k3.1-pro', '61300', '78900'),
  usageRow('openrouter/z-ai/glm-5.1', '12450', '9870', '43200', '1800'),
  usageRow('openrouter/qwen/qwen3.5-coder', '8200', '3100', '15400', '0'),
  usageRow('claude/claude-haiku-5-5', '90510', '15420')
];

/** Стресс: суммы за 2^53, где Number уже теряет младшие разряды. */
const HUGE: ModelUsageRow[] = [
  usageRow('anthropic/claude-opus-4-5', '9007199254740993', '9007199254740995', '3', '0'),
  usageRow('openai/gpt-6.1', '4503599627370497', '1')
];

const STRESS: ModelUsageRow[] = [
  ...HUGE,
  usageRow('opencode-go/deepseek-v4.1-flash[1m]/experimental-long-context-preview-build', '123456789012345', '9876543210')
];

interface UsageCall {
  path: string;
  search: string;
  from: string | null;
  to: string | null;
  keys: string[];
}

interface UsageMock {
  calls: UsageCall[];
  finished: number;
}

async function mockModelUsage(
  page: Page,
  opts: {
    report: ModelUsageReport | ((call: UsageCall, index: number) => ModelUsageReport);
    failFirst?: number;
    gate?: (index: number) => Promise<void> | undefined;
  }
): Promise<UsageMock> {
  const calls: UsageCall[] = [];
  let finished = 0;
  const state = { calls, get finished(): number { return finished; } };
  await page.route(/\/api\/v1\/model-usage(?:\?|$)/, async (route) => {
    const url = new URL(route.request().url());
    const index = calls.length;
    const call: UsageCall = {
      path: url.pathname,
      search: url.search,
      from: url.searchParams.get('from'),
      to: url.searchParams.get('to'),
      keys: [...url.searchParams.keys()]
    };
    calls.push(call);
    try {
      await opts.gate?.(index);
      if (index < (opts.failFirst ?? 0)) {
        await route.fulfill({
          status: 500,
          headers: { 'Cache-Control': 'no-store' },
          json: {
            error: {
              code: 'internal',
              message: 'Ошибка хаба',
              scope: 'hub_db',
              retry: 'never',
              correlation_id: '00000000-0000-4000-8000-0000000000a4'
            }
          }
        });
        return;
      }
      const report = typeof opts.report === 'function' ? opts.report(call, index) : opts.report;
      await route.fulfill({ json: report, headers: { 'Cache-Control': 'no-store' } });
    } catch {
      // Запрос уже отменён новым периодом: ответ никому не нужен.
    } finally {
      finished += 1;
    }
  });
  return state;
}

async function bootUsage(page: Page, mockOptions: Parameters<typeof mockModelUsage>[1], onOpen?: () => void) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const ids = seedMockupSessions(api);
  await installChatRoutes(page, hub, api, ids.pinned);
  // Маршрут расхода ставится после общих: он должен отвечать раньше общего отказа без сеанса.
  const mock = await mockModelUsage(page, mockOptions);
  await page.goto('/sessions');
  await expect(page.locator('[data-layout]')).toBeVisible({ timeout: 15_000 });
  await expect(page.getByRole('button', { name: 'Ещё' }).first()).toBeVisible({ timeout: 15_000 });
  await page.getByRole('button', { name: 'Ещё' }).first().click();
  onOpen?.();
  await page.getByRole('menuitem', { name: 'Использование моделей' }).click();
  await expect(page).toHaveURL(/\/model-usage$/);
  await expect(page.getByRole('heading', { level: 1, name: 'Использование моделей' })).toBeVisible();
  return { hub, api, ids, mock };
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => (resolve = done));
  return { promise, resolve };
}

function modelWord(total: number): string {
  const mod10 = total % 10;
  const mod100 = total % 100;
  if (mod10 === 1 && mod100 !== 11) return 'модель';
  if (mod10 >= 2 && mod10 <= 4 && (mod100 < 12 || mod100 > 14)) return 'модели';
  return 'моделей';
}

function formatExact(value: bigint): string {
  return value.toString().replace(/\B(?=(\d{3})+(?!\d))/g, ' ');
}

function inputOf(row: ModelUsageRow, withCache: boolean): bigint {
  const raw = count(row.input_tokens);
  return withCache ? raw + count(row.cache_read_tokens) + count(row.cache_write_tokens) : raw;
}

function totalOf(row: ModelUsageRow, withCache: boolean): bigint {
  return inputOf(row, withCache) + count(row.output_tokens);
}

function totalsOf(rows: ModelUsageRow[], withCache: boolean) {
  return rows.reduce(
    (sum, row) => ({
      input: sum.input + inputOf(row, withCache),
      output: sum.output + count(row.output_tokens),
      total: sum.total + totalOf(row, withCache)
    }),
    { input: 0n, output: 0n, total: 0n }
  );
}

function orderOf(rows: ModelUsageRow[], sort: 'total' | 'input' | 'output', withCache: boolean): string[] {
  const measure = (row: ModelUsageRow) =>
    sort === 'input' ? inputOf(row, withCache) : sort === 'output' ? count(row.output_tokens) : totalOf(row, withCache);
  return [...rows]
    .toSorted((a, b) => {
      const byMeasure = measure(b) - measure(a);
      if (byMeasure !== 0n) return byMeasure > 0n ? 1 : -1;
      const byTotal = totalOf(b, withCache) - totalOf(a, withCache);
      if (byTotal !== 0n) return byTotal > 0n ? 1 : -1;
      return a.model < b.model ? -1 : a.model > b.model ? 1 : 0;
    })
    .map((row) => row.model);
}

async function rowIds(page: Page): Promise<(string | null)[]> {
  return page.locator('[data-model-row]').evaluateAll((rows) => rows.map((row) => row.getAttribute('data-model-row')));
}

async function expectSummary(page: Page, rows: ModelUsageRow[], withCache: boolean): Promise<void> {
  const totals = totalsOf(rows, withCache);
  const summary = page.locator('.summary');
  await expect(summary).toBeVisible();
  await expect(summary.locator('.val-in')).toHaveText(formatExact(totals.input));
  await expect(summary.locator('.val-out')).toHaveText(formatExact(totals.output));
  await expect(summary.locator('.sum-total')).toContainText(`Всего токенов: ${formatExact(totals.total)}`);
  await expect(summary.locator('.sum-total')).toContainText(`${rows.length} ${modelWord(rows.length)}`);
}

interface LocalStamp {
  y: number;
  m: number;
  d: number;
  hour: number;
  minute: number;
  second: number;
  ms: number;
}

function localStamp(iso: string): LocalStamp {
  const date = new Date(iso);
  const parts = new Map(
    new Intl.DateTimeFormat('en-CA', {
      timeZone: TZ,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
      hourCycle: 'h23'
    })
      .formatToParts(date)
      .map((part) => [part.type, part.value])
  );
  return {
    y: Number(parts.get('year')),
    m: Number(parts.get('month')),
    d: Number(parts.get('day')),
    hour: Number(parts.get('hour')),
    minute: Number(parts.get('minute')),
    second: Number(parts.get('second')),
    ms: date.getUTCMilliseconds()
  };
}

function dayNumber(stamp: LocalStamp): number {
  return Date.UTC(stamp.y, stamp.m - 1, stamp.d) / 86_400_000;
}

function expectLocalMidnight(iso: string | null): LocalStamp {
  expect(iso, 'в запросе нет отметки времени').not.toBeNull();
  const stamp = localStamp(iso!);
  expect(stamp, `граница ${iso} не на местной полуночи`).toMatchObject({ hour: 0, minute: 0, second: 0, ms: 0 });
  return stamp;
}

/** Геометрия узкого экрана: прокрутка, обрезка текста и наложения чисел на имя и друг на друга. */
async function measureNarrow(page: Page) {
  return page.evaluate(() => {
    const body = document.querySelector('.secondary-body')!;
    const clipped: string[] = [];
    for (const node of document.querySelectorAll('.metric .num, .sum-value, .sum-total, .model-name, .provider-hint')) {
      const element = node as HTMLElement;
      if (element.scrollWidth > element.clientWidth + 1) {
        clipped.push(`${element.className}: ${(element.textContent ?? '').trim().slice(0, 40)}`);
      }
    }
    const overlaps: string[] = [];
    for (const row of document.querySelectorAll('.rating li')) {
      const head = row.querySelector('.rowhead')!.getBoundingClientRect();
      const inCell = row.querySelector('.metric-in')!.getBoundingClientRect();
      const outCell = row.querySelector('.metric-out')!.getBoundingClientRect();
      const name = row.querySelector('.name')!.getBoundingClientRect();
      if (inCell.left < name.right - 0.5 && inCell.top < name.bottom - 0.5) overlaps.push(`вход поверх имени: ${row.getAttribute('data-model-row')}`);
      if (outCell.left < inCell.right - 0.5) overlaps.push(`колонки чисел: ${row.getAttribute('data-model-row')}`);
      for (const cell of [inCell, outCell]) {
        if (cell.left < head.left - 0.5 || cell.right > head.right + 0.5) overlaps.push(`число вылезло из строки: ${row.getAttribute('data-model-row')}`);
      }
    }
    return {
      doc: document.documentElement.scrollWidth - document.documentElement.clientWidth,
      body: body.scrollWidth - body.clientWidth,
      clipped,
      overlaps
    };
  });
}

test.describe('экран использования моделей', () => {
  test('меню открывает экран с сессий на телефоне, возвращает назад и переживает прямой переход', async ({ page }) => {
    test.skip(test.info().project.name !== 'phone', 'телефонная раскладка проверяется в проекте phone');
    const { mock } = await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    expect(mock.calls).toHaveLength(1);
    expect(mock.calls[0]).toMatchObject({ path: '/api/v1/model-usage', search: '', keys: [] });

    // Касание раскрывает строку так же, как клик.
    const head = page.locator('[data-row-head="openai/gpt-6.1"]');
    await head.tap();
    await expect(head).toHaveAttribute('aria-expanded', 'true');
    await expect(page.locator('[data-detail-for="openai/gpt-6.1"]')).toContainText('Чтение кэша');
    await head.tap();
    await expect(head).toHaveAttribute('aria-expanded', 'false');

    await page.getByRole('link', { name: 'К сессиям' }).click();
    await expect(page).toHaveURL(/\/sessions$/);
    await expect(page.getByRole('button', { name: 'Ещё' })).toBeVisible();

    await page.goto('/model-usage');
    await expect(page.getByRole('heading', { level: 1, name: 'Использование моделей' })).toBeVisible();
    await expectSummary(page, REAL, true);
    expect(mock.calls).toHaveLength(2);
    expect(mock.calls[1]).toMatchObject({ path: '/api/v1/model-usage', search: '', keys: [] });
  });

  test('меню открывает экран с сессий на рабочем столе', async ({ page }) => {
    test.skip(test.info().project.name !== 'desktop', 'стол проверяется в проекте desktop');
    const { mock } = await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    expect(mock.calls).toHaveLength(1);
    // Список сессий остаётся рядом с экраном, возврат ведёт в него же.
    await expect(page.locator('[data-pane="list"]').getByRole('button', { name: 'Ещё' })).toBeVisible();
    await page.getByRole('link', { name: 'К сессиям' }).click();
    await expect(page).toHaveURL(/\/sessions$/);
  });

  test('экран не ходит за моделями, провайдерами и историей лимитов', async ({ page }) => {
    const urls: URL[] = [];
    let record = false;
    page.on('request', (request) => {
      if (!record) return;
      try {
        urls.push(new URL(request.url()));
      } catch {
        // data: и blob: не считаются сетью.
      }
    });
    // Пишем только запросы самого экрана: список сессий до входа в меню грузит свои настройки.
    await bootUsage(page, { report: reportOf(REAL) }, () => {
      record = true;
    });
    await expectSummary(page, REAL, true);

    const paths = urls.filter((url) => url.protocol === 'http:' || url.protocol === 'https:').map((url) => url.pathname + url.search);
    const usage = paths.filter((path) => path === '/api/v1/model-usage' || path.startsWith('/api/v1/model-usage?'));
    expect(usage).toHaveLength(1);
    // Всё, что не сам расход, не должно запрашивать каталоги моделей/провайдеров, бенчмарки,
    // inference или историю лимитов. `provider-billing` — настройка оболочки, не каталог.
    const rest = paths.filter((path) => !usage.includes(path));
    expect(rest.filter((path) => /\/api\/v1\/(?:models?|providers?|model-benchmarks|completions?|inference)(?:[/?]|$)/i.test(path))).toEqual([]);
    expect(rest.filter((path) => path.startsWith('/api/v1/limits/history'))).toEqual([]);

    const origin = new URL(page.url()).origin;
    expect(urls.filter((url) => (url.protocol === 'http:' || url.protocol === 'https:') && url.origin !== origin)).toEqual([]);
  });

  test('всё время идёт без параметров, а периоды — по местным полуночам', async ({ page }) => {
    const { mock } = await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    expect(mock.calls[0]).toMatchObject({ path: '/api/v1/model-usage', search: '', keys: [] });

    const periods: [string, number][] = [
      ['Сегодня', 1],
      ['7 дней', 7],
      ['30 дней', 30]
    ];
    const segmented = page.getByRole('radiogroup', { name: 'Период' });
    for (const [label, days] of periods) {
      const before = mock.calls.length;
      await segmented.getByText(label, { exact: true }).click();
      await expect.poll(() => mock.calls.length).toBe(before + 1);
      const call = mock.calls.at(-1)!;
      expect(call.path).toBe('/api/v1/model-usage');
      expect(call.keys, `период ${label}: лишние параметры`).toEqual(['from', 'to']);
      expect(call.search).toBe(`?from=${encodeURIComponent(call.from!)}&to=${encodeURIComponent(call.to!)}`);
      expect(call.from! < call.to!).toBe(true);
      const from = expectLocalMidnight(call.from);
      const to = expectLocalMidnight(call.to);
      expect(dayNumber(to) - dayNumber(from), `период ${label}: число календарных дней`).toBe(days);
      await expect(page.locator('.summary')).toBeVisible();
    }

    const beforeAll = mock.calls.length;
    await segmented.getByText('Всё время', { exact: true }).click();
    await expect.poll(() => mock.calls.length).toBe(beforeAll + 1);
    expect(mock.calls.at(-1)).toMatchObject({ path: '/api/v1/model-usage', search: '', keys: [] });
    await expectSummary(page, REAL, true);
  });

  test('сводка, три сортировки и кэш считаются на клиенте без новых запросов', async ({ page }) => {
    const { mock } = await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    expect(await rowIds(page)).toEqual(orderOf(REAL, 'total', true));
    await expect(page.locator('.summary')).toContainText('Всего токенов');

    const sort = page.getByRole('combobox', { name: 'Сортировка' });
    const orders: [string, 'total' | 'input' | 'output'][] = [
      ['input', 'input'],
      ['output', 'output'],
      ['total', 'total']
    ];
    for (const [option, mode] of orders) {
      await sort.selectOption(option);
      await expect.poll(() => rowIds(page).then((ids) => ids.join('|'))).toBe(orderOf(REAL, mode, true).join('|'));
      await expect(page.locator('.colhead')).toBeVisible();
    }
    // Числа строк — вход и выход выбранной меры; лидеры входа и выхода разные.
    await expect(page.locator('[data-row-head="openai/gpt-6.1"]')).toContainText(`Выход ${formatExact(count('92110'))}`);
    await expect(page.locator('[data-row-head="anthropic/claude-opus-4-5"]')).toContainText(`Вход ${formatExact(inputOf(REAL[0]!, true))}`);

    const cache = page.getByRole('switch', { name: 'С кэшем' });
    await expect(cache).toBeChecked();
    await cache.click();
    await expect(cache).not.toBeChecked();
    await expectSummary(page, REAL, false);
    // Кэш убирается из входа ровно один раз, выход не меняется.
    await expect(page.locator('.summary .val-out')).toHaveText(formatExact(totalsOf(REAL, true).output));
    for (const row of REAL) {
      await expect(page.locator(`[data-row-head="${row.model}"]`)).toContainText(`Вход ${formatExact(inputOf(row, false))}`);
      await expect(page.locator(`[data-row-head="${row.model}"]`)).toContainText(`Выход ${formatExact(count(row.output_tokens))}`);
    }
    expect(mock.calls, 'кэш и сортировка не должны ходить в хаб').toHaveLength(1);
  });

  test('загрузка без мнимых нулей, а устаревший ответ не заменяет новый период', async ({ page }) => {
    const slowInitial = deferred();
    const stale = deferred();
    const other = reportOf([usageRow('openai/gpt-6.1', '120', '30')]);
    const { mock } = await bootUsage(page, {
      report: (_call, index) => (index === 2 ? other : reportOf(REAL)),
      gate: (index) => (index === 0 ? slowInitial.promise : index === 1 ? stale.promise : undefined)
    });

    await expect(page.getByRole('status')).toHaveText('Загружаю использование моделей…');
    expect(await page.locator('.summary').count()).toBe(0);
    expect(await page.getByText(/Всего токенов/).count()).toBe(0);
    slowInitial.resolve();
    await expectSummary(page, REAL, true);

    const segmented = page.getByRole('radiogroup', { name: 'Период' });
    await segmented.getByText('Сегодня', { exact: true }).click();
    await expect.poll(() => mock.calls.length).toBe(2);
    await expect(page.getByRole('status')).toHaveText('Загружаю использование моделей…');
    await segmented.getByText('7 дней', { exact: true }).click();
    await expect.poll(() => mock.calls.length).toBe(3);
    await expectSummary(page, other.models, true);

    stale.resolve();
    await expect.poll(() => mock.finished).toBe(3);
    await expect(page.locator('.summary .val-in')).toHaveText('120');
    expect(await page.locator('.model-usage-screen').getByText('Opus 4.5').count()).toBe(0);
  });

  test('ошибка загрузки показывает повтор и не выдаёт нули', async ({ page }) => {
    const { mock } = await bootUsage(page, { report: reportOf(REAL), failFirst: 1 });
    await expect(page.getByRole('alert')).toHaveText('Не удалось загрузить использование моделей');
    expect(await page.locator('.summary').count()).toBe(0);
    expect(await page.getByText('Всего токенов').count()).toBe(0);
    expect(await page.locator('.empty').count()).toBe(0);

    await page.getByRole('button', { name: 'Повторить' }).click();
    await expect.poll(() => mock.calls.length).toBe(2);
    await expectSummary(page, REAL, true);
    expect(mock.calls[1]).toMatchObject({ path: '/api/v1/model-usage', search: '', keys: [] });
  });

  test('точные значения за 2^53 раскрываются клавиатурой в сводке и строке', async ({ page }) => {
    await bootUsage(page, { report: reportOf(HUGE) });
    const totals = totalsOf(HUGE, true);
    const summary = page.locator('.summary');
    await expect(summary.locator('.val-in')).not.toHaveText(formatExact(totals.input));
    await expect(summary.locator('.val-in')).toContainText('квадрлн');

    const toggle = page.locator('[data-summary-exact-toggle]');
    await toggle.focus();
    await page.keyboard.press('Enter');
    await expect(toggle).toHaveAttribute('aria-expanded', 'true');
    const exact = page.locator('[data-summary-exact]');
    await expect(exact).toContainText(formatExact(totals.input));
    await expect(exact).toContainText(formatExact(totals.output));
    await expect(exact).toContainText(formatExact(totals.total));

    // Касание и нажатие работают одинаково: раскрытие закрывается и открывается снова.
    await toggle.click();
    await expect(exact).toHaveCount(0);
    await toggle.click();
    await expect(exact).toBeVisible();

    const head = page.locator('[data-row-head="anthropic/claude-opus-4-5"]');
    await head.focus();
    await page.keyboard.press('Enter');
    await expect(head).toHaveAttribute('aria-expanded', 'true');
    const detail = page.locator('[data-detail-for="anthropic/claude-opus-4-5"]');
    await expect(detail).toContainText('Вход без кэша');
    await expect(detail).toContainText(formatExact(9007199254740993n));
    await expect(detail).toContainText(formatExact(9007199254740995n));
  });

  test('пустой и недатированный расход подписаны честно, без нулей', async ({ page }) => {
    const empty = reportOf([], true);
    const { mock } = await bootUsage(page, { report: (_call, index) => (index === 0 ? reportOf(REAL, true) : empty) });
    await expectSummary(page, REAL, true);
    await expect(page.locator('.coverage')).toContainText('По сохранённым данным');
    await expect(page.locator('.coverage')).toContainText('восстановить нельзя');
    await expect(page.locator('.coverage')).toContainText('без точной даты');

    const segmented = page.getByRole('radiogroup', { name: 'Период' });
    await segmented.getByText('Сегодня', { exact: true }).click();
    await expect.poll(() => mock.calls.length).toBe(2);
    await expect(page.locator('.empty')).toHaveText('За этот период расхода ещё нет');
    await expect(page.locator('.coverage')).toContainText('виден только в периоде «Всё время»');
    expect(await page.locator('.sum-value, .sum-total').count()).toBe(0);
  });

  test('пустое «всё время» не показывает ни одной модели и не выдумывает цифры', async ({ page }) => {
    await bootUsage(page, { report: reportOf([], true) });
    await expect(page.locator('.empty')).toHaveText('За всё время сохранённого расхода ещё нет');
    await expect(page.locator('.coverage')).toContainText('По сохранённым данным');
    await expect(page.locator('.coverage')).toContainText('без точной даты');
    expect(await page.locator('.summary, .rating').count()).toBe(0);
  });

  test('странные имена, пустой id и совпавшие подписи различимы и не вставляют разметку', async ({ page }) => {
    const rows = [
      usageRow('xss/<img src=x onerror=alert(1)>', '60', '5'),
      usageRow('alpha/widget', '10', '5'),
      usageRow('beta/widget', '20', '5'),
      usageRow('openrouter/widget-alpha', '30', '5'),
      usageRow('openrouter/widget_alpha', '40', '5'),
      usageRow('', '50', '5')
    ];
    await bootUsage(page, { report: reportOf(rows) });
    await expect(page.locator('[data-model-row]')).toHaveCount(rows.length);
    await expect(page.locator('.rating b, .rating img, .rating script')).toHaveCount(0);
    await expect(page.locator('[data-row-head="xss/<img src=x onerror=alert(1)>"] .model-name')).toHaveText(/^<img .*onerror=alert\(1\)>$/i);
    await expect(page.locator('[data-row-head=""] .model-name')).toHaveText('Модель не указана');

    // Совпавшая краткая подпись у разных провайдеров даёт подсказку, у одного — полный id.
    const hints = await page.locator('.provider-hint').allTextContents();
    expect(hints.sort()).toEqual(['alpha', 'beta']);
    await expect(page.locator('[data-row-head="alpha/widget"] .model-name')).toHaveText('Widget');
    await expect(page.locator('[data-row-head="openrouter/widget-alpha"] .model-name')).toHaveText('openrouter/widget-alpha');
    await expect(page.locator('[data-row-head="openrouter/widget_alpha"] .model-name')).toHaveText('openrouter/widget_alpha');

    await page.locator('[data-row-head="xss/<img src=x onerror=alert(1)>"]').click();
    await expect(page.locator('[data-detail-for="xss/<img src=x onerror=alert(1)>"] .full-id')).toContainText('xss/<img src=x onerror=alert(1)>');
    await page.locator('[data-row-head=""]').click();
    await expect(page.locator('[data-detail-for=""] .full-id')).toContainText('не записан');
  });

  test('360, 390 и 412 без горизонтальной прокрутки, обрезки и наложений в обеих темах и при 125%', async ({ page }) => {
    test.skip(test.info().project.name !== 'phone', 'узкие ширины проверяются в проекте phone');
    const { mock } = await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    expect(mock.calls).toHaveLength(1);

    const themeButton = page.getByRole('button', { name: 'Сменить тему' });
    for (const font of ['100%', '125%']) {
      // Шрифт меняется через CSSOM: CSP запрещает вставку inline-стилей.
      await page.evaluate((value) => {
        document.documentElement.style.fontSize = value;
      }, font);
      for (const width of [360, 390, 412]) {
        await resizeViewport(page, { width, height: 850 });
        for (const theme of ['dark', 'light'] as const) {
          if ((await page.locator('html').getAttribute('data-theme')) !== theme) await themeButton.click();
          await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
          const layout = await measureNarrow(page);
          const label = `${width}/${theme}/${font}`;
          expect(layout.doc, `${label}: прокрутка всей страницы`).toBeLessThanOrEqual(0);
          expect(layout.body, `${label}: прокрутка тела экрана`).toBeLessThanOrEqual(0);
          expect(layout.clipped, `${label}: обрезанные значения`).toEqual([]);
          expect(layout.overlaps, `${label}: наложения`).toEqual([]);
        }
      }
    }

    // Последняя строка рейтинга доскролливается целиком, ничего не срезано нижним краем.
    await page.locator('.secondary-body').evaluate((element) => {
      element.scrollTop = element.scrollHeight;
    });
    const last = await page.evaluate(() => {
      const body = document.querySelector('.secondary-body')!.getBoundingClientRect();
      const rows = document.querySelectorAll('.rating li');
      const row = rows[rows.length - 1]!.getBoundingClientRect();
      return { top: row.top - body.top, bottom: row.bottom - body.bottom, height: body.height };
    });
    expect(last.top).toBeGreaterThanOrEqual(-1);
    expect(last.bottom).toBeLessThanOrEqual(1);
  });

  test('суммы за 2^53 и длинный id не вылезают за экран и не накладываются', async ({ page }) => {
    test.skip(test.info().project.name !== 'phone', 'узкие ширины проверяются в проекте phone');
    const long = STRESS[STRESS.length - 1]!.model;
    await bootUsage(page, { report: reportOf(STRESS) });
    await page.locator('.summary').waitFor();

    for (const size of ['100%', '125%']) {
      await page.evaluate((value) => {
        document.documentElement.style.fontSize = value;
      }, size);
      for (const width of [360, 390, 412]) {
        await resizeViewport(page, { width, height: 850 });
        const layout = await page.evaluate(() => {
          const body = document.querySelector('.secondary-body')!;
          const bodyBox = body.getBoundingClientRect();
          const textBox = (node: Element) => {
            const range = document.createRange();
            range.selectNodeContents(node);
            const box = range.getBoundingClientRect();
            return { left: box.left, right: box.right };
          };
          const values = [...document.querySelectorAll('.sum-value')].map(textBox);
          const rows = [...document.querySelectorAll('.rating li')].map((row) => {
            const head = row.querySelector('.rowhead')!;
            return {
              id: row.getAttribute('data-model-row'),
              head: head.getBoundingClientRect(),
              in: textBox(row.querySelector('.metric-in .num')!),
              out: textBox(row.querySelector('.metric-out .num')!),
              name: textBox(row.querySelector('.model-name')!)
            };
          });
          return {
            doc: document.documentElement.scrollWidth - document.documentElement.clientWidth,
            body: body.scrollWidth - body.clientWidth,
            left: bodyBox.left,
            right: bodyBox.right,
            values,
            rows
          };
        });
        const label = `${width}/${size}`;
        expect(layout.doc, `${label}: прокрутка всей страницы`).toBeLessThanOrEqual(0);
        expect(layout.body, `${label}: прокрутка тела экрана`).toBeLessThanOrEqual(0);
        expect(layout.values, `${label}: пара сводки`).toHaveLength(2);
        expect(layout.values[0]!.right, `${label}: вход наезжает на выход`).toBeLessThanOrEqual(layout.values[1]!.left + 0.5);
        for (const value of layout.values) {
          expect(value.left, `${label}: значение сводки вылезло влево`).toBeGreaterThanOrEqual(layout.left - 0.5);
          expect(value.right, `${label}: значение сводки вылезло вправо`).toBeLessThanOrEqual(layout.right + 0.5);
        }
        for (const row of layout.rows) {
          expect(row.name.right, `${label}: имя «${row.id}» вышло за строку`).toBeLessThanOrEqual(row.head.right + 1);
          expect(row.in.right, `${label}: вход наезжает на выход в «${row.id}»`).toBeLessThanOrEqual(row.out.left + 0.5);
          expect(row.in.left, `${label}: вход «${row.id}» вылез влево`).toBeGreaterThanOrEqual(layout.left - 0.5);
          expect(row.out.right, `${label}: выход «${row.id}» вылез вправо`).toBeLessThanOrEqual(layout.right + 0.5);
        }
      }
    }

    await page.locator(`[data-row-head="${long}"]`).click();
    const code = page.locator(`[data-detail-for="${long}"] .full-id code`);
    await expect(code).toBeVisible();
    const box = await code.evaluate((element) => {
      const body = document.querySelector('.secondary-body')!.getBoundingClientRect();
      const range = document.createRange();
      range.selectNodeContents(element);
      return { left: range.getBoundingClientRect().left, right: range.getBoundingClientRect().right, bodyLeft: body.left, bodyRight: body.right };
    });
    expect(box.left).toBeGreaterThanOrEqual(box.bodyLeft - 0.5);
    expect(box.right).toBeLessThanOrEqual(box.bodyRight + 0.5);
  });

  test('снимок телефона 412 в тёмной теме', async ({ page }) => {
    test.skip(test.info().project.name !== 'phone', 'снимок телефона снимается в проекте phone');
    await page.addInitScript(() => {
      localStorage.setItem('canterlot.theme', 'dark');
      localStorage.setItem('canterlot.motion', 'off');
    });
    await page.setViewportSize({ width: 412, height: 850 });
    await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    await mkdir(OUT, { recursive: true });
    await page.screenshot({ path: resolve(OUT, 'phone412-dark.png'), animations: 'disabled' });
  });

  test('снимок рабочего стола в светлой теме с раскрытой строкой', async ({ page }) => {
    test.skip(test.info().project.name !== 'desktop', 'снимок стола снимается в проекте desktop');
    await page.addInitScript(() => {
      localStorage.setItem('canterlot.theme', 'light');
      localStorage.setItem('canterlot.motion', 'off');
    });
    // Чуть выше обычного стола: пример показывает весь экран вместе с примечаниями.
    await page.setViewportSize({ width: 1440, height: 1100 });
    await bootUsage(page, { report: reportOf(REAL) });
    await expectSummary(page, REAL, true);
    await page.locator('[data-row-head="anthropic/claude-opus-4-5"]').click();
    await expect(page.locator('[data-detail-for="anthropic/claude-opus-4-5"]')).toBeVisible();
    await mkdir(OUT, { recursive: true });
    await page.locator('.model-usage-screen').screenshot({ path: resolve(OUT, 'desktop-light-expanded.png'), animations: 'disabled' });
  });

  test('стресс-снимки больших сумм отдельно от аккуратного примера', async ({ page }) => {
    test.skip(test.info().project.name !== 'phone', 'стресс-снимки снимаются в проекте phone');
    await page.addInitScript(() => {
      localStorage.setItem('canterlot.theme', 'light');
      localStorage.setItem('canterlot.motion', 'off');
    });
    await page.setViewportSize({ width: 412, height: 850 });
    await bootUsage(page, { report: reportOf(STRESS) });
    await page.locator('.summary').waitFor();
    await mkdir(OUT, { recursive: true });
    await page.screenshot({ path: resolve(OUT, 'stress412-light.png'), animations: 'disabled' });
    await page.evaluate(() => {
      document.documentElement.style.fontSize = '125%';
    });
    await page.screenshot({ path: resolve(OUT, 'stress412-125.png'), animations: 'disabled' });
  });
});
