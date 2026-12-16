import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, resizeViewport, test, toggleChatTheme } from './fixtures';
import { screenshotPng } from './image-viewer-fixture';

// Синтетическая лента SolidCraft, OrcaSlicer и чистого чтения Pi на настоящей собранной PWA:
// телефон 360/412 с 125% шрифта и Firefox на столе в светлой и тёмной теме.
test.use({ reducedMotion: 'reduce', serviceWorkers: 'block' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const MODEL = 'pi/gpt-6.1-astra';
const SOLIDCRAFT_SHOT = '00000000-0000-4000-8000-0000000010a1';
const ORCA_SHOT = '00000000-0000-4000-8000-0000000010b1';
const STORED_CODE =
  'text(load("sample").slice(4)[2]);text(load("sample").slice(4)[1]);text(load("sample").slice(4)[0].params.feature.name)';

const RICH_SLICE = {
  state: 'completed',
  estimate_seconds: 5400,
  actual_seconds: 5700,
  filament_weight_g: 12.4,
  layer_height_mm: 0.2,
  profile: 'quality'
};

const COMPARE = {
  baseline: 'fast',
  variants: [
    { name: 'fast', time_s: 3600, weight_g: 10, layer_height_mm: 0.3 },
    { name: 'fine', time_s: 5400, weight_g: 12, layer_height_mm: 0.2 }
  ]
};

const COMPARE_MISMATCH = { ...COMPARE, baseline: 'missing' };

interface RequestRecord {
  method: string;
  url: string;
  path: string;
}

interface Seen {
  requests: RequestRecord[];
  dialogs: string[];
  popups: string[];
  websockets: string[];
  errors: string[];
}

interface TapTraceEvent {
  type: string;
  top: number;
  left: number;
  card: string | null;
  onButton: boolean;
}

interface TapTraceWindow extends Window {
  __solidcraftCadTapEvents?: TapTraceEvent[];
  __solidcraftCadTapCleanup?: () => void;
}

function shot(id: string) {
  return { media_id: id, mime: 'image/png', width: 320, height: 200, ready: true };
}

async function boot(page: Page, theme: 'light' | 'dark' = 'light'): Promise<Seen> {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, {
    title: 'Карточки SolidCraft и OrcaSlicer',
    model: MODEL,
    harness: { id: 'pi', title: 'Pi', provider: 'openai-codex' }
  });
  const feed = new Feed(api, Date.now() - 60_000);
  const run = api.id();

  feed.input('Проверь SolidCraft, OrcaSlicer и сохранённые значения');
  feed.call(run, 'find', 'mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({
    commands: [
      { id: 'fillet_edge', name: 'Скругление ребра' },
      { id: 'chamfer_edge', name: 'Фаска' },
      { id: 'fillet_face', name: 'Скругление грани' }
    ]
  }));
  feed.call(run, 'call', 'mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, JSON.stringify({
    ok: true,
    name: 'Скругление ребра',
    bodies: 2
  }));
  feed.call(run, 'batch', 'mcp__solidcraft__batch', {
    commands: [
      { id: 'create_box', params: { size: [40, 30, 10] } },
      { id: 'fillet_edge', params: { radius: 2 } }
    ],
    rollback: true
  }, JSON.stringify({
    completed: 1,
    failed: 1,
    rollback_requested: true,
    rolled_back: true,
    steps: [
      { id: 'create_box', name: 'Создание коробки', status: 'ok' },
      { id: 'fillet_edge', name: 'Скругление ребра', status: 'error', error: 'ребро не найдено' }
    ]
  }));
  feed.call(run, 'inspect', 'mcp__solidcraft__inspect_design', { document: '/srv/models/part_a.stl', measure: true }, JSON.stringify({
    units: 'mm',
    bodies: [{ name: 'Корпус', bbox: { min: [0, 0, 0], max: [80, 40, 12] } }],
    volume_mm3: 38400,
    joints: 4
  }));
  feed.call(run, 'measure', 'mcp__solidcraft__measure', { body: 'body_1' }, JSON.stringify({
    items: [
      { label: 'Радиус', value: 2.5, unit: 'mm' },
      { label: 'Объём', value: 12, unit: 'cm3' }
    ]
  }));
  feed.call(run, 'topology', 'mcp__solidcraft__body_topology', { body: 'body_1' }, JSON.stringify({
    body: 'body_1',
    faces: 6,
    edges: 12,
    vertices: 8
  }));
  feed.call(run, 'shot', 'mcp__solidcraft__screenshot', { view: 'iso' }, JSON.stringify({ ok: true }), {}, { media: [shot(SOLIDCRAFT_SHOT)] });
  feed.call(run, 'pending', 'mcp__solidcraft__pending', {}, JSON.stringify({
    pending: [
      { id: 'op-1', name: 'Скругление ребра', status: 'running' },
      { id: 'op-2', name: 'Сборка', status: 'queued' }
    ]
  }));
  feed.text(run, 'Команды SolidCraft проверены.');
  feed.call(run, 'ref', 'mcp__solidcraft__skill_reference', { skill: 'fillet', file: '/srv/skills/fillet/reference.md' }, JSON.stringify({
    text: 'Справка по скруглению'
  }));

  feed.call(run, 'slice', 'mcp__orcaslicer__slice', {}, JSON.stringify({ status: 'accepted', job_id: 'job-1' }));
  feed.call(run, 'sliceStatus', 'mcp__orcaslicer__get_slice_status', {}, JSON.stringify(RICH_SLICE));
  feed.call(run, 'compare', 'mcp__orcaslicer__compare_slices', {
    variants: [{ name: 'fast' }, { name: 'fine' }],
    baseline: 'fast'
  }, JSON.stringify(COMPARE));
  feed.call(run, 'warnings', 'mcp__orcaslicer__get_slice_warnings', {}, JSON.stringify({
    warnings: [
      { message: 'Тонкие стенки', severity: 'warning' },
      { message: 'Нет поддержки', severity: 'info' }
    ]
  }));
  feed.call(run, 'compareBad', 'mcp__orcaslicer__compare_slices', {
    variants: [{ name: 'fast' }, { name: 'fine' }],
    baseline: 'fast'
  }, JSON.stringify(COMPARE_MISMATCH));
  feed.call(run, 'breakdown', 'mcp__orcaslicer__get_slice_breakdown', {}, JSON.stringify({
    items: [
      { label: 'Модель', weight_g: 8, time_s: 1800 },
      { label: 'Поддержка', weight_g: 4.4, time_s: 3600 }
    ]
  }));
  feed.call(run, 'render', 'mcp__orcaslicer__render_plate', { view: 'iso' }, JSON.stringify({ ok: true }), {}, { media: [shot(ORCA_SHOT)] });
  feed.call(run, 'gcode', 'mcp__orcaslicer__get_gcode', {}, JSON.stringify({
    gcode: 'G1 X0 Y0\nG1 X10 Y10\nRAW_GCODE_TAIL',
    lines: 1234,
    filename: 'demo.gcode'
  }));
  feed.call(run, 'configError', 'mcp__orcaslicer__set_config', { changes: { layer_height: 0.2 } }, JSON.stringify({
    ok: false,
    error: 'profile is locked'
  }));
  feed.call(run, 'printer', 'mcp__orcaslicer__get_printer_status', {}, JSON.stringify({
    state: 'printing',
    printer: 'printer-a',
    progress: 0.42,
    job_name: 'demo.3mf'
  }));
  feed.call(run, 'preset', 'mcp__orcaslicer__select_preset', { type: 'filament', name: 'PLA Basic', slot: 0 }, JSON.stringify({ ok: true }));
  feed.call(run, 'stored', 'codemode', { code: STORED_CODE }, 'STORED_OUTPUT_MARKER');
  feed.text(run, 'Готово.');

  api.histories.set(id, feed.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feed.seq));

  const requests: RequestRecord[] = [];
  const dialogs: string[] = [];
  const popups: string[] = [];
  const websockets: string[] = [];
  const errors: string[] = [];
  page.on('request', (request) => {
    const url = request.url();
    let path = url;
    try {
      path = new URL(url).pathname;
    } catch {
      path = url;
    }
    requests.push({ method: request.method(), url, path });
  });
  page.on('dialog', async (dialog) => {
    dialogs.push(dialog.message());
    await dialog.dismiss();
  });
  page.on('popup', (popup) => {
    popups.push(popup.url());
  });
  page.on('websocket', (socket) => {
    websockets.push(socket.url());
  });
  page.on('pageerror', (error) => {
    errors.push(error.message);
  });

  await installChatRoutes(page, hub, api, OWNER);
  await page.route('**/api/v1/media/**', async (route) => {
    const parts = new URL(route.request().url()).pathname.split('/');
    const mediaId = parts[4] ?? '';
    const hue = mediaId === ORCA_SHOT ? 30 : 210;
    await route.fulfill({
      status: 200,
      contentType: 'image/png',
      headers: {
        'Cache-Control': 'private, max-age=86400, immutable',
        ETag: `"${mediaId}"`
      },
      body: screenshotPng(320, 200, hue)
    });
  });
  await page.addInitScript((value) => {
    try {
      if (localStorage.getItem('canterlot.theme') === null) localStorage.setItem('canterlot.theme', value);
    } catch {
      // Хранилище недоступно: тема останется по умолчанию.
    }
  }, theme);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  return { requests, dialogs, popups, websockets, errors };
}

