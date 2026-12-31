import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce', serviceWorkers: 'block', viewport: { width: 384, height: 800 } });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const MACHINE = '00000000-0000-4000-8000-000000000101';
const ACCOUNT = 'go-main-owner-account-with-long-name';
const MACHINE_NAME = 'workstation-with-long-name-for-phone';
const PROFILE = 'go-main-profile-with-long-name';

function openSettingsRequest(
  hub: FakeHub,
  api: FakeHubApi,
  conversationId: string,
  requestId: string,
  payload: unknown
) {
  hub.append(`conversation:${conversationId}`, {
    kind: 'request_opened',
    conversation_id: conversationId,
    payload: { request_id: requestId, kind: 'settings_change', payload }
  });
}

function permissionsPayload() {
  const before = {
    account: ACCOUNT,
    auto_enabled: false,
    delegates_allowed: false,
    revision: 3,
    lifecycle: { mode: 'named', origin: 'fresh' },
    effective: {
      native_profile_rights: 'separate',
      paid_readiness: 'not_established'
    },
    blockers: [],
    unknowns: ['paid_readiness_not_established'],
    affected: {
      complete: true,
      unissued_operations: { auto: 2, delegate: 1, total: 3 },
      conversations: { bound: 4, with_unissued_operations: 1 },
      explicit_approvals: { pending: 1, granted: 2 },
      schedules: { total: 5, enabled: 3 },
      rules: { total: 6 },
      claimed_or_running: 'not_stopped'
    },
    incomplete: [],
    paid_readiness: 'not_established',
    notice: 'PRIVATE-CHAT-ID',
    machine_id: MACHINE,
    conversation_id: 'PRIVATE-CHAT-ID'
  };
  return {
    setting: 'go_permissions',
    reason: 'Включить управляемое Авто после проверки охвата',
    base_revision: 4,
    before,
    after: {
      ...before,
      auto_enabled: true,
      revision: 4,
      effect: {
        change: `Авто управляемой пары ${ACCOUNT} включается`,
        unissued_operations: 'Существующие неисполненные операции не отменяются.',
        explicit_approvals: 'Разовые одобрения не меняются.',
        conversations: 'Чаты, привязки и очереди не удаляются.',
        schedules: 'Расписания и правила не переписываются.',
        native_profile_rights: 'Права нативного профиля не меняются.',
        paid_readiness: 'Платная готовность не устанавливается.'
      }
    }
  };
}

function pairPayload() {
  const before = {
    linked: false,
    machine_id: MACHINE,
    machine_name: MACHINE_NAME,
    harness: 'opencode',
    profile: PROFILE,
    usage_source: 'usage-main',
    owner_chats: false,
    delegates_allowed: false,
    owner_auto_allowed: false,
    delegate_auto_allowed: false,
    affected: {
      conversations: 'unchanged',
      routes: 'unchanged',
      pending_work: 'unchanged',
      schedules: 'unchanged'
    },
    paid_readiness: 'not_established',
    read_proof: 'PRIVATE-PROOF-TOKEN'
  };
  return {
    setting: 'go_native_pair',
    reason: 'Связать чаты владельца с проверенной парой',
    base_revision: 12,
    before,
    after: {
      ...before,
      linked: true,
      owner_chats: true
    }
  };
}

