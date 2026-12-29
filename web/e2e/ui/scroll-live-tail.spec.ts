import type { Locator, Page } from '@playwright/test';
import { createHash } from 'node:crypto';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed, setActivity } from '../../testing/fixtures/feed-cards';
import { LONG_COMMAND } from '../../testing/fixtures/tool-cards';
import { expect, test } from './fixtures';

// Возврат к идущему хвосту длинной ленты: пока ход идёт, низ достижим обычной
// прокруткой и окно не прыгает. Хвост растёт каждую сотню миллисекунд, поэтому
// без скрытого замера идущей строки низ занижается и отъезжает при каждом приезде.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

/** Касание с инерцией через CDP: есть только в Chromium. */
async function swipe(
  page: Page, direction: 'up' | 'down', distance = 1100,
  during?: () => void | Promise<void>, steps = 8
): Promise<void> {
  const cdp = await page.context().newCDPSession(page);
  try {
    const box = await page.locator('.feed').boundingBox();
    if (!box) throw new Error('Лента не видна');
    const x = box.x + box.width / 2;
    const startY = direction === 'up' ? box.y + box.height * 0.72 : box.y + box.height * 0.28;
    const endY = direction === 'up' ? startY - distance : startY + distance;
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y: startY, id: 1 }] });
    for (let i = 1; i <= steps; i += 1) {
      await cdp.send('Input.dispatchTouchEvent', {
        type: 'touchMove',
        touchPoints: [{ x, y: startY + ((endY - startY) * i) / steps, id: 1 }]
      });
      if (i === steps / 2) await during?.();
      await frames(page, 1);
    }
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  } finally {
    await cdp.detach().catch(() => undefined);
  }
}

async function wheel(page: import('@playwright/test').Page, dy: number): Promise<void> {
  const box = await page.locator('.feed').boundingBox();
  if (!box) throw new Error('Лента не видна');
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.wheel(0, dy);
}

interface LiveFeed {
  feed: import('@playwright/test').Locator;
  stop: () => void;
  rev: () => number;
}

async function bootLiveFeed(page: import('@playwright/test').Page, viewport: { width: number; height: number }): Promise<LiveFeed> {
  await page.setViewportSize(viewport);
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Длинная сессия' });
  const feedSeeds = new Feed(api, Date.now() - 6_3600_000);
  for (let turn = 0; turn < 60; turn += 1) {
    const run = api.id();
    feedSeeds.input(`Задача ${turn + 1}: разбери модуль`);
    feedSeeds.text(run, `Смотрю модуль ${turn + 1}.`);
    feedSeeds.call(run, `read-${turn}`, 'Read', { file_path: `/srv/src/модуль-${turn}.ts` }, `1\tстрока модуля ${turn}`);
    if (turn % 4 === 3) {
      feedSeeds.text(
        run,
        [`Итог ${turn + 1}:`, '', ...Array.from({ length: 12 }, (_, i) => `Пункт ${i + 1}: проверено, замечаний нет, идём дальше.`), '', 'Конец итога.'].join('\n')
      );
    }
    if (turn % 10 === 9) {
      feedSeeds.call(run, `shell-${turn}`, 'Bash', { command: LONG_COMMAND, description: 'Проверки' }, 'PASS ok\n');
    }
    feedSeeds.text(run, `Модуль ${turn + 1} готов.`);
  }
  api.histories.set(id, feedSeeds.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feedSeeds.seq));

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  const feed = page.locator('.feed');
  await expect(feed).toBeVisible();
  setActivity(hub, api, id, 'working', { phase: 'running_tool', tool_name: 'Read', summary: 'src/lib', phase_since: new Date().toISOString() });

  const scope = `conversation:${id}`;
  const run = api.id();
  const streamId = api.id();
  hub.append(scope, {
    kind: 'block_started',
    conversation_id: id,
    payload: {
      block_id: streamId,
      rev: 0,
      kind: 'text',
      input_command_id: run,
      parent_block_id: null,
      agent: 'orchestrator',
      model: 'opus',
      tool_name: null,
      summary: null,
      approved_by: null
    }
  });
  hub.flush();
  // Два идущих чтения: сворачиваются в живую строку сводки с крутилкой и таймером.
  for (const [tool, summary] of [['Read', '/srv/src/живой-модуль.ts'], ['Grep', 'живой поиск']] as const) {
    const callId = api.id();
    hub.append(scope, {
      kind: 'block_started',
      conversation_id: id,
      payload: {
        block_id: callId,
        rev: 0,
        kind: 'tool_call',
        input_command_id: run,
        parent_block_id: null,
        agent: 'orchestrator',
        model: 'opus',
        tool_name: tool,
        summary,
        approved_by: null
      }
    });
  }
  hub.flush();
  let rev = 0;
  const growth = setInterval(() => {
    try {
      rev += 1;
      // Три строки за тик: на столе строки шире и низ отъезжает медленнее, тут рост как на телефоне.
      const lines = [1, 2, 3].map((i) => `Строка ${rev}.${i} живого ответа: агент продолжает работать и дописывает текст в хвост ленты.`).join('\n');
      hub.append(scope, {
        kind: 'block_delta',
        conversation_id: id,
        payload: { block_id: streamId, base_rev: rev - 1, rev, append: `${lines}\n` }
      });
      hub.flush();
    } catch {
      // Тест уже завершается.
    }
  }, 90);
  return { feed, stop: () => clearInterval(growth), rev: () => rev };
}