async function reloadFresh(page: Page): Promise<void> {
  await page.reload();
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
}

async function checkOverflow(page: Page, label: string): Promise<void> {
  const report = await page.evaluate(() => {
    const doc = document.documentElement;
    const feed = document.querySelector<HTMLElement>('.feed-wrap');
    const wide = [...document.querySelectorAll<HTMLElement>('[data-card]')]
      .filter((card) => {
        const box = card.getBoundingClientRect();
        return box.width > 0 && (box.right > doc.clientWidth + 1 || box.left < -1);
      })
      .map((card) => card.dataset.card);
    return {
      pageOverflow: doc.scrollWidth - doc.clientWidth,
      feedOverflow: feed ? feed.scrollWidth - feed.clientWidth : 0,
      wide
    };
  });
  expect(report.pageOverflow, `${label}: горизонтальная прокрутка страницы`).toBeLessThanOrEqual(1);
  expect(report.feedOverflow, `${label}: горизонтальная прокрутка ленты`).toBeLessThanOrEqual(1);
  expect(report.wide, `${label}: карточки вылезли за ширину экрана`).toEqual([]);
}

async function awaitTouchTargetStable(hit: ReturnType<Page['locator']>): Promise<void> {
  await hit.evaluate(async (element) => {
    const nextFrame = () =>
      new Promise<void>((resolve) => {
        requestAnimationFrame(() => resolve());
      });
    let previous = element.getBoundingClientRect();
    let stableFrames = 0;
    for (let frame = 0; frame < 12 && stableFrames < 2; frame += 1) {
      await nextFrame();
      const current = element.getBoundingClientRect();
      if (Math.abs(current.top - previous.top) < 0.5 && Math.abs(current.left - previous.left) < 0.5) {
        stableFrames += 1;
      } else {
        stableFrames = 0;
      }
      previous = current;
    }
    if (stableFrames < 2) throw new Error('цель шапки карточки продолжает двигаться после прокрутки');
  });
}

