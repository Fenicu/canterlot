import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const MODEL = 'codex/gpt-6-luna';
const WARNING = 'Ответ сохранится в истории и может попасть в ветку. Не передавайте секреты';

test('codex multiple-choice shows the fixed warning once and submits exact labels once', async ({ page }, testInfo) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, {
    title: 'Проверка множественного выбора',
    model: MODEL,
    harness: { id: 'codex', title: 'Codex', provider: 'openai' }
  });
  const feed = new Feed(api, Date.now() - 60_000);
  const run = api.id();
  feed.input('Задай вопрос о выборе');
  feed.text(run, 'Спрашиваю.');
  api.histories.set(id, feed.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feed.seq));

  const requestId = api.id();
  hub.append(`conversation:${id}`, {
    kind: 'request_opened',
    conversation_id: id,
    payload: {
      request_id: requestId,
      kind: 'question',
      payload: {
        questions: [
          {
            id: 'q0',
            text: 'Что выбрать?',
            header: WARNING,
            options: [{ label: 'Alpha' }, { label: 'Gamma' }],
            multi_select: true,
            allow_custom: false,
            is_secret: false
          }
        ]
      }
    }
  });
  hub.flush();

  let decisionPosts = 0;
  page.on('request', (request) => {
    if (
      request.method() === 'POST' &&
      request.url().endsWith(`/api/v1/conversations/${id}/requests/${requestId}/decision`)
    ) {
      decisionPosts += 1;
    }
  });

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });

  const card = page.locator('.question-card');
  await expect(card).toBeVisible();
  const header = card.locator('.q-header');
  await expect(header).toHaveCount(1);
  await header.scrollIntoViewIfNeeded();
  await expect(header).toBeVisible();
  const headerState = await header.evaluate((element, warning) => {
    const style = getComputedStyle(element);
    const rects = [...element.getClientRects()];
    return {
      text: element.textContent ?? '',
      expected: warning,
      visible:
        style.display !== 'none' &&
        style.visibility !== 'hidden' &&
        Number.parseFloat(style.opacity) > 0 &&
        rects.length > 0 &&
        rects.every(
          (rect) =>
            rect.width > 0 &&
            rect.height > 0 &&
            rect.left >= -1 &&
            rect.right <= window.innerWidth + 1 &&
            rect.top >= -1 &&
            rect.bottom <= window.innerHeight + 1
        )
    };
  }, WARNING);
  expect(headerState.text).toBe(headerState.expected);
  expect(headerState.visible, 'warning header must be fully visible without clipping').toBe(true);
  const warningCountBeforeChoice = await card.evaluate((element, warning) => {
    const text = (element as HTMLElement).innerText.toLowerCase();
    return text.split(warning.toLowerCase()).length - 1;
  }, WARNING);
  expect(warningCountBeforeChoice).toBe(1);

  const options = card.locator('[data-option]');
  await expect(options).toHaveText(['Alpha', 'Gamma']);
  const choose = async (label: string) => {
    const option = card.locator(`[data-option="${label}"]`);
    if (testInfo.project.name === 'phone') await option.tap();
    else await option.click();
  };
  await choose('Gamma');
  await expect(card.locator('[data-option="Gamma"]')).toHaveAttribute('aria-checked', 'true');
  await choose('Alpha');
  await expect(card.locator('[data-option="Alpha"]')).toHaveAttribute('aria-checked', 'true');
  await expect(card.locator('[data-option="Gamma"]')).toHaveAttribute('aria-checked', 'true');
  expect(await card.evaluate((element, warning) => {
    const text = (element as HTMLElement).innerText.toLowerCase();
    return text.split(warning.toLowerCase()).length - 1;
  }, WARNING)).toBe(1);

  const submit = card.locator('button[type=submit]');
  await expect(submit).toBeEnabled();
  const responsePromise = page.waitForResponse(
    (response) =>
      response.request().method() === 'POST' &&
      response.url().endsWith(`/api/v1/conversations/${id}/requests/${requestId}/decision`)
  );
  if (testInfo.project.name === 'phone') await submit.tap();
  else await submit.click();
  const response = await responsePromise;
  expect(response.ok()).toBe(true);
  await expect.poll(() => api.decisions.size).toBe(1);
  expect(api.decisions.get(requestId)?.decision).toEqual({
    kind: 'question',
    answers: { q0: ['Gamma', 'Alpha'] }
  });
  await expect(submit).toBeDisabled();
  expect(decisionPosts).toBe(1);

  await page.screenshot({ path: testInfo.outputPath('codex-multiple-choice.png'), fullPage: true });
});
