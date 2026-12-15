import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, resizeViewport, test } from './fixtures';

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

test.describe('codex multiple-choice after a mobile send', () => {
  test.use({ reducedMotion: 'reduce' });

  test('first tap on Blue survives composer blur and submits Blue then Red once', async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== 'phone', 'нужен сенсорный телефонный Chromium');
    const hub = new FakeHub();
    const api = new FakeHubApi(hub);
    const machineId = api.id();
    seedMachine(api, {
      id: machineId,
      name: 'workstation',
      harnesses: [
        {
          id: 'codex',
          title: 'Codex',
          provider: 'openai',
          models: [{ id: 'gpt-6-luna', title: 'GPT-6 Luna', efforts: ['medium'] }],
          permission_modes: ['owner']
        }
      ]
    });
    const id = seedConversation(api, {
      title: 'Проверка первого касания',
      model: MODEL,
      harness: { id: 'codex', title: 'Codex', provider: 'openai' },
      machine: { id: machineId, name: 'workstation' }
    });
    api.histories.set(id, []);
    api.bindConversation(id);

    const requestId = api.id();
    let decisionPosts = 0;
    const decisionBodies: unknown[] = [];
    let inputPosts = 0;
    page.on('request', (request) => {
      if (request.method() !== 'POST') return;
      if (request.url().endsWith(`/api/v1/conversations/${id}/inputs`)) inputPosts += 1;
      if (request.url().endsWith(`/api/v1/conversations/${id}/requests/${requestId}/decision`)) {
        decisionPosts += 1;
        decisionBodies.push(request.postDataJSON());
      }
    });

    await installChatRoutes(page, hub, api, OWNER);
    await page.goto(`/c/${id}`);
    await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
    await resizeViewport(page, { width: 384, height: 832 });

    const composer = page.locator('[data-composer]');
    const field = page.getByRole('textbox', { name: 'Сообщение' });
    await expect(composer).toHaveAttribute('data-compact-phone', '');
    await field.tap();
    await expect(field).toBeFocused();
    await expect(composer).not.toHaveAttribute('data-compact-phone', /.*/);
    await field.pressSequentially('Привет');
    await expect(field).toHaveValue('Привет');

    const send = page.locator('[data-composer] .send');
    const sendBox = await send.boundingBox();
    expect(sendBox).not.toBeNull();
    await page.touchscreen.tap(sendBox!.x + sendBox!.width / 2, sendBox!.y + sendBox!.height / 2);
    await expect.poll(() => inputPosts).toBe(1);
    await expect(field).toHaveValue('');
    await expect(field).toBeFocused();
    await expect(composer).not.toHaveAttribute('data-compact-phone', /.*/);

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
              text: 'Какой цвет выбрать?',
              header: WARNING,
              options: [{ label: 'Red' }, { label: 'Green' }, { label: 'Blue' }],
              multi_select: true,
              allow_custom: false,
              is_secret: false
            }
          ]
        }
      }
    });
    hub.flush();

    const card = page.locator('.question-card');
    await expect(card).toBeVisible();
    await expect(card.locator('.q-header')).toHaveCount(1);
    await expect(card.locator('.q-header')).toHaveText(WARNING);
    const options = card.locator('[data-option]');
    await expect(options).toHaveText(['Red', 'Green', 'Blue']);
    await expect(field).toBeFocused();
    await expect(composer).not.toHaveAttribute('data-compact-phone', /.*/);

    await page.evaluate(() => {
      const trace: string[] = [];
      (window as unknown as { __tapTrace: string[] }).__tapTrace = trace;
      const describe = (target: EventTarget | null): string => {
        if (!(target instanceof Element)) return String(target);
        if (target.matches('textarea')) return 'textarea';
        const option = target.closest('[data-option]');
        if (option) return `option:${option.getAttribute('data-option')}`;
        if (target.matches('button[type="submit"]')) return 'submit';
        return `${target.tagName.toLowerCase()}${target.className ? `.${String(target.className).split(/\s+/).join('.')}` : ''}`;
      };
      for (const type of ['pointerdown', 'pointerup', 'mousedown', 'mouseup', 'click', 'focusin', 'focusout']) {
        document.addEventListener(type, (event) => trace.push(`${type}:${describe(event.target)}`), true);
      }
    });

    const targetAt = async (locator: import('@playwright/test').Locator) =>
      locator.evaluate((element) => {
        const button = element as HTMLButtonElement;
        const rect = button.getBoundingClientRect();
        const x = rect.left + rect.width / 2;
        const y = rect.top + rect.height / 2;
        const hit = document.elementFromPoint(x, y);
        return {
          x,
          y,
          top: rect.top,
          bottom: rect.bottom,
          left: rect.left,
          right: rect.right,
          width: rect.width,
          height: rect.height,
          hitInside: hit instanceof Element && (hit === button || button.contains(hit)),
          disabled: button.disabled,
          textareaFocused: document.activeElement === document.querySelector('[data-composer] textarea'),
          viewportWidth: window.innerWidth,
          viewportHeight: window.innerHeight
        };
      });

    const blue = card.locator('[data-option="Blue"]');
    const blueBefore = await targetAt(blue);
    expect(blueBefore.disabled).toBe(false);
    expect(blueBefore.textareaFocused, 'textarea must still be focused right before the first tap').toBe(true);
    expect(blueBefore.height).toBeGreaterThanOrEqual(44);
    expect(blueBefore.x).toBeGreaterThan(0);
    expect(blueBefore.x).toBeLessThan(blueBefore.viewportWidth);
    expect(blueBefore.top).toBeGreaterThanOrEqual(0);
    expect(blueBefore.bottom).toBeLessThanOrEqual(blueBefore.viewportHeight);
    expect(blueBefore.hitInside, 'Blue center must be the unobscured hit target before the tap').toBe(true);

    await page.touchscreen.tap(blueBefore.x, blueBefore.y);
    const trace = await page.evaluate(() => (window as unknown as { __tapTrace?: string[] }).__tapTrace ?? []);
    expect(trace).toContain('pointerdown:option:Blue');
    expect(trace).toContain('mouseup:option:Blue');
    expect(trace).toContain('click:option:Blue');
    await expect(blue).toHaveAttribute('aria-checked', 'true');
    await expect(card.locator('[data-option="Red"]')).toHaveAttribute('aria-checked', 'false');
    await expect(card.locator('[data-option="Green"]')).toHaveAttribute('aria-checked', 'false');
    await expect(blue).toHaveAttribute('data-selected', '');
    expect(decisionPosts, 'no decision may be posted before pressing Ответить').toBe(0);
    expect(api.decisions.size).toBe(0);
    const submit = card.locator('button[type=submit]');
    await expect(submit).toBeEnabled();
    expect(await composer.getAttribute('data-compact-phone')).toBe('');

    const red = card.locator('[data-option="Red"]');
    const redBefore = await targetAt(red);
    expect(redBefore.hitInside).toBe(true);
    await page.touchscreen.tap(redBefore.x, redBefore.y);
    await expect(red).toHaveAttribute('aria-checked', 'true');
    await expect(blue).toHaveAttribute('aria-checked', 'true');
    await expect(card.locator('[data-option="Green"]')).toHaveAttribute('aria-checked', 'false');
    expect(decisionPosts).toBe(0);

    const responsePromise = page.waitForResponse(
      (response) =>
        response.request().method() === 'POST' &&
        response.url().endsWith(`/api/v1/conversations/${id}/requests/${requestId}/decision`)
    );
    const submitBefore = await targetAt(submit);
    expect(submitBefore.disabled).toBe(false);
    expect(submitBefore.height).toBeGreaterThanOrEqual(44);
    expect(submitBefore.hitInside).toBe(true);
    await page.touchscreen.tap(submitBefore.x, submitBefore.y);
    const response = await responsePromise;
    expect(response.ok()).toBe(true);
    await expect.poll(() => api.decisions.size).toBe(1);
    expect(api.decisions.get(requestId)?.decision).toEqual({
      kind: 'question',
      answers: { q0: ['Blue', 'Red'] }
    });
    expect(decisionPosts).toBe(1);
    expect(decisionBodies).toHaveLength(1);
    await expect(submit).toBeDisabled();

    await expect(composer).toHaveAttribute('data-compact-phone', '');
    await field.tap();
    await expect(field).toBeFocused();
    await expect(composer).not.toHaveAttribute('data-compact-phone', /.*/);
    await field.pressSequentially('Готово');
    await expect(field).toHaveValue('Готово');
  });
});