async function takeTapTrace(page: Page): Promise<TapTraceEvent[]> {
  return page.evaluate(() => {
    const win = window as TapTraceWindow;
    win.__solidcraftCadTapCleanup?.();
    win.__solidcraftCadTapCleanup = undefined;
    const events = win.__solidcraftCadTapEvents ?? [];
    win.__solidcraftCadTapEvents = undefined;
    return events;
  });
}

async function openCard(
  page: Page,
  card: ReturnType<Page['locator']>,
  touch: boolean,
  fold: 'raw' | 'script' = 'raw'
): Promise<void> {
  const expectedCard = touch ? await card.getAttribute('data-card') : null;
  if (touch) expect(expectedCard, 'у карточки нет идентификатора').not.toBeNull();
  const hit = card.locator('button.hit').first();
  await hit.scrollIntoViewIfNeeded();
  if (touch) await awaitTouchTargetStable(hit);
  await expect(hit).toHaveAttribute('aria-expanded', 'false');
  const box = await hit.boundingBox();
  expect(box, 'цель касания шапки карточки').not.toBeNull();
  if (touch) {
    expect(box!.height, 'цель касания шапки карточки ниже 44 px').toBeGreaterThanOrEqual(44);
    expect(box!.width, 'цель касания шапки карточки уже 44 px').toBeGreaterThanOrEqual(44);
  }
  if (touch) {
    const point = await hit.evaluate((element) => {
      const win = window as TapTraceWindow;
      win.__solidcraftCadTapCleanup?.();
      const events: TapTraceEvent[] = [];
      const cardOf = (target: EventTarget | null): string | null => {
        if (!(target instanceof Element)) return null;
        return target.closest('[data-card]')?.getAttribute('data-card') ?? null;
      };
      const record = (event: Event) => {
        const rect = element.getBoundingClientRect();
        const target = event.target;
        events.push({
          type: event.type,
          top: rect.top,
          left: rect.left,
          card: cardOf(target),
          onButton: target instanceof Node && (target === element || element.contains(target))
        });
      };
      const names = ['pointerdown', 'pointerup', 'pointercancel', 'click'] as const;
      for (const name of names) document.addEventListener(name, record, true);
      win.__solidcraftCadTapEvents = events;
      win.__solidcraftCadTapCleanup = () => {
        for (const name of names) document.removeEventListener(name, record, true);
      };
      const rect = element.getBoundingClientRect();
      const x = rect.left + rect.width / 2;
      const y = rect.top + rect.height / 2;
      const top = document.elementFromPoint(x, y);
      return {
        x,
        y,
        top: rect.top,
        left: rect.left,
        hit: top !== null && (top === element || element.contains(top)),
        card: cardOf(element)
      };
    });
    let trace: TapTraceEvent[] = [];
    try {
      expect(point.card, 'точка касания не в нужной карточке').toBe(expectedCard);
      expect(point.hit, 'первый тап попадает не в цель шапки').toBe(true);
      await page.touchscreen.tap(point.x, point.y);
    } finally {
      trace = await takeTapTrace(page);
    }
    expect(trace.filter((event) => event.type === 'pointercancel'), 'цель касания отменена').toHaveLength(0);
    for (const type of ['pointerdown', 'pointerup', 'click'] as const) {
      const delivered = trace.filter((event) => event.type === type);
      expect(delivered, `${type}: ожидалось одно событие`).toHaveLength(1);
      const event = delivered[0]!;
      expect(event.card, `${type}: событие ушло в чужую карточку`).toBe(expectedCard);
      expect(event.onButton, `${type}: событие ушло мимо цели касания`).toBe(true);
      expect(Math.abs(event.top - point.top), `${type}: цель сдвинулась по вертикали`).toBeLessThan(0.5);
      expect(Math.abs(event.left - point.left), `${type}: цель сдвинулась по горизонтали`).toBeLessThan(0.5);
    }
  } else {
    await hit.focus();
    await expect(hit).toBeFocused();
    await page.keyboard.press('Enter');
  }
  await expect(hit).toHaveAttribute('aria-expanded', 'true');
  if (fold === 'raw') {
    await expect(card.locator('[data-role="raw-details"]')).toBeVisible();
  } else {
    await expect(card.locator('[data-role="card-fold"]')).toBeVisible();
    await expect(card.locator('pre[role="region"][aria-label="Скрипт"]')).toBeVisible();
    await expect(card.locator('.out')).toBeVisible();
    await expect(card.locator('[data-role="raw-details"]')).toHaveCount(0);
  }
}

