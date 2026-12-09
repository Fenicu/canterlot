import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

// Лента простоя у низа: строка расхода под последним ответом меняет высоту, пока
// делегаты дописывают цену хода. Пока палец владельца на ленте, это не должно
// двигать содержимое под пальцем: ни прижатие к низу, ни доводка читаемой строки.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const MAIN = 'claude-opus-5-5';

interface UsageLine {
  model: string;
  agent: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cost_micro_usd: number;
  cost_source: string;
  cost_complete: boolean;
}

interface IdleFeed {
  hub: FakeHub;
  id: string;
  run: string;
  usage: UsageLine[];
  feed: import('@playwright/test').Locator;
  /** Абзац последнего ответа: по нему видно, поехало ли содержимое. */
  anchor: import('@playwright/test').Locator;
}

/** Кадр отрисовки: жест и правка высоты доходят до раскладки к следующему кадру. */
async function frame(page: import('@playwright/test').Page): Promise<void> {
  await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
}

async function bootIdleFeed(page: import('@playwright/test').Page): Promise<IdleFeed> {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Разговор недели' });
  const seed = new Feed(api, Date.now() - 3_600_000);
  const run = api.id();
  for (let turn = 0; turn < 40; turn += 1) {
    seed.input(`Задача ${turn + 1}: разбери модуль`);
    seed.text(run, `Смотрю модуль ${turn + 1}.`);
    seed.call(run, `read-${turn}`, 'Read', { file_path: `/srv/src/модуль-${turn}.ts` }, `1\tстрока модуля ${turn}`);
    seed.text(run, `Модуль ${turn + 1} готов.`);
  }
  seed.text(
    run,
    [
      'Последнюю часть, T3 (приложение), уже запустила.',
      '',
      'Новая маршрутизация сработала как задумано: задачу уровня high отдала DeepSeek, а не savant.',
      '',
      'Сейчас работают пятеро:',
      '',
      '• #572 — нативная ветка, воркер (savant);',
      '• #589 — Artificial Analysis раз в 3 часа и кнопка (savant);',
      '• #590 — скриншоты на настоящих данных (iceman);',
      '• #582 T3 — вход OpenCode в приложении (DeepSeek).'
    ].join('\n')
  );
  api.histories.set(id, seed.items);
  const usage: UsageLine[] = [
    {
      model: MAIN,
      agent: 'orchestrator',
      input_tokens: 1_000_000,
      output_tokens: 100_000,
      cache_read_tokens: 3_000_000,
      cache_write_tokens: 200_000,
      cost_micro_usd: 1_080_000,
      cost_source: 'prices',
      cost_complete: true
    },
    ...['haiku', 'sonnet', 'deepseek', 'gpt'].map((model) => ({
      model,
      agent: 'delegate',
      input_tokens: 1000,
      output_tokens: 100,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      cost_micro_usd: 0,
      cost_source: 'prices',
      cost_complete: true
    }))
  ];
  api.runs.set(run, {
    run_id: run,
    input_id: '',
    started_at: new Date(Date.now() - 600_000).toISOString(),
    finished_at: new Date(Date.now() - 540_000).toISOString(),
    duration_ms: 60_000,
    limit: null,
    parts: [],
    usage
  });
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(seed.seq));

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  const feed = page.locator('.feed');
  await expect(feed).toBeVisible();
  await expect.poll(async () => feed.evaluate((el) => el.hasAttribute('data-pinned')), { timeout: 15_000 }).toBe(true);
  // Оценки непромеренных строк и старшая страница устаканиваются до жеста.
  await frame(page);
  await expect(feed.locator('[data-role="run-cost"]')).toBeVisible();
  const anchor = feed.getByText('Новая маршрутизация сработала как задумано', { exact: false }).first();
  await expect(anchor).toBeVisible();
  await expect.poll(async () => (await geometry({ feed, anchor })).gap).toBe(0);
  return { hub, id, run, usage, feed, anchor };
}

/** Цена хода пришла событием хаба: строка расхода под ответом становится выше или ниже. */
function costUpdate(feed: IdleFeed, hint: boolean): void {
  feed.hub.append(`conversation:${feed.id}`, {
    kind: 'run_cost_updated',
    conversation_id: feed.id,
    payload: {
      run_id: feed.run,
      usage: feed.usage,
      limit: null,
      cache_hint: hint ? { kind: 'rebuilt', idle_minutes: null } : null
    }
  });
  feed.hub.flush();
}

