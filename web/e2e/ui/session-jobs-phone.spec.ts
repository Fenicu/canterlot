import { mkdir } from 'node:fs/promises';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { changeJob, seedJob } from '../../testing/fake-hub/jobs';
import { seedConversation, seedMachine } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

// Задачи на месте после конца хода на телефоне: подпись в шапке и строке списка,
// ожидание отдельно от выполнения, длинное название не ломает раскладку и гаснет в конце.
test.use({ reducedMotion: 'reduce' });

const OWNER = '00000000-0000-4000-8000-0000000000d2';
const NOW = Date.parse('2026-12-10T12:00:00.000Z');
const LONG_TITLE = 'Полная пересборка и проверка всех пакетов рабочего пространства вместе с интеграционными тестами второй машины';
const SHOTS = 'e2e/tmp/session-jobs';

function idle(lastTurnAt: string, preview: string | null = null) {
  return {
    activity: { state: 'idle' as const, evidence: { last_turn_at: lastTurnAt }, since: lastTurnAt },
    last_activity_at: lastTurnAt,
    preview
  };
}

test('задача в фоне видна в списке и шапке, ждёт отдельно от идёт и гаснет после итога', async ({ page }, testInfo) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const machine = seedMachine(api, { name: 'machine-b', accepts_remote_work: true });
  const at = (minutes: number) => new Date(NOW + minutes * 60_000).toISOString();

  const single = seedConversation(api, {
    title: 'Сборка релиза',
    machine: { id: machine.id, name: machine.name },
    ...idle(at(-2), 'Готово: тесты зелёные')
  });
  const long = seedConversation(api, {
    title: 'Длинное название',
    machine: { id: machine.id, name: machine.name },
    ...idle(at(-4))
  });
  const waiting = seedConversation(api, {
    title: 'Ждёт раннера',
    machine: { id: machine.id, name: machine.name },
    ...idle(at(-6))
  });
  const mixed = seedConversation(api, {
    title: 'Несколько задач',
    machine: { id: machine.id, name: machine.name },
    ...idle(at(-8))
  });
  const unrelated = seedConversation(api, {
    title: 'Без задач',
    machine: { id: machine.id, name: machine.name },
    ...idle(at(-10), 'Обычный ответ агента')
  });

  const singleJob = seedJob(api, machine, {
    conversation_id: single,
    state: 'running',
    title: 'Сборка',
    shell: 'npm run build',
    created_at: at(-2),
    started_at: at(-1)
  });
  seedJob(api, machine, {
    conversation_id: long,
    state: 'running',
    title: LONG_TITLE,
    shell: 'npm run build:everything',
    created_at: at(-4),
    started_at: at(-3)
  });
  seedJob(api, machine, {
    conversation_id: waiting,
    state: 'waiting_runner',
    machine_id: null,
    machine_name: null,
    title: 'Сборка на раннере',
    created_at: at(-6)
  });
  const mixedRunning = seedJob(api, machine, {
    conversation_id: mixed,
    state: 'running',
    title: 'Прогон тестов',
    created_at: at(-8),
    started_at: at(-7)
  });
  seedJob(api, machine, { conversation_id: mixed, state: 'queued', title: 'Вторая сборка', created_at: at(-8) });
  seedJob(api, machine, { conversation_id: mixed, state: 'queued', title: 'Третья сборка', created_at: at(-8) });

  await installChatRoutes(page, hub, api, OWNER);
  await mkdir(SHOTS, { recursive: true });

  // Список после конца хода: у каждой сессии своя подпись, у сессии без задач — прежняя строка.
  await page.goto('/sessions');
  await expect(page.locator(`[data-session="${single}"]`)).toContainText('В фоне: Сборка', { timeout: 15_000 });
  await expect(page.locator(`[data-session="${waiting}"]`)).toContainText('В очереди: 1');
  await expect(page.locator(`[data-session="${mixed}"]`)).toContainText('Выполняется: 1 · В очереди: 2');
  await expect(page.locator(`[data-session="${unrelated}"]`)).toContainText('Обычный ответ агента');
  await expect(page.locator(`[data-session="${unrelated}"]`)).not.toContainText('В фоне');
  await page.screenshot({ path: `${SHOTS}/01-list.png`, fullPage: true });

  // Шапка того же разговора: подпись не подменяет состояние и поле ввода принимает текст.
  await page.goto(`/c/${single}`);
  const line = page.locator('.chat-header [data-role="header-jobs"]');
  await expect(line).toHaveText('В фоне: Сборка', { timeout: 15_000 });
  await expect(page.locator('.chat-header [data-role="header-meta"]')).toContainText('Claude');
  await page.screenshot({ path: `${SHOTS}/02-chat.png`, fullPage: false });
  const composer = page.locator('textarea').first();
  if (await composer.count()) {
    await composer.fill('Что с задачей?');
    await expect(composer).toHaveValue('Что с задачей?');
    await composer.fill('');
  }

  // Длинное название остаётся одной строкой и не выдавливает меню шапки.
  await page.goto(`/c/${long}`);
  await expect(page.locator('.chat-header [data-role="header-jobs"]')).toContainText('В фоне: Полная пересборка', { timeout: 15_000 });
  await expect(page.getByRole('button', { name: 'Меню сессии' })).toBeVisible();
  await page.screenshot({ path: `${SHOTS}/03-long-title.png`, fullPage: false });

  // Итог последней задачи гасит только подпись: строка списка возвращается к превью.
  changeJob(hub, api, singleJob.id, { state: 'succeeded', exit_code: 0 });
  await page.goto(`/c/${single}`);
  await expect(page.locator('.chat-header [data-role="header-jobs"]')).toHaveCount(0, { timeout: 15_000 });
  await page.goto('/sessions');
  await expect(page.locator(`[data-session="${single}"]`)).toContainText('Готово: тесты зелёные', { timeout: 15_000 });
  await expect(page.locator(`[data-session="${single}"]`)).not.toContainText('В фоне');
  await page.screenshot({ path: `${SHOTS}/04-cleared.png`, fullPage: true });

  // Смешанная сводка живёт дальше: завершилась одна задача — остальные остаются видны.
  changeJob(hub, api, mixedRunning.id, { state: 'succeeded', exit_code: 0 });
  await page.goto('/sessions');
  await expect(page.locator(`[data-session="${mixed}"]`)).toContainText('В очереди: 2', { timeout: 15_000 });
  await page.screenshot({ path: `${SHOTS}/05-mixed-still-visible.png`, fullPage: true });

  testInfo.attach('session-jobs-list', { path: `${SHOTS}/01-list.png`, contentType: 'image/png' });
  testInfo.attach('session-jobs-chat', { path: `${SHOTS}/02-chat.png`, contentType: 'image/png' });
});