async function checkKeyboardFold(page: Page, card: ReturnType<Page['locator']>): Promise<void> {
  const hit = card.locator('button.hit').first();
  await hit.scrollIntoViewIfNeeded();
  await expect(hit).toHaveAttribute('aria-expanded', 'false');
  await hit.focus();
  await expect(hit).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(hit).toHaveAttribute('aria-expanded', 'true');
  await expect(card.locator('[data-role="raw-details"]')).toBeVisible();
  await page.keyboard.press('Space');
  await expect(hit).toHaveAttribute('aria-expanded', 'false');
  await expect(card.locator('[data-role="raw-details"]')).toHaveCount(0);
}

async function checkViewer(
  page: Page,
  card: ReturnType<Page['locator']>,
  mediaId: string,
  touch: boolean,
  label: string
): Promise<void> {
  const image = card.locator(`img[data-viewer-thumb="${mediaId}"]`);
  await image.scrollIntoViewIfNeeded();
  await expect(image).toBeVisible();
  await expect.poll(async () => image.evaluate((element) => {
    const img = element as HTMLImageElement;
    return img.complete && img.naturalWidth > 0;
  }), `${label}: настоящее медиа не загрузилось`).toBe(true);
  const link = card.locator('a[aria-label="Открыть картинку"]').first();
  await expect(link).toHaveAttribute('href', `/api/v1/media/${mediaId}`);
  if (touch) await link.tap();
  else await link.click();
  const dialog = page.locator('dialog.viewer');
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('.slide[data-current] .frame[data-ready]')).toBeVisible({ timeout: 15_000 });
  await expect(dialog.locator('.slide[data-current] .frame[data-ready] img.full')).toHaveAttribute('src', `/api/v1/media/${mediaId}`);
  const galleryIds = await dialog.locator('.slide').evaluateAll((slides) =>
    slides.map((slide) => {
      const image = slide.querySelector<HTMLImageElement>('img.full') ?? slide.querySelector<HTMLImageElement>('img.preview');
      const source = image?.getAttribute('src') ?? '';
      return (source.split('/api/v1/media/')[1] ?? source).replace(/\/preview$/, '');
    })
  );
  expect(new Set(galleryIds).size, 'в галерее повторяются id медиа').toBe(galleryIds.length);
  expect(galleryIds, 'в галерее нет открытой картинки').toContain(mediaId);
  const close = dialog.getByRole('button', { name: 'Закрыть' });
  await close.focus();
  await expect(dialog).toHaveAttribute('data-chrome', 'shown');
  if (touch) {
    const box = await close.boundingBox();
    expect(box, 'кнопка закрытия просмотрщика').not.toBeNull();
    expect(box!.height, 'кнопка закрытия просмотрщика ниже 44 px').toBeGreaterThanOrEqual(44);
    expect(box!.width, 'кнопка закрытия просмотрщика уже 44 px').toBeGreaterThanOrEqual(44);
    await close.tap();
  } else {
    await close.click();
  }
  await expect(dialog).toBeHidden();
}