/** Вверх жестом, замер, возврат вниз жестом и прыжком: метрики низа и рывков. */
async function returnToBottom(
  page: import('@playwright/test').Page,
  testInfo: import('@playwright/test').TestInfo,
  feed: import('@playwright/test').Locator,
  away: () => Promise<void>,
  back: () => Promise<void>,
  touch = false
): Promise<void> {
  const notes: string[] = [];
  await expect.poll(async () => feed.evaluate((el) => el.hasAttribute('data-pinned')), { timeout: 15_000 }).toBe(true);

  // Разогрев: проход по всей ленте монтирует строки и даёт карточкам устаканить
  // раскладку (команда меряет ширину). Замеряемый возврат идёт уже без этих
  // переходных скачков: видна только работа замера идущего хвоста.
  for (let i = 0; i < 8; i += 1) await away();
  // Ждём окончания инерции и замера растущего хвоста. Если прыгнуть
  // перед замером, к событию scroll низ успеет отъехать на целую дельту.
  await feed.evaluate(async (el) => {
    let top = el.scrollTop;
    let height = el.scrollHeight;
    let changes = 0;
    while (changes < 3) {
      await new Promise(requestAnimationFrame);
      if (el.scrollTop !== top || el.hasAttribute('data-paging')) changes = 0;
      else if (el.scrollHeight > height) changes++;
      top = el.scrollTop;
      height = el.scrollHeight;
    }
    el.scrollTop = height;
  });
  await expect.poll(async () => feed.evaluate((el) => el.hasAttribute('data-pinned')), { timeout: 15_000 }).toBe(true);

  // Владелец уходит вверх.
  for (let i = 0; i < 8; i += 1) await away();
  const up = await feed.evaluate((el) => ({
    top: el.scrollTop,
    height: el.scrollHeight,
    view: el.clientHeight,
    pinned: el.hasAttribute('data-pinned')
  }));
  notes.push(`after-up top=${Math.round(up.top)} height=${Math.round(up.height)} pinned=${up.pinned}`);
  expect(up.pinned, 'подъём отжимает ленту от низа').toBe(false);
  expect(up.height - up.view - up.top, 'за хвостом есть запас').toBeGreaterThan(800);

  const trace = await feed.evaluateHandle((el, touch) => {
    const read = () => ({
      t: Math.round(performance.now()), top: el.scrollTop, height: el.scrollHeight,
      view: el.clientHeight, pinned: el.hasAttribute('data-pinned')
    });
    const samples = [read()];
    const sampler = window.setInterval(() => samples.push(read()), 50);
    const events: ReturnType<typeof read>[] = [];
    const gestures: ReturnType<typeof read>[] = [];
    const record = () => events.push(read());
    const start = () => {
      record();
      el.addEventListener('scroll', record, { passive: true });
    };
    // До первого касания ещё идёт инерция подъёма. Берём начало до обработчика
    // ленты, чтобы учесть и первый сдвиг, даже если он сразу направлен вверх.
    if (touch) el.addEventListener('touchstart', start, { capture: true, once: true, passive: true });
    else start();
    return {
      checkpoint() {
        gestures.push(read());
        return events.some((s, i) => i > 0 && s.height - s.view - s.top <= 2);
      },
      finishGestures() {
        el.removeEventListener('scroll', record);
        return { events, gestures };
      },
      finishSampling() {
        window.clearInterval(sampler);
        return samples;
      }
    };
  }, touch);

  // Все восемь обратных жестов обязательны. Пока владелец листал, ответ вырос:
  // дальше листаем на ту же длину быстрее, чтобы обогнать поток даже при
  // долгих кадрах. Если до низа так и не доехали, проверка упадёт до прыжка.
  const originalCount = 8;
  for (let i = 0; i < 64; i++) {
    if (i < originalCount || !touch) await back();
    else await swipe(page, 'up', 1100, undefined, 4);
    const reached = await trace.evaluate(t => t.checkpoint());
    if (i + 1 >= originalCount && reached) break;
  }
  const { events: downEvents, gestures } = await trace.evaluate(t => t.finishGestures());
  const gap = (s: typeof up) => s.height - s.view - s.top;
  const start = downEvents[0]!;
  const end = gestures.at(-1)!;
  const minGap = Math.min(...downEvents.slice(1).map(gap));
  const arrival = downEvents.find((s, i) => i > 0 && gap(s) <= 2);
  await testInfo.attach('gesture-trace', {
    body: JSON.stringify({ up, gestures, downEvents, arrival }), contentType: 'application/json'
  });
  expect(downEvents.length, 'начался возврат и лента прокрутилась').toBeGreaterThan(1);
  notes.push(`gestures=${gestures.length} startGap=${gap(start)} afterEight=${gap(gestures[originalCount - 1]!)} travel=${end.top - start.top} growth=${end.height - start.height} minGap=${minGap}`);
  if (touch) {
    notes.push(`touchstart t=${start.t} top=${start.top} firstTop=${downEvents[1]!.top} scrollEvents=${downEvents.length - 1}`);
  }
  let eventAgainst = 0;
  let eventMaxAgainst = 0;
  for (let i = 1; i < downEvents.length; i += 1) {
    const step = downEvents[i]!.top - downEvents[i - 1]!.top;
    if (step < -2) {
      eventAgainst += 1;
      eventMaxAgainst = Math.max(eventMaxAgainst, -step);
    }
  }
  notes.push(`eventAgainst=${eventAgainst} eventMaxAgainst=${Math.round(eventMaxAgainst)}`);
  await testInfo.attach('scroll-trace', { body: notes.join('\n'), contentType: 'text/plain' });
  expect(gap(start)).toBeGreaterThan(800);
  expect(end.top - start.top).toBeGreaterThan(800);
  expect(end.height).toBeGreaterThan(start.height);
  expect(minGap, 'низ достижим во время возврата').toBeLessThanOrEqual(2);
  // Удержание читаемой строки иногда правит прокрутку против жеста, когда строка
  // над окном меняет высоту (карточка встала и перераскладывается). Такое одиночное
  // и небольшое подруливание — не тот рывок из жалобы: там низ отъезжал на экраны
  // и окно прыгало. Граница ловит именно его.
  expect(eventAgainst, 'подруливаний против жеста не больше одного').toBeLessThanOrEqual(1);
  expect(eventMaxAgainst, 'нет рывков против жеста на сотни пикселей').toBeLessThanOrEqual(300);

  // Прыжок проверяет только дальнейшее слежение за растущим ответом.
  await feed.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
  });
  await page.waitForTimeout(2500);
  const samples = await trace.evaluate(t => t.finishSampling());
  await trace.dispose();
  const finalGap = gap(samples.at(-1)!);
  await testInfo.attach('settling', { body: JSON.stringify({ finalGap, samples }), contentType: 'application/json' });
  expect(finalGap, 'лента остаётся у низа').toBeLessThanOrEqual(48);
}