interface Touch {
  send: (type: 'touchStart' | 'touchMove' | 'touchEnd', y: number) => Promise<void>;
  detach: () => Promise<void>;
}

async function touchAt(page: import('@playwright/test').Page, x: number): Promise<Touch> {
  const cdp = await page.context().newCDPSession(page);
  return {
    send: async (type, yy) => {
      await cdp.send('Input.dispatchTouchEvent', {
        type,
        touchPoints: type === 'touchEnd' ? [] : [{ x, y: yy, id: 1 }]
      });
    },    detach: () => cdp.detach()
  };
}

interface Geometry {
  top: number;
  gap: number;
  pinned: boolean;
  anchor: number;
}

async function geometry(feed: Pick<IdleFeed, 'feed' | 'anchor'>): Promise<Geometry> {
  const feedTop = await feed.feed.evaluate((el) => el.getBoundingClientRect().top);
  return {
    top: await feed.feed.evaluate((el) => Math.round(el.scrollTop)),
    gap: await feed.feed.evaluate((el) => Math.round(el.scrollHeight - el.clientHeight - el.scrollTop)),
    pinned: await feed.feed.evaluate((el) => el.hasAttribute('data-pinned')),
    anchor: Math.round((await feed.anchor.boundingBox())!.y - feedTop)
  };
}

test('строка расхода под пальцем у низа не двигает ленту', async ({ page }) => {
  const feed = await bootIdleFeed(page);
  const anchorBox = (await feed.anchor.boundingBox())!;
  const x = anchorBox.x + anchorBox.width / 2;
  const y = anchorBox.y + 10;
  const touch = await touchAt(page, x);

  await touch.send('touchStart', y);
  await frame(page);
  const before = await geometry(feed);
  expect(before.gap, 'лента стоит у низа').toBe(0);

  costUpdate(feed, true);
  await expect(feed.feed.locator('[data-role="cache-hint"]')).toBeVisible();
  await frame(page);
  const grown = await geometry(feed);

  expect(grown.top, 'рост строки расхода не сдвигает прокрутку под пальцем').toBe(before.top);
  expect(grown.anchor, 'содержимое под пальцем стоит на месте').toBe(before.anchor);

  await touch.send('touchEnd', y);
  await touch.detach();
});

test('возврат к низу жестом не прижимает ленту, пока палец на ней', async ({ page }) => {
  const feed = await bootIdleFeed(page);
  const box = (await feed.feed.boundingBox())!;
  const anchorBox = (await feed.anchor.boundingBox())!;
  const x = anchorBox.x + anchorBox.width / 2;
  const y = box.y + box.height * 0.35;
  const touch = await touchAt(page, x);

  await touch.send('touchStart', y);
  // Палец вниз — владелец читает выше низа.
  for (let i = 1; i <= 6; i += 1) {
    await touch.send('touchMove', y + (160 * i) / 6);
    await frame(page);
  }
  const away = await geometry(feed);
  expect(away.gap, 'жест увёл ленту от низа').toBeGreaterThan(80);
  expect(away.pinned).toBe(false);

  // Палец обратно вверх: лента подходит к низу ближе полосы прижатия.
  for (let i = 1; i <= 6; i += 1) {
    await touch.send('touchMove', y + 160 - (130 * i) / 6);
    await frame(page);
  }
  const nearBottom = await geometry(feed);
  expect(nearBottom.gap, 'палец вернул ленту почти к низу').toBeLessThan(48);

  costUpdate(feed, true);
  await expect(feed.feed.locator('[data-role="cache-hint"]')).toBeVisible();
  await frame(page);
  const grown = await geometry(feed);

  expect(grown.pinned, 'под пальцем лента не прижимается').toBe(false);
  expect(grown.top, 'рост под пальцем не тянет ленту к низу').toBe(nearBottom.top);
  expect(grown.anchor, 'содержимое под пальцем стоит на месте').toBe(nearBottom.anchor);

  await touch.send('touchEnd', y);
  await expect.poll(async () => (await geometry(feed)).pinned).toBe(true);
  await touch.detach();
});