async function screenshotAt(
  page: Page,
  path: string,
  target: ReturnType<Page['locator']>
): Promise<void> {
  await target.scrollIntoViewIfNeeded();
  await expect(target).toBeVisible();
  await expect(target).toBeInViewport();
  await page.screenshot({ path });
}

async function checkCards(page: Page, touch: boolean, label: string): Promise<void> {
  const card = (id: string) => page.locator(`[data-card="${id}"]`);
  const batch = card('solidcraft.batch');
  const slice = card('orcaslicer.get_slice_status');
  const gcode = card('orcaslicer.get_gcode');
  const stored = card('script.run');

  // Свежая история: ни одна карточка не должна прийти уже раскрытой с прошлого размера или темы.
  for (const closed of [batch, slice, gcode, stored]) {
    await expect(closed.locator('button.hit').first()).toHaveAttribute('aria-expanded', 'false');
  }
  await expect(batch.locator('[data-role="raw-details"]')).toHaveCount(0);
  await expect(slice.locator('[data-role="raw-details"]')).toHaveCount(0);
  await expect(gcode.locator('[data-role="raw-details"]')).toHaveCount(0);
  await expect(stored.locator('[data-role="card-fold"]')).toHaveCount(0);

  await checkKeyboardFold(page, card('solidcraft.inspect_design'));
  await checkKeyboardFold(page, card('orcaslicer.select_preset'));

  await expect(card('solidcraft.find_commands')).toContainText('Поиск команд SolidCraft · фаска · 3');
  await expect(card('solidcraft.call_command')).toContainText('Вызов команды SolidCraft · fillet_edge · выполнено');
  await expect(card('solidcraft.call_command')).toContainText('Скругление ребра');
  await expect(card('solidcraft.call_command')).toContainText('2 тела');

  await expect(batch).toContainText('Пакет команд SolidCraft · 1 из 2 · ошибок 1 · откат выполнен');
  await expect(batch).toContainText('ребро не найдено');
  await expect(batch).toContainText('Создание коробки');
  await expect(batch).toContainText('Скругление ребра');

  const design = card('solidcraft.inspect_design');
  await expect(design).toContainText('80 × 40 × 12 мм');
  await expect(design).toContainText('38 400 мм³');
  await expect(design).toContainText('Корпус');

  const measure = card('solidcraft.measure');
  await expect(measure).toContainText('Радиус 2,5 мм');
  await expect(measure).toContainText('Объём 12 см³');

  await expect(card('solidcraft.body_topology')).toContainText('граней 6');
  await expect(card('solidcraft.body_topology')).toContainText('рёбер 12');
  await expect(card('solidcraft.body_topology')).toContainText('вершин 8');
  await expect(card('solidcraft.pending')).toContainText('Ожидающие операции SolidCraft · 2');
  await expect(card('solidcraft.skill_reference')).toContainText('Справка SolidCraft · fillet');

  const shotCard = card('solidcraft.screenshot');
  await expect(shotCard).toContainText('Снимок SolidCraft · iso');
  await expect(shotCard.locator(`img[data-viewer-thumb="${SOLIDCRAFT_SHOT}"]`)).toHaveCount(1);

  await expect(card('orcaslicer.slice')).toContainText('Запуск слайсинга OrcaSlicer · задание job-1');
  await expect(slice).toContainText('Слайсинг завершён');
  await expect(slice).toContainText('1 ч 35 мин');
  await expect(slice).toContainText('12,4 г');
  await expect(slice).toContainText('оценка 1 ч 30 мин');
  await expect(slice).toContainText('факт 1 ч 35 мин');
  await expect(slice).toContainText('толщина слоя 0,2 мм');
  await expect(slice).toContainText('профиль quality');

  const warnings = card('orcaslicer.get_slice_warnings');
  await expect(warnings).toContainText('Тонкие стенки');
  await expect(warnings).toContainText('Нет поддержки');

  const breakdown = card('orcaslicer.get_slice_breakdown');
  await expect(breakdown).toContainText('Разбор слайсинга OrcaSlicer · 2 позиции · 12,4 г');
  await expect(breakdown).toContainText('Модель');
  await expect(breakdown).toContainText('8 г');
  await expect(breakdown).toContainText('Поддержка');
  await expect(breakdown).toContainText('4,4 г');

  const compare = card('orcaslicer.compare_slices').filter({ hasText: 'база fast' });
  await expect(compare).toContainText('Сравнение вариантов OrcaSlicer · 2 · база fast');
  await expect(compare).toContainText('fast');
  await expect(compare).toContainText('fine');
  await expect(compare).toContainText('+30 мин');
  await expect(compare).toContainText('+2 г');
  await expect(compare).toContainText('−0,1 мм');
  await expect(compare).not.toContainText(/лучше|победител|winner/i);

  const mismatch = card('orcaslicer.compare_slices').filter({ hasText: 'база не найдена' });
  await expect(mismatch).toContainText('база не найдена');
  await expect(mismatch).not.toContainText('+30 мин');

  await expect(gcode).toContainText('G-code OrcaSlicer · 1234 строки');
  await expect(gcode).not.toContainText('G1 X');
  await expect(gcode).not.toContainText('RAW_GCODE_TAIL');

  const plate = card('orcaslicer.render_plate');
  await expect(plate).toContainText('Снимок стола OrcaSlicer');
  await expect(plate.locator(`img[data-viewer-thumb="${ORCA_SHOT}"]`)).toHaveCount(1);

  const printer = card('orcaslicer.get_printer_status');
  await expect(printer).toContainText('Принтер OrcaSlicer · printer-a · печатает · 42%');

  await expect(card('orcaslicer.select_preset')).toContainText('Выбор пресета OrcaSlicer · PLA Basic');

  const error = card('orcaslicer.set_config').locator('[data-role="orcaslicer-error"]');
  await expect(error).toBeVisible();
  await expect(error).toContainText('profile is locked');
  await expect(card('orcaslicer.set_config').locator('[data-role="card-state"]')).toHaveText('ошибка');
  await error.evaluate((element) => element.scrollIntoView({ block: 'center' }));
  const errorBox = await error.boundingBox();
  const width = await page.evaluate(() => document.documentElement.clientWidth);
  expect(errorBox, 'ошибка не имеет размеров').not.toBeNull();
  expect(errorBox!.x, 'ошибка вылезла влево').toBeGreaterThanOrEqual(0);
  expect(errorBox!.x + errorBox!.width, 'ошибка вылезла вправо').toBeLessThanOrEqual(width + 1);
  const covered = await error.evaluate((element) => {
    const box = element.getBoundingClientRect();
    const x = Math.min(Math.max(box.left + box.width / 2, 0), window.innerWidth - 1);
    const y = Math.min(Math.max(box.top + box.height / 2, 0), window.innerHeight - 1);
    const top = document.elementFromPoint(x, y);
    return !top || !(element === top || element.contains(top) || top.contains(element));
  });
  expect(covered, `${label}: ошибка перекрыта`).toBe(false);

  await expect(stored).toContainText('Чтение сохранённых данных · 3 фрагмента');
  await expect(stored).not.toContainText('SolidCraft');
  await expect(stored).not.toContainText('OrcaSlicer');
  await expect(stored).not.toContainText('load(');
  await expect(stored).not.toContainText('STORED_OUTPUT_MARKER');

  await checkViewer(page, shotCard, SOLIDCRAFT_SHOT, touch, `${label}: SolidCraft`);
  await checkViewer(page, plate, ORCA_SHOT, touch, `${label}: OrcaSlicer`);

  await openCard(page, batch, touch);
  await expect(batch).toContainText('Точный вызов');
  await expect(batch).toContainText('"rollback"');
  await expect(batch).toContainText('ребро не найдено');

  await openCard(page, slice, touch);
  await expect(slice).toContainText('оценка 1 ч 30 мин');
  await expect(slice).toContainText('факт 1 ч 35 мин');
  await expect(slice).toContainText('profile');

  await openCard(page, gcode, touch);
  await expect(gcode).toContainText('G1 X0 Y0');
  await expect(gcode).toContainText('RAW_GCODE_TAIL');

  await openCard(page, stored, touch, 'script');
  await expect(stored).toContainText(STORED_CODE);
  await expect(stored).toContainText('STORED_OUTPUT_MARKER');

  await checkOverflow(page, label);
}