test('возврат к идущему хвосту касанием: низ достижим без рывков', { tag: '@return-touch' }, async ({ page }, testInfo) => {
  test.setTimeout(120_000);
  test.skip(page.context().browser()?.browserType().name() !== 'chromium', 'касание с инерцией едет через CDP');
  const live = await bootLiveFeed(page, { width: 390, height: 844 });
  try {
    const away = async (): Promise<void> => {
      await swipe(page, 'down', 1100);
      await page.waitForTimeout(300);
    };
    const back = async (): Promise<void> => {
      await swipe(page, 'up', 1100);
      await page.waitForTimeout(300);
    };
    await returnToBottom(page, testInfo, live.feed, away, back, true);
  } finally {
    live.stop();
  }
  const settle = await live.feed.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    return { top: el.scrollTop, height: el.scrollHeight, view: el.clientHeight };
  });
  await page.waitForTimeout(1500);
  const settled = await live.feed.evaluate((el) => ({
    top: el.scrollTop,
    height: el.scrollHeight,
    view: el.clientHeight,
    pinned: el.hasAttribute('data-pinned')
  }));
  expect(settle.height - settle.view - settle.top, 'низ стоит на месте без роста').toBeLessThanOrEqual(2);
  expect(settled.height - settled.view - settled.top, 'лента остаётся у низа').toBeLessThanOrEqual(48);
  expect(settled.pinned, 'низ прижат').toBe(true);
});