async function boot(page: Page, api: FakeHubApi, id: string) {
  await installChatRoutes(page, api.hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
}

test('телефонная карточка прав Go решает один раз, не дублируется и показывает применённый исход', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const id = seedConversation(api, { title: 'Согласование прав Go' });
  seedHistory(api, id, 2);
  const requestId = api.id();
  const payload = permissionsPayload();
  openSettingsRequest(hub, api, id, requestId, payload);
  hub.flush();

  await boot(page, api, id);
  const card = page.locator('[data-settings-change][data-setting="go_permissions"]');
  await expect(card).toHaveCount(1);
  await expect(card).toContainText('Права аккаунта Go');
  await expect(card).toContainText(ACCOUNT);
  await expect(card).toContainText('Авто: сейчас — выключено; предлагается — включено');
  await expect(card).toContainText('Неисполненные операции: всего 3 (Авто — 2, делегаты — 1)');
  await expect(card).not.toContainText('PRIVATE-CHAT-ID');
  await expect(card).not.toContainText('PRIVATE-PROOF-TOKEN');

  const overflow = await page.evaluate(() => ({
    page: document.documentElement.scrollWidth - document.documentElement.clientWidth,
    card: (() => {
      const node = document.querySelector<HTMLElement>('[data-settings-change]');
      return node ? node.scrollWidth - node.clientWidth : 0;
    })()
  }));
  expect(overflow.page).toBeLessThanOrEqual(1);
  expect(overflow.card).toBeLessThanOrEqual(1);

  // Повтор того же события открытия не добавляет вторую карточку.
  openSettingsRequest(hub, api, id, requestId, payload);
  hub.flush();
  await expect(card).toHaveCount(1);

  await card.getByRole('button', { name: 'Разрешить' }).click();
  await expect.poll(() => api.decisions.has(requestId)).toBe(true);
  expect(api.decisions.get(requestId)?.decision).toMatchObject({
    kind: 'permission',
    behavior: 'allow'
  });
  await expect(page.locator('[data-outcome="применено"]').first()).toBeVisible();
  await expect(card).toHaveCount(0);

  const appliedHead = page.locator('.applied .head');
  await expect(appliedHead).toContainText('применено');
  await appliedHead.click();
  const appliedCard = page.locator('[data-settings-change][data-setting="go_permissions"]');
  await expect(appliedCard).toHaveCount(1);
  await expect(appliedCard.locator('.outcome')).toHaveText('применено');
  await expect(appliedCard.locator('[data-outcome-detail]')).toHaveCount(0);
  await expect(appliedCard.getByRole('button', { name: 'Разрешить' })).toBeDisabled();
  await expect(appliedCard.getByRole('button', { name: 'Отклонить' })).toBeDisabled();

  // Перезагрузка истории не повторяет карточку и не возвращает её в открытые.
  await page.reload();
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-outcome="применено"]')).toHaveCount(1);
  await expect(page.locator('[data-settings-change][data-setting="go_permissions"]')).toHaveCount(0);
});

test('устаревшая телефонная карточка связки Go просит свежие данные и не выглядит применённой', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  api.decisionAutoProgress = false;
  const id = seedConversation(api, { title: 'Связка профиля Go' });
  seedHistory(api, id, 2);
  const requestId = api.id();
  openSettingsRequest(hub, api, id, requestId, pairPayload());
  hub.flush();

  await boot(page, api, id);
  const card = page.locator('[data-settings-change][data-setting="go_native_pair"]');
  await expect(card).toHaveCount(1);
  await expect(card).toContainText('Связка профиля Go');
  await expect(card).toContainText(MACHINE_NAME);
  await expect(card).toContainText(PROFILE);
  await expect(card).not.toContainText('PRIVATE-PROOF-TOKEN');

  await card.getByRole('button', { name: 'Разрешить' }).click();
  await expect.poll(() => api.decisions.has(requestId)).toBe(true);
  expect(api.decisions.get(requestId)?.decision).toMatchObject({
    kind: 'permission',
    behavior: 'allow'
  });

  hub.append(`conversation:${id}`, {
    kind: 'request_transmitting',
    conversation_id: id,
    payload: { request_id: requestId }
  });
  hub.append(`conversation:${id}`, {
    kind: 'request_closed',
    conversation_id: id,
    payload: { request_id: requestId, reason: 'setting_changed' }
  });
  hub.flush();

  const stale = page.locator('[data-settings-change][data-setting="go_native_pair"]');
  await expect(stale).toHaveCount(1);
  await expect(stale.locator('.outcome')).toHaveText('настройка изменилась');
  await expect(stale.locator('[data-outcome-detail]')).toContainText('свежие данные');
  await expect(stale.getByRole('button', { name: 'Разрешить' })).toBeDisabled();
  await expect(stale.getByRole('button', { name: 'Отклонить' })).toBeDisabled();
  await expect(page.locator('[data-outcome="применено"]')).toHaveCount(0);
});