async function checkNoExternalSideEffects(page: Page, seen: Seen): Promise<void> {
  const origin = new URL(page.url()).origin;
  const host = new URL(page.url()).host;
  for (const request of seen.requests) {
    let url: URL;
    try {
      url = new URL(request.url);
    } catch {
      continue;
    }
    if (url.protocol === 'http:' || url.protocol === 'https:') {
      expect(url.origin, `посторонний сетевой запрос ${request.method} ${request.url}`).toBe(origin);
    } else if (url.protocol === 'ws:' || url.protocol === 'wss:') {
      expect(url.host, `постороннее websocket-соединение ${request.url}`).toBe(host);
    }
  }
  const writes = seen.requests
    .filter((request) => !['GET', 'HEAD', 'OPTIONS'].includes(request.method))
    .filter((request) => !(request.method === 'POST' && request.path === '/api/v1/presence'))
    .filter((request) => !(request.method === 'POST' && /^\/api\/v1\/conversations\/[^/]+\/read$/.test(request.path)));
  expect(writes.map((request) => `${request.method} ${request.url}`), 'неожиданные изменяющие запросы').toEqual([]);
  for (const socket of seen.websockets) {
    expect(new URL(socket).host, `постороннее websocket-соединение ${socket}`).toBe(host);
  }
  expect(seen.dialogs, 'неожиданные диалоги браузера').toEqual([]);
  expect(seen.popups, 'неожиданные всплывающие окна').toEqual([]);
  expect(seen.errors, 'ошибки страницы').toEqual([]);
}