test('возврат к идущему хвосту колесом: низ достижим без рывков', { tag: '@return-wheel' }, async ({ page }, testInfo) => {
  test.setTimeout(120_000);
  const live = await bootLiveFeed(page, { width: 1440, height: 900 });
  try {
    const away = async (): Promise<void> => {
      await wheel(page, -2500);
      await page.waitForTimeout(300);
    };
    const back = async (): Promise<void> => {
      await wheel(page, 2500);
      await page.waitForTimeout(300);
    };
    await returnToBottom(page, testInfo, live.feed, away, back);
  } finally {
    live.stop();
  }
});

/** Жёсткие переносы Markdown дают восемь строк независимо от шрифта в браузере. */
const COLLAPSE_TEXT = (n: number): string =>
  Array.from({ length: 8 }, (_, i) => `Шаг мысли ${n}.${i + 1}. Проверяю модуль и его зависимости.`).join('  \n');

interface CollapsingTail {
  feed: import('@playwright/test').Locator;
  grow: () => void;
  finish: () => void;
}

/**
 * Хвост хода как у владельца: живое рассуждение, длинный итог под ним и идущий
 * вызов Bash с тикающим счётчиком. Рассуждение раскрывается во время жеста, итог
 * и вызов уже на месте.
 */
async function bootCollapsingTail(page: import('@playwright/test').Page, viewport: { width: number; height: number }): Promise<CollapsingTail> {
  await page.setViewportSize(viewport);
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Длинная сессия' });
  const feedSeeds = new Feed(api, Date.now() - 6_3600_000);
  for (let turn = 0; turn < 60; turn += 1) {
    const run = api.id();
    feedSeeds.input(`Задача ${turn + 1}: разбери модуль`);
    feedSeeds.text(run, `Смотрю модуль ${turn}.`);
    feedSeeds.call(run, `read-${turn}`, 'Read', { file_path: `/srv/src/модуль-${turn}.ts` }, `1\tстрока модуля ${turn}`);
    if (turn % 4 === 3) {
      feedSeeds.text(
        run,
        [`Итог ${turn + 1}:`, '', ...Array.from({ length: 12 }, (_, i) => `Пункт ${i + 1}: проверено, замечаний нет, идём дальше.`), '', 'Конец итога.'].join('\n')
      );
    }
    feedSeeds.text(run, `Модуль ${turn + 1} готов.`);
  }
  // Хвост хода одним прогоном: думающий блок сверху, длинный итог под ним
  // и идущий вызов Bash. Порядок в карточке — по созданию блоков.
  const runB = api.id();
  feedSeeds.input('Прогони проверки');
  api.histories.set(id, feedSeeds.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feedSeeds.seq));

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  const feed = page.locator('.feed');
  await expect(feed).toBeVisible();
  setActivity(hub, api, id, 'working', { phase: 'running_tool', tool_name: 'Bash', summary: 'Bash', phase_since: new Date().toISOString() });

  const scope = `conversation:${id}`;
  const thinkIds = [api.id(), api.id(), api.id()];
  for (const thinkId of thinkIds) {
    hub.append(scope, {
      kind: 'block_started',
      conversation_id: id,
      payload: { block_id: thinkId, rev: 0, kind: 'reasoning', input_command_id: runB, parent_block_id: null, agent: 'orchestrator', model: 'opus', tool_name: null, summary: null, approved_by: null }
    });
  }
  // Итог встал раньше вызова: в карточке он между рассуждением и вызовом.
  const fillerId = api.id();
  const filler = ['Итог разбора:', '', ...Array.from({ length: 60 }, (_, i) => `Строка итога ${i + 1}: модуль проверен, замечаний нет, идём дальше.`), '', 'Конец итога.'].join('\n');
  api.blocks.set(fillerId, { text: filler, rev: 1, state: 'final' });
  hub.append(scope, {
    kind: 'block_started',
    conversation_id: id,
    payload: { block_id: fillerId, rev: 0, kind: 'text', input_command_id: runB, parent_block_id: null, agent: 'orchestrator', model: 'opus', tool_name: null, summary: null, approved_by: null }
  });
  hub.append(scope, {
    kind: 'block_final',
    conversation_id: id,
    payload: { block_id: fillerId, rev: 1, text: filler, checksum: createHash('sha256').update(filler).digest('hex'), text_omitted: false, summary: null }
  });
  hub.append(scope, {
    kind: 'block_started',
    conversation_id: id,
    payload: { block_id: api.id(), rev: 0, kind: 'tool_call', input_command_id: runB, parent_block_id: null, agent: 'orchestrator', model: 'opus', tool_name: 'Bash', summary: 'Bash', approved_by: null }
  });
  hub.flush();

  // Живой поток мыслей: без него пустое рассуждение — шум и не рисуется.
  let rev = 0;
  function grow() {
    rev += 1;
    for (const [n, thinkId] of thinkIds.entries()) {
      const append = rev === 1 ? 'Начинаю проверку.\n' : COLLAPSE_TEXT(n);
      hub.append(scope, { kind: 'block_delta', conversation_id: id, payload: { block_id: thinkId, base_rev: rev - 1, rev, append } });
    }
    hub.flush();
  }
  grow();
  return {
    feed,
    grow,
    finish: () => {
      thinkIds.forEach((thinkId, n) => {
        const text = 'Начинаю проверку.\n' + COLLAPSE_TEXT(n);
        hub.append(scope, {
          kind: 'block_final',
          conversation_id: id,
          payload: { block_id: thinkId, rev, text, checksum: createHash('sha256').update(text).digest('hex'), text_omitted: false, summary: null }
        });
      });
      hub.flush();
    }
  };
}

