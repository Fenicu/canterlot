import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce', serviceWorkers: 'block' });

const OWNER = '00000000-0000-4000-8000-000000000701';
const TASK_TITLE = 'Сверить формат каталога';
const ARCHIVED_TITLE = 'Закрыть черновик формата';

function seedBoard(api: FakeHubApi, data: {
  title: string;
  executorTitle: string;
  commit: string;
  subject: string;
  report: string;
  archivedExecutor?: boolean;
}) {
  const id = seedConversation(api, { title: data.title });
  const executor = seedConversation(api, {
    title: data.executorTitle,
    parent_id: id,
    spawn_depth: 1,
    archived: data.archivedExecutor ?? false
  });
  // Отчёты стоят на одинаковом месте в двух разных лентах.
  const block = seedHistory(api, executor, 150)[19]!;
  block.content = data.report;
  block.content_bytes = Buffer.byteLength(data.report);
  api.blocks.set(block.id, { text: data.report, rev: block.rev, state: 'final' });
  const task = api.pushPlanTask({
    orchestrator_id: id, title: TASK_TITLE, state: 'in_review', executor_id: executor, attempts: 1
  });
  api.planDetails.set(task.id, {
    commits: [{ sha: data.commit, subject: data.subject }],
    commits_truncated: false,
    files_changed: 1,
    report_block_id: block.id,
    report_seq: Number(block.created_seq)
  });
  return { ...data, id, executor, task, path: `/plan/${id}`, block };
}

async function boot(page: Page, baseURL: string) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const first = seedBoard(api, {
    title: 'План импорта',
    executorTitle: 'Исполнитель импорта',
    commit: 'a'.repeat(40),
    subject: 'Прочитать разделители формата',
    report: 'Отчёт по импорту. Каталог читается с разделителями.'
  });
  const second = seedBoard(api, {
    title: 'План экспорта',
    executorTitle: 'Исполнитель экспорта',
    commit: 'b'.repeat(40),
    subject: 'Записать заголовок формата',
    report: 'Отчёт по экспорту. Заголовок записан с номером версии.',
    archivedExecutor: true
  });
  const archived = api.pushPlanTask({
    orchestrator_id: second.id, title: ARCHIVED_TITLE, state: 'done', archived: true
  });

  const origin = new URL(baseURL).origin;
  await page.context().route('**/*', (route) => {
    const url = new URL(route.request().url());
    // Вне FakeHub доступны только статические файлы стенда.
    return url.origin === origin && !url.pathname.startsWith('/api/')
      ? route.continue()
      : route.abort();
  });
  await installChatRoutes(page, hub, api, OWNER);
  const writes: string[] = [];
  page.on('request', (request) => {
    const { pathname } = new URL(request.url());
    const method = request.method();
    if (!pathname.startsWith('/api/') || ['GET', 'HEAD', 'OPTIONS'].includes(method)) return;
    // Открытие чата отмечает присутствие и прочитанное.
    if (method === 'POST' && /^\/api\/v1\/(presence|conversations\/[^/]+\/read)$/.test(pathname)) return;
    writes.push(`${method} ${pathname}`);
  });
  return { api, first, second, archived, writes };
}

type Board = ReturnType<typeof seedBoard>;

async function openBoard(page: Page, board: Board) {
  const link = page.getByRole('main').getByRole('link', { name: new RegExp(board.title) });
  await expect(link).toHaveAttribute('href', board.path);
  await link.click();
  await expect(page).toHaveURL((url) => url.pathname === board.path);
}

