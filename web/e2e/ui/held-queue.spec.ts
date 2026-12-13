import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedInput } from '../../testing/fake-hub/seed';
import type { HistoryInput } from '../../src/lib/stores/chat.svelte';
import { expect, test } from './fixtures';

// Остановленная очередь на телефоне: счёт и причина видны одной строкой в шапке,
// ждущие сообщения остаются в полосе, а «Продолжить» снимает остановку.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

function queued(api: FakeHubApi, text: string, seq: number): HistoryInput {
  return {
    kind: 'input',
    id: api.id(),
    idempotency_key: api.id(),
    state: 'queued',
    content: [{ type: 'text', text }],
    attachments: [],
    created_seq: String(seq),
    feed_seq: null,
    created_at: new Date().toISOString(),
    retry_of: null,
    origin: null
  };
}

test('очередь остановлена одинаковыми отказами: счёт, причина и «Продолжить»', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const id = seedConversation(api, {
    title: 'Сессия с остановленной очередью',
    queue: {
      queued: 2,
      pause_reasons: [{ reason: 'repeated_failure' }],
      hold_reasons: []
    }
  });
  seedInput(api, id, queued(api, 'Итог первого делегата', 1));
  seedInput(api, id, queued(api, 'Итог второго делегата', 2));
  await installChatRoutes(page, hub, api, OWNER);

  await page.goto(`/c/${id}`);
  const held = page.locator('.chat-header [data-held-queue]');
  await expect(held).toContainText('Ждут 2 сообщения', { timeout: 15_000 });
  await expect(held).toContainText('одна и та же ошибка повторилась три раза подряд');
  // На телефоне ждущие сообщения живут в листе очереди за счётчиком нижнего ряда (#232):
  // открыть его, чтобы убедиться, что сообщения не потерялись вместе с остановкой.
  const phone = await page.evaluate(() => document.documentElement.clientWidth < 704);
  if (phone) {
    // Карточка паузы занимает экран, и точка центра зоны может не принимать нажатие: клик по кнопке напрямую.
    await page.locator('[data-dock="queue"]').dispatchEvent('click');
    await expect(page.getByRole('dialog', { name: 'Очередь сообщений' })).toBeVisible();
  }
  // Ждущие сообщения остаются видимыми, а не теряются вместе с остановкой.
  await expect(page.getByText('Итог первого делегата')).toBeVisible();
  await expect(page.getByText('Итог второго делегата')).toBeVisible();
  if (phone) {
    await page.getByRole('dialog', { name: 'Очередь сообщений' }).getByRole('button', { name: 'Закрыть' }).click();
    await expect(page.getByRole('dialog', { name: 'Очередь сообщений' })).toBeHidden();
  }

  await held.getByRole('button', { name: 'Продолжить', exact: true }).click();
  await expect(held).toBeHidden();
});

test('терминальный отказ подписки называет исход в шапке и в списке', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const id = seedConversation(api, {
    title: 'Сессия с отказом подписки',
    activity: {
      state: 'failed',
      evidence: { reason: 'provider_billing' },
      since: '2026-12-10T12:00:00.000Z'
    },
    queue: {
      queued: 1,
      pause_reasons: [{ reason: 'limit_reached' }, { reason: 'fatal_error' }],
      hold_reasons: []
    }
  });
  seedInput(api, id, queued(api, 'Итог делегата', 1));
  await installChatRoutes(page, hub, api, OWNER);

  await page.goto('/sessions');
  await expect(page.locator(`[data-session="${id}"]`)).toContainText(
    'Ждёт 1 сообщение · подписка провайдера не оплачена или приостановлена: продлите её',
    { timeout: 15_000 }
  );

  await page.goto(`/c/${id}`);
  const held = page.locator('.chat-header [data-held-queue]');
  await expect(held).toContainText(
    'Ждёт 1 сообщение · подписка провайдера не оплачена или приостановлена: продлите её'
  );
  await held.getByRole('button', { name: 'Продолжить', exact: true }).click();
  await expect(held).toBeHidden();
});

test('потеря владельца и restore не предлагают «Продолжить»', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const lost = seedConversation(api, {
    title: 'Потерян владелец',
    queue: { queued: 1, pause_reasons: [{ reason: 'owner_lost' }], hold_reasons: [] }
  });
  api.details.set(lost, {
    ...api.details.get(lost),
    execution: { state: 'owner_lost', live: false }
  });
  seedInput(api, lost, queued(api, 'Итог делегата', 1));
  const restore = seedConversation(api, {
    title: 'Ждёт restore',
    queue: { queued: 1, pause_reasons: [{ reason: 'restore_pending' }], hold_reasons: [] }
  });
  seedInput(api, restore, queued(api, 'Второй итог', 1));
  await installChatRoutes(page, hub, api, OWNER);

  await page.goto(`/c/${lost}`);
  const ownerLost = page.locator('.chat-header [data-held-queue]');
  await expect(ownerLost).toContainText('потерян владелец исполнения', { timeout: 15_000 });
  await expect(ownerLost.getByRole('button', { name: 'Продолжить', exact: true })).toHaveCount(0);

  await page.goto(`/c/${restore}`);
  const restoreLine = page.locator('.chat-header [data-held-queue]');
  await expect(restoreLine).toContainText('ждёт сверки после восстановления');
  await expect(restoreLine.getByRole('button', { name: 'Продолжить', exact: true })).toHaveCount(0);
});