for (const direction of [1, -1]) {
  test(`${direction > 0 ? 'спуск к низу' : 'подъём'} во время хода: рост и схлопывание выше сохраняют строку`, { tag: direction > 0 ? '@collapse-down' : '@collapse-up' }, async ({ page }) => {
    const tail = await bootCollapsingTail(page, { width: 1440, height: 900 });
    const { feed } = tail;
    const windows = feed.locator('[data-role="reasoning-window"]');
    await expect(windows).toHaveCount(3);
    const gap = () => feed.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
    await wheel(page, direction > 0 ? -600 : -200);
    await expect(feed).not.toHaveAttribute('data-pinned', '');
    await frames(page, 4);
    const trace = await trackLines(feed);
    tail.grow();
    await expect(feed.locator('[data-role="reasoning-window"][data-clipped]')).toHaveCount(3);
    // Кнопки выше окна вызываем без прокрутки к ним. Полный текст каждого блока
    // действительно растягивает карточку, явный выбор переживает финал потока.
    const toggles = feed.locator('.reasoning > button');
    // По одному блоку в кадре: при одновременном закрытии всех трёх браузер
    // обрезает scrollTop по новому низу ещё до поправки ленты.
    const toggleAll = () => toggles.evaluateAll(async nodes => {
      for (const button of nodes) {
        await new Promise(requestAnimationFrame);
        (button as HTMLButtonElement).click();
      }
    });
    const heights = () => toggles.evaluateAll(nodes =>
      nodes.map(node => node.parentElement!.getBoundingClientRect().height));
    const initial = await heights();
    await gesture(page, direction * 100, toggleAll);
    await expect(feed.locator('.reasoning .body')).toHaveCount(3);
    tail.finish();
    await expect(toggles.filter({ hasText: 'Рассуждение' })).toHaveCount(3);
    const expanded = await heights();
    await gesture(page, direction * 100, toggleAll);
    await expect(feed.locator('.reasoning .body')).toHaveCount(0);
    const closed = await heights();
    expect(expanded).toHaveLength(3);
    for (const [i, height] of expanded.entries()) {
      expect(height - initial[i]!).toBeGreaterThan(120);
      expect(height - closed[i]!).toBeGreaterThan(120);
    }
    await expect(windows).toHaveCount(0);
    await frames(page, 35);
    const result = await trace.jsonValue();
    await test.info().attach('collapse', { body: JSON.stringify(result), contentType: 'application/json' });
    expect(result.growth).toBeGreaterThan(100);
    expect(result.collapse).toBeGreaterThan(120);
    expect(direction > 0 ? result.down : result.up).toBeGreaterThan(100);
    expect(result.samples).toBeGreaterThan(5);
    expect(result.lost).toBe(0);
    expect(result.drift).toBeLessThan(2);
    await reachEdge(page, feed, 1);
    await expect.poll(gap).toBeLessThanOrEqual(1);
    await expect(feed).toHaveAttribute('data-pinned', '');
  });
}

