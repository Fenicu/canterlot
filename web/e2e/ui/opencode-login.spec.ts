import { expect, test } from './fixtures';
import { bootSecondary } from './secondary-fixture';
import type { MachineRecord } from '../../src/lib/stores/machines.svelte';

test('вход OpenCode: плашка, лист, событие и продолжение сессий', async ({ page }) => {
  const booted = await bootSecondary(page, '/machines', (api) => {
    const machine = [...api.machines.values()].find((item) => item.name === 'workstation')!;
    const opencode: MachineRecord['harnesses'][number] = {
      id: 'opencode',
      title: 'OpenCode',
      provider: 'opencode',
      auth: 'required',
      auth_reason: null,
      models: [{ id: 'opencode-go/muse-spark', title: 'Muse Spark', efforts: ['default'] }],
      permission_modes: ['owner', 'ask', 'bypass', 'read_only']
    };
    machine.harnesses = [...machine.harnesses, opencode];
  });
  const machine = [...booted.api.machines.values()].find((item) => item.name === 'workstation')!;

  const banner = page.locator('[data-login-lost]');
  await expect(banner).toContainText('OpenCode на workstation потерял вход');
  await banner.getByRole('button', { name: 'Войти в OpenCode' }).click();

  const sheet = page.locator('[data-opencode-login]');
  await expect(sheet).toBeVisible();
  await expect(sheet).toHaveAttribute('data-state', 'pending');
  await expect(sheet.locator('[data-login-link]')).toHaveAttribute('href', /opencode\.ai/);
  await expect(sheet.locator('[data-login-code]')).toContainText('ABCD-EFGH');
  await expect(sheet.locator('[data-login-countdown]')).toContainText('Осталось');
  // Переключатель виден уже во время входа.
  await expect(sheet.getByRole('switch')).toBeChecked();

  booted.api.completeLogin(machine.id);

  await expect(sheet.locator('[data-login-account]')).toHaveText('Подключено: owner@example.com');
  await expect(sheet.locator('[data-login-resume]')).toHaveText('Продолжить 2 упавшие сессии');
  await expect(sheet.getByRole('switch')).toBeChecked();
  await sheet.getByRole('switch').click();
  await expect(sheet.getByRole('switch')).not.toBeChecked();
  await expect
    .poll(() => booted.api.loginCalls.filter((call) => call.method === 'PATCH').at(-1)?.resume)
    .toBe(false);
  await expect(
    booted.api.loginCalls.filter((call) => call.method === 'POST').every((call) => call.resume === null)
  ).toBe(true);
  await expect(banner).toHaveCount(0);
});