test('телефон: карточки SolidCraft и OrcaSlicer на 360/412 и 125% шрифта без переполнения', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'проверка телефона');
  const seen = await boot(page, 'light');
  const configs = [
    { width: 360, font: '100%' },
    { width: 360, font: '125%' },
    { width: 412, font: '100%' },
    { width: 412, font: '125%' }
  ] as const;
  for (const config of configs) {
    await page.setViewportSize({ width: config.width, height: 915 });
    await reloadFresh(page);
    await resizeViewport(page, { width: config.width, height: 915 });
    await page.evaluate((font) => {
      document.documentElement.style.fontSize = font;
    }, config.font);
    await page.evaluate(() => document.fonts.ready.then(() => undefined));
    const label = `${config.width}/${config.font}`;
    await checkCards(page, true, label);
    await checkOverflow(page, label);
    if (config.width === 360 && config.font === '125%') {
      await screenshotAt(page, testInfo.outputPath('solidcraft-orcaslicer-phone-360-125.png'), page.locator('[data-card="orcaslicer.get_slice_status"]'));
    }
    if (config.width === 412 && config.font === '125%') {
      await screenshotAt(page, testInfo.outputPath('solidcraft-orcaslicer-phone-412-125.png'), page.locator('[data-card="orcaslicer.get_slice_status"]'));
    }
  }
  await checkNoExternalSideEffects(page, seen);
});

test('стол Firefox: карточки SolidCraft и OrcaSlicer в светлой и тёмной теме', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'проверка настольного Firefox');
  const seen = await boot(page, 'light');
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
  await checkCards(page, false, 'desktop/light');
  await screenshotAt(page, testInfo.outputPath('solidcraft-orcaslicer-desktop-light.png'), page.locator('[data-card="orcaslicer.get_slice_status"]'));

  await toggleChatTheme(page);
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
  await reloadFresh(page);
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
  await checkCards(page, false, 'desktop/dark');
  await screenshotAt(page, testInfo.outputPath('solidcraft-orcaslicer-desktop-dark.png'), page.locator('[data-card="orcaslicer.get_slice_status"]'));
  await checkNoExternalSideEffects(page, seen);
});