async function checkResult(page: Page, board: Board, other: Board) {
  const plan = page.locator(`[data-plan="${board.id}"]`);
  const row = plan.locator(`[data-plan-task="${board.task.number}"]`);
  const toggle = row.getByRole('button', { name: `#${board.task.number} ${TASK_TITLE} на проверке`, exact: true });
  await expect(row.getByRole('link', { name: board.executorTitle, exact: true })).toHaveAttribute('href', `/c/${board.executor}`);
  await expect(plan.getByText(other.executorTitle, { exact: true })).toHaveCount(0);
  if ((await toggle.getAttribute('aria-expanded')) === 'false') await toggle.click();
  await expect(row.getByText(board.subject, { exact: true })).toBeVisible();
  await expect(row.getByText(board.commit.slice(0, 7), { exact: true })).toBeVisible();
  await expect(plan.getByText(other.subject, { exact: true })).toHaveCount(0);
  const report = row.getByRole('link', { name: 'Отчёт', exact: true });
  await expect(report).toHaveAttribute('href', `/c/${board.executor}?block=${board.block.id}&seq=${board.block.created_seq}`);
  return { plan, row, report };
}

test('phone plan reports keep their board and executor when task numbers and report positions coincide', async ({ page, baseURL }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  const { api, first, second, archived, writes } = await boot(page, baseURL!);
  const tasksBefore = structuredClone([...api.planTasks.values()]);
  await page.goto('/sessions');
  await expect(page.getByText(first.title, { exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Ещё', exact: true }).click();
  await page.getByRole('menuitem', { name: 'Планы', exact: true }).click();
  await expect(page).toHaveURL((url) => url.pathname === '/plan');

  for (const [board, other] of [[first, second], [second, first]] as const) {
    await openBoard(page, board);
    const { report } = await checkResult(page, board, other);
    await report.click();
    await expect(page).toHaveURL((url) => url.pathname === `/c/${board.executor}`);
    const message = page.locator(`[data-block="${board.block.id}"]`);
    await expect(message).toHaveText(board.report);
    await expect(message).toBeInViewport();
    await expect(page.getByText(other.report, { exact: true })).toHaveCount(0);

    await page.goBack();
    await expect(page).toHaveURL((url) => url.pathname === board.path);
    const { plan } = await checkResult(page, board, other);
    if (board === second) {
      await expect(plan.getByText(`#${archived.number} ${ARCHIVED_TITLE}`, { exact: true })).toHaveCount(0);
      await plan.getByRole('button', { name: 'Показать архив (1)', exact: true }).click();
      const archive = plan.locator('[data-role="plan-archive"]');
      await expect(archive.getByText(`#${archived.number} ${ARCHIVED_TITLE}`, { exact: true })).toBeVisible();
      await expect(archive.getByRole('link', { name: 'Отчёт' })).toHaveCount(0);
    }
    await page.getByRole('link', { name: 'К планам', exact: true }).click();
    await expect(page).toHaveURL((url) => url.pathname === '/plan');
  }
  expect([...new Set(api.planReads)]).toEqual([first.id, second.id]);
  expect([...api.planTasks.values()]).toEqual(tasksBefore);
  expect(writes).toEqual([]);
});

test('phone plan drops a deleted source and keeps the namesake task on the surviving board', async ({ page, baseURL }) => {
  await page.setViewportSize({ width: 412, height: 860 });
  const { api, first, second, archived, writes } = await boot(page, baseURL!);
  await page.goto('/plan');
  await openBoard(page, first);
  const { row, report } = await checkResult(page, first, second);
  await expect(report).toBeVisible();

  api.deleteConversation(first.executor);
  await expect(row.getByText('исполнитель удалён', { exact: true }).first()).toBeVisible();
  await expect(row.getByRole('link', { name: first.executorTitle, exact: true })).toHaveCount(0);
  await expect(report).toHaveCount(0);
  await expect(row.getByText(first.subject, { exact: true })).toBeVisible();
  await expect(row.getByText('на проверке', { exact: true })).toBeVisible();

  api.deleteConversation(first.id);
  await expect(page.getByText('Сессия оркестратора удалена, её плана больше нет', { exact: true })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Открыть чат', exact: true })).toHaveCount(0);
  await expect(page.getByText(first.subject, { exact: true })).toHaveCount(0);
  await page.getByRole('link', { name: 'К планам', exact: true }).click();
  await expect(page.getByRole('link', { name: new RegExp(first.title) })).toHaveCount(0);
  await openBoard(page, second);
  await checkResult(page, second, first);
  expect([...api.planTasks.values()]).toEqual([second.task, archived]);
  expect(writes).toEqual([]);
});
