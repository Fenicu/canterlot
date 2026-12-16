import { bootSecondary } from './secondary-fixture';
import { expect, test } from './fixtures';

test('UUID можно скопировать, архив не отзывает доступ, возврат его не выдаёт', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: async (value: string) => { document.body.dataset.copiedId = value; } }
    });
  });
  const { ids, api } = await bootSecondary(page, '/machines');
  const card = page.locator('[data-machine-management]');
  await expect(card).toContainText(ids.machine);
  await card.getByRole('button', { name: 'Скопировать UUID машины' }).click();
  await expect(card.getByRole('status')).toHaveText('Скопировано');
  await expect(page.locator('body')).toHaveAttribute('data-copied-id', ids.machine);

  await page.getByRole('button', { name: 'Архивировать машину' }).click();
  await expect(page.locator('.heading h2')).toHaveText('mini');
  expect(api.machines.get(ids.machine)?.management).toMatchObject({ archived: true, access: 'active' });
  await page.getByRole('button', { name: 'Архив машин (1)' }).click();
  await expect(card).toContainText(ids.machine);
  await card.getByRole('button', { name: 'Отозвать доступ' }).click();
  const dialog = page.getByRole('dialog', { name: 'Отозвать доступ?' });
  await expect(dialog).toContainText('workstation');
  await expect(dialog).toContainText(ids.machine);
  await expect(dialog).toContainText('отключится');
  await dialog.getByRole('button', { name: 'Отмена' }).click();
  await expect(dialog).toBeHidden();
  expect(api.machineManagementCalls).toHaveLength(1);
  await card.getByRole('button', { name: 'Отозвать доступ' }).click();
  await dialog.getByRole('button', { name: 'Подтвердить отключение' }).click();
  await expect(card).toContainText('Доступ отозван');
  await expect(card.getByRole('button', { name: 'Отозвать доступ' })).toHaveCount(0);
  expect(api.machineManagementCalls[1]).toMatchObject({
    machine: ids.machine, action: 'revoke',
    body: { confirm_machine_id: ids.machine, confirm_disconnect: true, revision: 2 }
  });

  await card.getByRole('button', { name: 'Восстановить из архива' }).click();
  await expect(page.getByRole('button', { name: 'Архив машин (1)' })).toHaveCount(0);
  await expect(card).toContainText(ids.machine);
  await expect(card).toContainText('Доступ отозван');
  expect(api.machines.get(ids.machine)?.management).toMatchObject({ archived: false, access: 'revoked' });
  expect(new Set(api.machineManagementCalls.map(call => call.key)).size).toBe(3);
});

test('ошибка копирования и отказ хаба видны, отозванный доступ не предполагается', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined });
  });
  const { ids, api } = await bootSecondary(page, '/machines');
  const card = page.locator('[data-machine-management]');
  await card.getByRole('button', { name: 'Скопировать UUID машины' }).click();
  await expect(card.getByRole('status')).toHaveText('Не удалось скопировать');
  await expect(card).toContainText(ids.machine);
  api.machineManagementFailure = 'machine_busy';
  await card.getByRole('button', { name: 'Отозвать доступ' }).click();
  await page.getByRole('button', { name: 'Подтвердить отключение' }).click();
  await expect(page.getByRole('alert').filter({ hasText: 'Дождитесь' })).toBeVisible();
  await expect(card.getByRole('button', { name: 'Отозвать доступ' })).toBeEnabled();
  expect(api.machines.get(ids.machine)?.management).toMatchObject({ archived: false, access: 'active' });
});

test('устаревшая карточка не меняет архив и перечитывает доступ', async ({ page }) => {
  const { ids, api } = await bootSecondary(page, '/machines');
  const card = page.locator('[data-machine-management]');
  await expect(card).toContainText('Доступ разрешён');
  const worker = api.machines.get(ids.machine)!;
  worker.management = { access: 'revoked', archived: false, revision: 3, revoke_supported: true };
  await card.getByRole('button', { name: 'Архивировать машину' }).click();
  await expect(page.getByRole('alert').filter({ hasText: 'Состояние машины изменилось' })).toBeVisible();
  await expect(card).toContainText('Доступ отозван');
  expect(worker.management.archived).toBe(false);
  expect(api.machineManagementCalls).toHaveLength(1);
});

test('архив остаётся доступен без основных машин, защищённый воркер нельзя отозвать', async ({ page }) => {
  await bootSecondary(page, '/machines', api => {
    for (const machine of api.machines.values()) {
      machine.management = { archived: true, access: 'active', revoke_supported: false, revision: 4 };
    }
  });
  await expect(page.locator('[data-machine-management]')).toHaveCount(0);
  await page.getByRole('button', { name: 'Архив машин (2)' }).click();
  await expect(page.getByRole('button', { name: 'Восстановить из архива' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Отозвать доступ' })).toHaveCount(0);
  await page.getByRole('button', { name: 'К основным машинам' }).click();
  await expect(page.locator('[data-machine-management]')).toHaveCount(0);
});