async function frames(page: Page, count: number): Promise<void> {
  await page.evaluate(async (n) => {
    for (let i = 0; i < n; i++) await new Promise(requestAnimationFrame);
  }, count);
}

async function history(page: Page, grouped: boolean) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Прокрутка истории' });
  const seed = new Feed(api, Date.now() - 3_600_000);
  const answer = api.id();
  for (let i = 0; i < (grouped ? 58 : 20); i++) {
    if (!grouped || i === 0) seed.input(`Задача ${i}`);
    const run = grouped ? answer : api.id();
    const length = grouped || i >= 10 ? 1 : [1, 3, 10, 2, 14][i % 5]!;
    seed.text(run, Array.from({ length }, (_, j) =>
      `Шаг ${i}.${j}. ${'Проверяю связи модуля и записываю результаты. '.repeat(1 + i % 4)}`).join('\n\n'));
    seed.call(run, `check-${i}`, 'Bash', { command: `check ${i}` }, 'ok');
  }
  api.histories.set(id, seed.items);
  api.bindConversation(id);
  const scope = `conversation:${id}`;
  hub.reach(scope, String(seed.seq));
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  const feed = page.locator('.feed');
  await expect(feed.locator('.entry').last()).toBeVisible();
  await frames(page, 5);
  const run = api.id();
  function append(label: string) {
    const block_id = api.id();
    const text = Array.from({ length: 6 }, (_, j) => `${label} ${j}. Проверка закончилась успешно.`).join('\n\n');
    api.blocks.set(block_id, { text, rev: 1, state: 'final' });
    hub.append(scope, { kind: 'block_started', conversation_id: id,
      payload: { block_id, rev: 0, kind: 'text', input_command_id: run, parent_block_id: null, agent: 'orchestrator', model: 'opus', tool_name: null, summary: null, approved_by: null } });
    hub.append(scope, { kind: 'block_final', conversation_id: id,
      payload: { block_id, rev: 1, text, checksum: createHash('sha256').update(text).digest('hex'), text_omitted: false, summary: null } });
    hub.flush();
  }
  return { feed, append, total: seed.items.length };
}

