import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

async function openChat(page: Page) {
  const hub = new FakeHub({ journalRetention: 300 });
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'История' });
  const other = seedConversation(api, { title: 'Соседняя сессия' });
  const scope = `conversation:${id}`;
  const source = new Feed(api, Date.parse('2026-10-28T08:00:00Z'));
  for (let i = 1; i <= 230; i++) source.input(i === 70 ? 'Подсолнух' : `Запрос ${i}`);
  const run = api.id();
  for (let i = 1; i <= 35; i++) source.text(run, `Раздел ${i}\n\nАбзац ${i}\n\nВывод ${i}`);
  api.histories.set(id, source.items);
  hub.reach(scope, String(source.seq));
  // Обычная страница хаба, в отличие от заглушки, возрастает и даёт указатель только по ходу запроса.
  const history = api.history.bind(api);
  api.history = async (conversation, query = {}) => {
    const result = await history(conversation, query);
    if (query.around) return result;
    result.items.reverse();
    if (query.after) result.next_before = null;
    else result.next_after = null;
    return result;
  };
  hub.setSnapshot(scope, () => {
    const data = api.conversationData(id);
    data.history!.items.reverse();
    data.history!.next_after = null;
    return data;
  });
  await installChatRoutes(page, hub, api, '00000000-0000-4000-8000-0000000000d1');
  await page.goto(`/c/${id}`);
  await expect(page.locator('.screen[data-ready]')).toBeVisible();
  const feed = page.locator('.feed');
  await expect(feed).toHaveAttribute('data-loaded', '100');
  await expect.poll(() => hub.subscribed(scope)).toBe(true);

  async function resume(duringSnapshot?: () => Promise<void>) {
    const started = Promise.withResolvers<void>();
    const pending = Promise.withResolvers<void>();
    if (duringSnapshot) {
      await page.route(`**/conversations/${id}/snapshot*`, async (route) => {
        started.resolve();
        await pending.promise;
        await route.fallback();
      });
    }
    await page.evaluate(() => {
      Object.defineProperty(document, 'visibilityState', { configurable: true, value: 'hidden' });
      Object.defineProperty(document, 'hidden', { configurable: true, value: true });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    hub.chaos.cut();
    for (let n = 0; n < 350; n++) source.input(`Пропущено ${n}`);
    const live = source.block({ content: 'Начало ответа', state: 'streaming', input_command_id: api.id() });
    hub.reach(scope, String(source.seq));
    await page.evaluate(() => {
      Reflect.deleteProperty(document, 'visibilityState');
      Reflect.deleteProperty(document, 'hidden');
      document.dispatchEvent(new Event('visibilitychange'));
    });
    if (duringSnapshot) {
      await started.promise;
      try { await duringSnapshot(); }
      finally { pending.resolve(); }
    }
    await expect.poll(() => hub.subscribed(scope)).toBe(true);
    hub.append(scope, {
      kind: 'block_delta', conversation_id: id,
      payload: { block_id: live.id, base_rev: 1, rev: 2, append: ' после возврата' }
    });
    hub.flush();
    live.content += ' после возврата';
    live.rev++;
    live.content_bytes = new TextEncoder().encode(live.content).length;
  }
  function delayRestore() {
    const pending = Promise.withResolvers<void>();
    const fetch = api.history.bind(api);
    const centers: string[] = [];
    api.history = async (id, query) => {
      if (query?.around) {
        centers.push(query.around);
        await pending.promise;
      }
      return fetch(id, query);
    };
    return { centers, release: pending.resolve };
  }
  return { feed, resume, other, delayRestore };
}

async function searchHistory(page: Page) {
  await page.getByRole('button', { name: 'Меню сессии' }).click();
  await page.getByRole('menuitem', { name: 'Искать в этой сессии' }).click();
  await page.getByRole('searchbox', { name: 'Поиск по сообщениям' }).fill('Подсолнух');
  await page.locator('[data-search-hit]').click();
}

for (const returning of [false, true]) {
  test(`запоздалый снимок сохраняет ${returning ? 'возврат вниз' : 'переход из поиска'}`, async ({ page }) => {
    const { feed, resume } = await openChat(page);
    const target = feed.getByText('Подсолнух', { exact: true });
    const latest = page.getByRole('button', { name: 'К последним сообщениям' });
    if (returning) {
      await searchHistory(page);
      await expect(target).toBeInViewport();
    }
    const started = Promise.withResolvers<void>();
    const pending = Promise.withResolvers<void>();
    const queries: string[] = [];
    await page.route('**/conversations/*/history*', async (route) => {
      const query = new URL(route.request().url()).searchParams;
      queries.push(query.get('around') ?? 'tail');
      started.resolve();
      await pending.promise;
      await route.fallback();
    });
    try {
      await resume(async () => {
        if (returning) await latest.click();
        else await searchHistory(page);
        await started.promise;
      });
    } finally {
      pending.resolve();
    }
    if (!returning) {
      await expect(target).toBeInViewport();
      await expect(feed).not.toHaveAttribute('data-pinned');
      await latest.click();
    }
    await expect(feed.getByText('Начало ответа после возврата')).toBeInViewport();
    await expect(feed).toHaveAttribute('data-pinned', '');
    expect(queries).toEqual(returning ? ['tail'] : ['70', 'tail']);
  });
}

for (const search of [false, true]) {
  test(`после фона сохраняет место чтения ${search ? 'из поиска' : 'внутри длинного ответа'}`, async ({ page }) => {
    const { feed, resume, delayRestore } = await openChat(page);
    if (search) {
      await searchHistory(page);
      await expect(feed.getByText('Подсолнух', { exact: true })).toBeInViewport();
    }
    const text = feed.getByText(search ? 'Запрос 72' : 'Абзац 23', { exact: true });
    await expect(text).toBeAttached();
    const expected = await text.evaluate((node) => {
      const host = node.closest('.feed')!;
      host.dispatchEvent(new WheelEvent('wheel', { deltaY: -1 }));
      const start = node.getBoundingClientRect().top - host.getBoundingClientRect().top;
      const delta = Math.round(start + 7);
      host.scrollTop += delta;
      return start - delta;
    });
    await expect(feed).not.toHaveAttribute('data-pinned');
    const top = () => text.evaluate((node) => node.getBoundingClientRect().top - node.closest('.feed')!.getBoundingClientRect().top);
    await expect.poll(top).toBeCloseTo(expected, 0);
    await expect(page.getByRole('button', { name: 'К последним сообщениям' })).toBeVisible();
    const { centers, release } = delayRestore();
    await resume();
    await expect.poll(() => centers).toEqual([search ? '72' : '253']);
    if (!search) {
      // Настоящее движение во время запроса должно остаться после замены окна.
      await feed.hover();
      await page.mouse.wheel(0, 30);
      await expect.poll(top).toBeCloseTo(expected - 30, 0);
    }
    const before = await top();
    const response = page.waitForResponse((response) => new URL(response.url()).searchParams.has('around'));
    release();
    await response;
    await expect(feed).toHaveAttribute('data-loaded', '80');
    await expect.poll(async () => Math.abs(await top() - before)).toBeLessThan(2);
    const jump = page.getByRole('button', { name: 'К последним сообщениям' });
    if (search) {
      await jump.press('Enter');
    } else {
      // От последней записи окна (313) до хвоста (616) — ещё четыре страницы.
      const after: string[] = [];
      page.on('request', (request) => {
        const url = new URL(request.url());
        if (url.pathname.endsWith('/history')) after.push(url.searchParams.get('after') ?? '');
      });
      for (const loaded of [180, 280, 380, 383]) {
        await feed.evaluate((node) => { node.scrollTop = node.scrollHeight - node.clientHeight - 80; });
        await expect(feed).toHaveAttribute('data-loaded', String(loaded));
      }
      await page.getByRole('button', { name: 'К новым сообщениям' }).click();
      expect(after).toEqual(['313', '413', '513', '613']);
    }
    await expect(feed.getByText('Начало ответа после возврата')).toBeInViewport();
    await expect(feed).toHaveAttribute('data-pinned', '');
  });
}

test('повтор старшей страницы сохраняет текст и не зацикливается', async ({ page, isMobile }) => {
  const { feed } = await openChat(page);
  const retry = Promise.withResolvers<void>();
  let attempts = 0;
  await page.route('**/history?*before=*', async (route) => {
    if (++attempts === 1) return route.fulfill({ status: 503, json: {} });
    await retry.promise;
    await route.fallback();
  });
  await feed.evaluate((node) => {
    node.dispatchEvent(new WheelEvent('wheel', { deltaY: -1 }));
    node.scrollTop = 0;
  });
  const button = page.getByRole('button', { name: 'Повторить загрузку' });
  await expect(button).toBeVisible();
  expect(attempts).toBe(1);
  const first = feed.getByText('Запрос 166', { exact: true });
  const top = () => first.evaluate((node) => node.getBoundingClientRect().top);
  const before = await top();
  if (isMobile) await button.tap();
  else await button.press('Enter');
  await expect(page.getByText('Загружаю историю…')).toBeVisible();
  await expect(button).toBeHidden();
  retry.resolve();
  await expect(feed).toHaveAttribute('data-loaded', '200');
  await expect.poll(async () => Math.abs(await top() - before)).toBeLessThan(2);
  expect(attempts).toBe(2);
  await expect(page.getByText('Загружаю историю…')).toBeHidden();
});

for (const change of [false, true]) {
  test(`${change ? 'смена чата' : 'возврат вниз'} отменяет восстановление при живом ответе`, async ({ page, isMobile }) => {
    const { feed, resume, other, delayRestore } = await openChat(page);
    const { centers, release } = delayRestore();
    await feed.hover();
    await page.mouse.wheel(0, -650);
    await expect(feed).not.toHaveAttribute('data-pinned');
    await resume();
    await expect.poll(() => centers).toHaveLength(1);
    if (change) {
      if (isMobile) await page.getByRole('link', { name: 'Все сессии' }).click();
      await page.locator(`a[href="/c/${other}"]`).first().click();
      await expect(page.locator('[data-feed-empty]')).toBeVisible();
    } else {
      const jump = page.getByRole('button', { name: 'К последним сообщениям' });
      if (isMobile) await jump.tap();
      else await jump.press('Enter');
      await expect(feed.getByText('Начало ответа после возврата')).toBeInViewport();
    }
    const reply = page.waitForResponse((response) => new URL(response.url()).searchParams.has('around'));
    release();
    await reply;
    await expect(feed).toHaveAttribute('data-loaded', change ? '0' : '100');
    await expect(feed).toHaveAttribute('data-pinned', '');
  });
}
