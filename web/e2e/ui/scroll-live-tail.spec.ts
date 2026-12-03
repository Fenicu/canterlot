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
async function swipe(page: import('@playwright/test').Page, direction: 'up' | 'down', distance = 1100): Promise<void> {
  const cdp = await page.context().newCDPSession(page);
  try {
    const box = await page.locator('.feed').boundingBox();
    if (!box) throw new Error('Лента не видна');
    const x = box.x + box.width / 2;
    const startY = direction === 'up' ? box.y + box.height * 0.72 : box.y + box.height * 0.28;
    const endY = direction === 'up' ? startY - distance : startY + distance;
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y: startY, id: 1 }] });
    const steps = 8;
    for (let i = 1; i <= steps; i += 1) {
      await cdp.send('Input.dispatchTouchEvent', {
        type: 'touchMove',
        touchPoints: [{ x, y: startY + ((endY - startY) * i) / steps, id: 1 }]
      });
      await page.waitForTimeout(16);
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
  back: () => Promise<void>
): Promise<void> {
  const notes: string[] = [];
  const mark = async (): Promise<number> => page.evaluate(() => performance.now());
  await expect.poll(async () => feed.evaluate((el) => el.hasAttribute('data-pinned')), { timeout: 15_000 }).toBe(true);

  // Разогрев: проход по всей ленте монтирует строки и даёт карточкам устаканить
  // раскладку (команда меряет ширину). Замеряемый возврат идёт уже без этих
  // переходных скачков: видна только работа замера идущего хвоста.
  for (let i = 0; i < 8; i += 1) await away();
  // Инерция прошлого жеста ещё тянет вверх: программный прыжок вниз ждёт её конца.
  await page.waitForTimeout(1200);
  await feed.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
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

  await page.evaluate(() => {
    const el = document.querySelector('.feed') as HTMLElement;
    const samples: Array<{ t: number; top: number; height: number; view: number; pinned: boolean }> = [];
    const events: Array<{ t: number; top: number }> = [];
    const push = () => samples.push({ t: Math.round(performance.now()), top: el.scrollTop, height: el.scrollHeight, view: el.clientHeight, pinned: el.hasAttribute('data-pinned') });
    (window as unknown as { __samples: unknown[] }).__samples = samples;
    (window as unknown as { __events: unknown[] }).__events = events;
    (window as unknown as { __sampler: number }).__sampler = window.setInterval(push, 50);
    el.addEventListener('scroll', () => events.push({ t: Math.round(performance.now()), top: el.scrollTop }), { passive: true });
    push();
  });

  const downStart = await mark();
  for (let i = 0; i < 8; i += 1) await back();
  const downEnd = await mark();
  await feed.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
  });
  await page.waitForTimeout(2500);
  const endMark = await mark();

  const samples = await page.evaluate(
    () => (window as unknown as { __samples: Array<{ t: number; top: number; height: number; view: number; pinned: boolean }> }).__samples
  );
  const events = await page.evaluate(() => (window as unknown as { __events: Array<{ t: number; top: number }> }).__events);
  await page.evaluate(() => window.clearInterval((window as unknown as { __sampler: number }).__sampler));
  const gap = (s: { top: number; height: number; view: number }): number => s.height - s.view - s.top;
  const down = samples.filter((s) => s.t >= downStart - 60 && s.t <= endMark);
  const minGap = Math.min(...down.map(gap));
  const finalGap = gap(samples[samples.length - 1]!);
  const downEvents = events.filter((e) => e.t >= downStart - 60 && e.t <= downEnd);
  let eventAgainst = 0;
  let eventMaxAgainst = 0;
  for (let i = 1; i < downEvents.length; i += 1) {
    const step = downEvents[i]!.top - downEvents[i - 1]!.top;
    if (step < -2) {
      eventAgainst += 1;
      eventMaxAgainst = Math.max(eventMaxAgainst, -step);
    }
  }
  notes.push(`samples=${down.length} minGap=${Math.round(minGap)} finalGap=${Math.round(finalGap)} eventAgainst=${eventAgainst} eventMaxAgainst=${Math.round(eventMaxAgainst)}`);
  await testInfo.attach('scroll-trace', { body: notes.join('\n'), contentType: 'text/plain' });
  expect(minGap, 'низ достижим во время возврата').toBeLessThanOrEqual(2);
  expect(finalGap, 'лента остаётся у низа').toBeLessThanOrEqual(48);
  // Удержание читаемой строки иногда правит прокрутку против жеста, когда строка
  // над окном меняет высоту (карточка встала и перераскладывается). Такое одиночное
  // и небольшое подруливание — не тот рывок из жалобы: там низ отъезжал на экраны
  // и окно прыгало. Граница ловит именно его.
  expect(eventAgainst, 'подруливаний против жеста не больше одного').toBeLessThanOrEqual(1);
  expect(eventMaxAgainst, 'нет рывков против жеста на сотни пикселей').toBeLessThanOrEqual(300);
}

