import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

test.use({ viewport: { width: 390, height: 844 } });

const OWNER = '00000000-0000-4000-8000-0000000000d1';
const MODEL = 'pi/gpt-6.1-astra';

function openRequest(hub: FakeHub, api: FakeHubApi, id: string, kind: string, payload: unknown): string {
  const requestId = api.id();
  hub.append(`conversation:${id}`, { kind: 'request_opened', conversation_id: id, payload: { request_id: requestId, kind, payload } });
  hub.flush();
  return requestId;
}

test('pi codemode shows each action immediately and keeps permission approval actionable', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Проверка ленты', model: MODEL, harness: { id: 'pi', title: 'Pi', provider: 'openai-codex' } });
  const feed = new Feed(api, Date.now() - 60_000);
  const run = api.id();

  feed.input('Проверь документацию и настройки');
  feed.text(run, 'Сверяю документацию и настройки.');
  const scriptId = feed.call(run, 'script', 'codemode', { code: "const docs = await tools.context7['query-docs']({library:'uv'});\nconst cfg = await tools.canterlot.settings();\nreturn {docs,cfg};" }, 'готово');
  feed.call(run, 'docs', 'mcp__context7__query-docs', { libraryId: '/astral-sh/uv', query: 'workspace settings' }, '{"ok":true}', { parent_block_id: scriptId });
  feed.call(run, 'settings', 'mcp__canterlot__canterlot_settings', { setting: 'limit_display' }, '{"setting":"limit_display"}', { parent_block_id: scriptId });
  feed.text(run, 'Готово.');

  api.histories.set(id, feed.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feed.seq));

  const requestId = openRequest(hub, api, id, 'permission', { tool_name: 'Bash', description: 'Запустить тесты', command: 'cargo test' });

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });

  // Обёртки скрипта нет: оба действия стоят обычными карточками сразу.
  await expect(page.locator('[data-card="script.run"]')).toHaveCount(0);
  await expect(page.locator('[data-card="context7.query-docs"]')).toHaveCount(1);
  await expect(page.locator('[data-card="canterlot.settings"]')).toHaveCount(1);
  await expect(page.locator('[data-card="context7.query-docs"]')).toBeVisible();
  await expect(page.locator('[data-card="canterlot.settings"]')).toBeVisible();
  await expect(page.getByText('Скрипт: 2 вызова')).toHaveCount(0);

  // Запрос разрешения открыт и доступен для действия без раскрытия скрипта.
  const allow = page.getByRole('button', { name: 'Разрешить' });
  await expect(allow).toBeVisible();
  await expect(allow).toBeEnabled();
  await expect(page.getByRole('button', { name: 'Разрешить' })).toHaveCount(1);

  await allow.click();

  await expect.poll(() => api.decisions.has(requestId)).toBe(true);
  expect(api.decisions.get(requestId)?.decision).toMatchObject({ kind: 'permission', behavior: 'allow' });
  expect(api.decisions.size).toBe(1);

  // Решение владельца не прячет и не дублирует действия.
  await expect(page.locator('[data-card="context7.query-docs"]')).toHaveCount(1);
  await expect(page.locator('[data-card="canterlot.settings"]')).toHaveCount(1);
  await expect(page.locator('[data-card="script.run"]')).toHaveCount(0);

  await page.screenshot({ path: test.info().outputPath('script-actions-phone.png'), fullPage: true });
});

test('pi codemode keeps every child visible including a failed call among reads', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Проверка ошибок', model: MODEL, harness: { id: 'pi', title: 'Pi', provider: 'openai-codex' } });
  const feed = new Feed(api, Date.now() - 60_000);
  const run = api.id();

  feed.input('Собери данные');
  const scriptId = feed.call(run, 'script', 'codemode', { code: "await tools.canterlot.memory_search({query:'x'});\nawait tools.shell.exec({command:'false'});" }, 'готово');
  feed.call(run, 'search1', 'read', { path: '/srv/a.txt' }, 'a', { parent_block_id: scriptId });
  feed.call(run, 'search2', 'read', { path: '/srv/b.txt' }, 'b', { parent_block_id: scriptId });
  feed.call(run, 'failed', 'bash', { command: 'false' }, '<tool_use_error>boom</tool_use_error>', { parent_block_id: scriptId });

  api.histories.set(id, feed.items);
  api.bindConversation(id);
  api.hub.reach(`conversation:${id}`, String(feed.seq));

  await installChatRoutes(page, hub, api, OWNER);
  await page.goto(`/c/${id}`);
  await expect(page.locator('[data-ready]').first()).toBeVisible({ timeout: 15_000 });

  // Ни строки скрипта, ни общей сводки: каждый вызов стоит своей карточкой.
  await expect(page.locator('[data-card="script.run"]')).toHaveCount(0);
  await expect(page.locator('[data-card="file.read"]')).toHaveCount(2);
  await expect(page.getByText('Изучила код')).toHaveCount(0);
  const failed = page.locator('[data-card="shell.exec"]');
  await expect(failed).toBeVisible();
  await expect(failed).toContainText('Команда');

  await page.screenshot({ path: test.info().outputPath('script-actions-error-phone.png'), fullPage: true });
});