// Берём фрагмент текста в окне. Из полного хода вычитаем записи приложения,
// чтобы сравнить движение той же строки на экране с действительным жестом.
async function trackLines(feed: Locator) {
  return feed.evaluateHandle((el) => {
    let written = 0;
    const top = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollTop')!;
    Object.defineProperty(el, 'scrollTop', {
      configurable: true,
      get: () => top.get!.call(el),
      set(value) {
        const before = el.scrollTop;
        top.set!.call(el, value);
        written += el.scrollTop - before;
      }
    });
    const trace = { drift: 0, lost: 0, samples: 0, up: 0, down: 0, growth: 0, collapse: 0 };
    let last = el.scrollTop;
    let previous: { range: Range; index: number; y: number } | undefined;
    function sample() {
      const travel = el.scrollTop - last - written;
      trace.up += Math.max(0, -travel);
      trace.down += Math.max(0, travel);
      if (previous) {
        const line = previous.range.getClientRects()[previous.index];
        if (line) {
          const drift = line.top - previous.y + travel;
          trace.drift = Math.max(trace.drift, Math.abs(drift));
          trace.growth += Math.max(0, drift + written);
          trace.collapse += Math.max(0, -drift - written);
          trace.samples++;
        } else trace.lost++;
      }
      last = el.scrollTop;
      written = 0;
      previous = undefined;
      const bounds = el.getBoundingClientRect();
      for (const p of el.querySelectorAll('.flow > .row .text.prose p, .flow > .row .bubble')) {
        const box = p.getBoundingClientRect();
        if (box.bottom < bounds.top + 40 || box.top > bounds.bottom) continue;
        const range = document.createRange();
        range.selectNodeContents(p);
        const lines = [...range.getClientRects()];
        const index = lines.findIndex((r) => r.top >= bounds.top + 40 && r.bottom <= bounds.bottom);
        if (index < 0) continue;
        previous = { range, index, y: lines[index]!.top };
        break;
      }
      requestAnimationFrame(sample);
    }
    sample();
    return trace;
  });
}

async function gesture(page: Page, dy: number, during?: () => void | Promise<void>) {
  if (page.context().browser()?.browserType().name() === 'chromium') {
    await swipe(page, dy < 0 ? 'down' : 'up', Math.abs(dy), during);
  } else {
    await wheel(page, dy);
    if (during) {
      // Колесо продолжает движение после первого тика, как тачпад.
      await frames(page, 3);
      await during();
      await wheel(page, dy);
    }
  }
  await frames(page, 3);
}

async function reachEdge(page: Page, feed: Locator, direction: number) {
  for (let i = 0; i < 20; i++) {
    await wheel(page, direction * 2500);
    await frames(page, 3);
    if (await feed.evaluate((el, down) => down ? el.hasAttribute('data-pinned') : el.scrollTop === 0, direction > 0)) return;
  }
}