test('возврат к идущему хвосту касанием: низ достижим без рывков', async ({ page }, testInfo) => {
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
    await returnToBottom(page, testInfo, live.feed, away, back);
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

test('возврат к идущему хвосту колесом: низ достижим без рывков', async ({ page }, testInfo) => {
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

/** Длинное рассуждение для схлопывания: после финала остаётся одна строка. */
const COLLAPSE_TEXT = (n: number): string =>
  Array.from({ length: 60 }, (_, i) => `Шаг мысли ${n}.${i + 1}: проверяю модуль и выписываю, что влияет на хвост ленты при прокрутке.`).join('\n');

interface CollapsingTail {
  feed: import('@playwright/test').Locator;
  stop: () => void;
  finish: () => void;
}

/**
 * Хвост хода как у владельца: живое рассуждение, длинный итог под ним и идущий
 * вызов Bash с тикающим счётчиком. Рассуждение дописывается каждые 90 мс, итог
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
  const growth = setInterval(() => {
    try {
      rev += 1;
      const append = [`Поток ${rev}.1: думаю над модулем.`, `Поток ${rev}.2: смотрю связи.`].join('\n');
      for (const thinkId of thinkIds) {
        hub.append(scope, { kind: 'block_delta', conversation_id: id, payload: { block_id: thinkId, base_rev: rev - 1, rev, append: `${append}\n` } });
      }
      hub.flush();
    } catch {
      // Тест уже завершается.
    }
  }, 90);
  return {
    feed,
    stop: () => clearInterval(growth),
    finish: () => {
      thinkIds.forEach((thinkId, n) => {
        const text = COLLAPSE_TEXT(n);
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

test('спуск к низу во время хода: схлопывание выше не возвращает ленту', async ({ page }, testInfo) => {
  test.setTimeout(120_000);
  // Владелец почти у низа спускается колесом, пока идёт ход. В середине спуска
  // рассуждение выше окна заканчивается и складывается строкой: усадка не должна
  // возвращать ленту к месту, откуда жест начался, — жест доводит ленту до низа.
  const tail = await bootCollapsingTail(page, { width: 1440, height: 900 });
  try {
    const box = await tail.feed.boundingBox();
    if (!box) throw new Error('Лента не видна');
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    // Владелец уходит вверх настоящим жестом, пока зазор не станет около полутора экранов.
    for (let i = 0; i < 12; i += 1) {
      const gap = await tail.feed.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
      if (gap >= 1400) break;
      await page.mouse.wheel(0, -300);
      await page.waitForTimeout(250);
    }
    const staged = await tail.feed.evaluate((el) => Math.round(el.scrollHeight - el.clientHeight - el.scrollTop));
    testInfo.attach('staged', { body: `gap=${staged}`, contentType: 'text/plain' });

    await page.evaluate(() => {
      const el = document.querySelector('.feed') as HTMLElement;
      const events: Array<{ t: number; top: number }> = [];
      const t0 = performance.now();
      (window as unknown as { __events: unknown }).__events = events;
      el.addEventListener('scroll', () => events.push({ t: Math.round(performance.now() - t0), top: el.scrollTop }), { passive: true });
    });

    // Спуск тачпадом: мелкие тики без пауз на инерцию. Когда до низа остаётся
    // меньше 850px, рассуждение заканчивается и складывается строкой выше окна:
    // это усадка, а не жест владельца. Дальше — ещё семь тиков к низу.
    let finalized = false;
    let after = -1;
    for (let i = 0; i < 24 && after !== 0; i += 1) {
      await page.mouse.wheel(0, 150);
      await page.waitForTimeout(100);
      if (!finalized) {
        const gap = await tail.feed.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
        if (gap < 850) {
          finalized = true;
          after = 7;
          tail.finish();
        }
      } else {
        after -= 1;
      }
    }
    await page.waitForTimeout(2000);
    const events = await page.evaluate(() => (window as unknown as { __events: Array<{ t: number; top: number }> }).__events);
    const end = await tail.feed.evaluate((el) => ({
      top: Math.round(el.scrollTop),
      gap: Math.round(el.scrollHeight - el.clientHeight - el.scrollTop),
      pinned: el.hasAttribute('data-pinned')
    }));
    let against = 0;
    let maxAgainst = 0;
    for (let i = 1; i < events.length; i += 1) {
      const step = events[i]!.top - events[i - 1]!.top;
      if (step < -2) {
        against += 1;
        maxAgainst = Math.max(maxAgainst, -step);
      }
    }
    testInfo.attach('scroll-trace', {
      body: [`events=${events.length} against=${against} maxAgainst=${Math.round(maxAgainst)} end=${JSON.stringify(end)}`,
        ...events.map((e) => `t=${e.t} top=${Math.round(e.top)}`)].join('\n'),
      contentType: 'text/plain'
    });
    expect(against, 'схлопывание не возвращает ленту против жеста').toBe(0);
    expect(maxAgainst, 'нет рывков против жеста').toBeLessThanOrEqual(100);
    expect(end.gap, 'лента доходит до низа').toBeLessThanOrEqual(48);
    expect(end.pinned, 'низ прижат').toBe(true);
  } finally {
    tail.stop();
  }
});
