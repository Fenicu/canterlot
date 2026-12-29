import type { Page } from '@playwright/test';
import { bootSecondary } from './secondary-fixture';
import { expect, test } from './fixtures';

test('a dispatch after refusal blocks retry in both tabs until fresh confirmation', async ({ page }) => {
  const keys: string[] = [];
  const now = '2026-12-07T10:00:00Z';
  let state = 'refused';
  async function open(tab: Page) {
    await bootSecondary(tab, '/settings', api => {
      api.deployment = 'compose';
      api.hubRelease = {
        ...api.hubRelease, current: '1.3.1', running_sessions: 2,
        latest: { version: '1.4.0', published_at: now, notes_markdown: '' },
        updater: { available: true, revision: 8, last: {
          id: 'previous', request_id: 'previous-request', from: '1.2.2', target: '1.3.0', started_at: now,
          state: 'done', outcome: 'done', sticky_no_restore: false, revision: 8
        } }
      };
    }, '1.3.1');
    await tab.route('**/api/v1/hub-release/apply', route => {
      keys.push(route.request().headers()['idempotency-key']!);
      return route.fulfill({ status: 409, json: {
        error: { code: 'low_disk', message: 'low disk', scope: 'delivery', retry: 'never', correlation_id: 'mock' }
      } });
    });
    await tab.route('**/api/v1/hub-release/requests/*', route => route.fulfill({ json: {
      request_id: route.request().url().split('/').pop(), version: '1.4.0', state,
      reserved_run_id: 'reserve', requested_at: now, observed_at: now, elapsed_source: 'unknown'
    } }));
    await tab.goto('/settings?c=app');
    const card = tab.locator('[data-release-notice]');
    return {
      card,
      refresh: card.getByRole('button', { name: 'Проверить состояние' }),
      offer: card.getByRole('button', { name: 'Обновить установку' }),
      confirm: card.getByRole('button', { name: 'Продолжить' })
    };
  }
  const first = await open(page);
  await first.offer.click();
  await first.confirm.click();
  await expect(first.card).toContainText('Не хватает места');
  await first.offer.click();
  state = 'dispatching';
  await first.confirm.click();
  await expect(first.refresh).toHaveAttribute('aria-busy', 'false');
  await expect(first.card).toContainText('Итог заявки неизвестен');
  await expect(first.offer).toHaveCount(0);
  await expect(first.confirm).toHaveCount(0);
  const tab = await page.context().newPage();
  const second = await open(tab);
  await expect(second.refresh).toHaveAttribute('aria-busy', 'false');
  await expect(second.card).toContainText('Итог заявки неизвестен');
  await expect(second.offer).toHaveCount(0);
  await tab.reload();
  await expect(second.refresh).toHaveAttribute('aria-busy', 'false');
  await expect(second.card).toContainText('Итог заявки неизвестен');
  await expect(second.offer).toHaveCount(0);
  expect(keys).toHaveLength(1);
  state = 'refused';
  await second.refresh.click();
  await second.offer.click();
  await expect(second.card).toContainText('Обновление прервёт 2 сессии');
  expect(keys).toHaveLength(1);
  await second.confirm.click();
  await expect.poll(() => keys.length).toBe(2);
  expect(keys[1]).toBeTruthy();
  expect(keys[1]).not.toBe(keys[0]);
  await tab.close();
});