for (const grouped of [false, true]) {
  test(grouped ? 'страница внутри одного ответа сохраняет строку' : 'замер старых строк сохраняет движение', { tag: grouped ? '@prepend-answer' : '@prepend-rows' }, async ({ page }) => {
    const { feed, total } = await history(page, grouped);
    await wheel(page, -100);
    await expect(feed).not.toHaveAttribute('data-pinned', '');
    await feed.evaluate((el, single) => {
      el.scrollTop = single ? 350 : el.querySelector('.pad')!.getBoundingClientRect().height + 1.5 * el.clientHeight + 200;
    }, grouped);
    await frames(page, 4);
    const trace = await trackLines(feed);
    for (let i = 0; i < (grouped ? 1 : 10); i++) await gesture(page, -440);
    if (grouped) await expect(feed).toHaveAttribute('data-loaded', String(total));
    await frames(page, 35);
    const result = await trace.jsonValue();
    await test.info().attach('history', { body: JSON.stringify(result), contentType: 'application/json' });
    expect(result.up).toBeGreaterThan(grouped ? 250 : 1500);
    expect(result.samples).toBeGreaterThan(5);
    expect(result.growth).toBeGreaterThan(grouped ? 2500 : 500);
    expect(result.lost).toBe(0);
    expect(result.drift).toBeLessThan(2);
    if (grouped) {
      await reachEdge(page, feed, -1);
      await expect.poll(() => feed.evaluate((el) => el.scrollTop)).toBe(0);
      await expect(feed.getByText('Задача 0')).toBeInViewport();
    }
    await reachEdge(page, feed, 1);
    await expect(feed).toHaveAttribute('data-pinned', '');
  });
}

for (const [mode, tag] of [
  ['въезд', '@follow-entry'], ['покой', '@follow-idle'], ['без движения', '@follow-reduced']
] as const) {
  test(`слежение после касания или колеса вниз: ${mode}`, { tag }, async ({ page, browserName }) => {
    if (mode !== 'без движения') await page.emulateMedia({ reducedMotion: 'no-preference' });
    const { feed, append } = await history(page, false);
    const box = (await feed.boundingBox())!;
    const x = box.x + box.width / 2;
    const y = box.y + box.height / 2;
    await page.mouse.move(x, y);
    const interrupt = mode === 'въезд';
    // Фиксируем сдвиг до обработчика ленты, который его сразу снимет.
    await feed.evaluate((el, touch) => {
      el.addEventListener(touch ? 'touchstart' : 'wheel', () => {
        el.dataset.interrupted = String(!!el.querySelector('.row[style*="translate3d"]'));
      }, { once: true, passive: true, capture: true });
    }, browserName === 'chromium');
    append('Первая часть');
    if (mode !== 'без движения') await page.waitForFunction(() => document.querySelector('.feed .row[style*="translate3d"]'));
    if (!interrupt) {
      await expect(feed.getByText(/Первая часть 5/)).toBeVisible();
      await expect(feed.locator('.row[style*="translate3d"]')).toHaveCount(0);
    }
    if (browserName === 'chromium') await page.touchscreen.tap(x, y);
    else await page.mouse.wheel(0, 40);
    await expect(feed).toHaveAttribute('data-interrupted', String(interrupt));
    const gap = () => feed.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
    await test.info().attach('gap', { body: String(await gap()), contentType: 'text/plain' });
    await expect(feed).toHaveAttribute('data-pinned', '');
    if (!interrupt) await frames(page, 35);
    append('Вторая часть');
    await expect(feed.getByText(/Вторая часть 5/)).toBeVisible();
    await expect(feed).toHaveAttribute('data-pinned', '');
    await expect.poll(gap).toBeLessThanOrEqual(1);
    await gesture(page, -200);
    await expect(feed).not.toHaveAttribute('data-pinned', '');
    append('Третья часть');
    await expect(feed.getByText(/Третья часть 5/)).toBeVisible();
    expect(await gap()).toBeGreaterThan(150);
    await expect(feed).not.toHaveAttribute('data-pinned', '');
    await reachEdge(page, feed, 1);
    await expect(feed).toHaveAttribute('data-pinned', '');
    await frames(page, 35);
    append('Конец');
    await expect(feed.getByText(/Конец 5/)).toBeVisible();
    await expect.poll(gap).toBeLessThanOrEqual(1);
  });
}
