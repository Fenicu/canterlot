import type { Locator, Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Раскладку и попадание указателя jsdom не считает: проверка только в браузере.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d1';

async function bootChat(page: Page, viewport: { width: number; height: number }): Promise<Locator> {
  await page.setViewportSize(viewport);
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Проверка строк задач' });
  await installChatRoutes(page, hub, api, OWNER);
  await page.addInitScript(() => localStorage.removeItem('canterlot.todo-open'));
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });
  api.pushTodo(id, [
    { status: 'completed', text: 'Собрать данные' },
    { status: 'in_progress', text: 'Проверить отчёт' },
    { status: 'pending', text: 'Отправить' }
  ]);
  hub.flush();
  // На телефоне строку задач заменяет зона «Задачи» в общем нижнем ряде: пункты открываются листом (#232).
  const strip = page.locator('section.todo button.slim, [data-dock="todo"]').first();
  await expect(strip).toBeVisible({ timeout: 15_000 });
  if (await page.locator('section.todo button.slim').count()) {
    await expect(strip).toHaveAttribute('aria-expanded', 'false');
  }
  return strip;
}

/** Нажатие на стрелку: проверяем цель под указателем в момент зажатия и результат отпускания. */
async function pressChevron(page: Page, strip: Locator): Promise<boolean> {
  const box = await strip.locator('.chevron').boundingBox();
  if (!box) throw new Error('Стрелка строки задач не видна');
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  const underPointer = await page.evaluate(
    ({ x, y }) => Boolean(document.elementFromPoint(x, y)?.closest('button.slim')),
    { x, y }
  );
  await page.mouse.up();
  return underPointer;
}

for (const [name, viewport] of [
  ['широкий экран', { width: 1280, height: 800 }],
  ['телефон', { width: 390, height: 844 }]
] as const) {
  test(`стрелка строки задач раскрывает и свёртывает список: ${name}`, async ({ page }) => {
    const strip = await bootChat(page, viewport);
    if (name === 'телефон') {
      // Зона задач в нижнем ряде открывает лист со списком; закрытие возвращает ряд на место.
      const sheet = page.getByRole('dialog').filter({ hasText: 'Задачи' });
      await strip.click();
      await expect(sheet).toBeVisible({ timeout: 15_000 });
      await expect(sheet.getByText('Проверить отчёт').first()).toBeVisible();
      await sheet.getByRole('button', { name: 'Закрыть' }).click();
      await expect(sheet).toBeHidden({ timeout: 15_000 });
      await strip.click();
      await expect(sheet).toBeVisible({ timeout: 15_000 });
      return;
    }
    expect(await pressChevron(page, strip), 'зажатие уводит строку из-под указателя').toBe(true);
    await expect(strip).toHaveAttribute('aria-expanded', 'true');
    expect(await pressChevron(page, strip), 'зажатие уводит строку из-под указателя').toBe(true);
    await expect(strip).toHaveAttribute('aria-expanded', 'false');
  });
}

test('список Codex и доска плана независимы после перезагрузки на телефоне', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, {
    title: 'Проверка отчёта',
    model: 'gpt-6-luna',
    harness: { id: 'codex', title: 'Codex', provider: 'codex' }
  });
  api.pushPlanTask({ orchestrator_id: id, title: 'Подготовить выпуск', state: 'in_review' });
  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  const plan = page.locator('[data-dock="plan"]');
  const todo = page.locator('[data-dock="todo"]');
  await expect(plan).toContainText('0/1');
  await expect(todo).toBeHidden();
  api.pushTodo(id, [{ status: 'in_progress', text: 'Сверить итог' }]);
  hub.flush();
  await expect(todo).toContainText('0/1');
  api.pushTodo(id, [
    { status: 'completed', text: 'Сверить итог' },
    { status: 'in_progress', text: 'Проверить строки' },
    { status: 'cancelled', text: 'Повторить выгрузку' }
  ]);
  hub.flush();
  await expect(todo).toContainText('1/2');
  await page.reload();
  await expect(todo).toContainText('1/2');
  await expect(plan).toContainText('0/1');
  await todo.click();
  const sheet = page.getByRole('dialog', { name: 'Задачи' });
  await expect(sheet.getByText('Сверить итог')).toBeVisible();
  await expect(sheet.getByText('Проверить строки')).toBeVisible();
  await expect(sheet.getByText('Повторить выгрузку')).toBeVisible();
  await expect(sheet.getByText('Подготовить выпуск')).toHaveCount(0);
  await sheet.getByRole('button', { name: 'Закрыть' }).click();
  api.pushTodo(id, []);
  hub.flush();
  await expect(todo).toBeHidden();
  await plan.click();
  await expect(page.locator('[data-role="plan-tab"]')).toContainText('Подготовить выпуск');
});
