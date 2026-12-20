import type { Page, Request } from '@playwright/test';
import { FakeHub, FakeHubApi } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation, seedHistory } from '../../testing/fake-hub/seed';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce', serviceWorkers: 'block' });

const OWNER = '00000000-0000-4000-8000-000000000711';
const TASK = 'Согласовать порядок действий';
const CHAT_LINE = 'Частная реплика о пробной записи макета.';

function seedBoard(api: FakeHubApi, title: string, note: string, finding: string) {
  const id = seedConversation(api, { title });
  const task = api.pushPlanTask({ orchestrator_id: id, title: TASK, note, findings: [finding] });
  return { id, title, note, finding, path: `/plan/${id}`, chatPath: `/c/${id}`, task };
}

type Board = ReturnType<typeof seedBoard>;

async function setup(page: Page, baseURL: string) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const source = seedBoard(api, 'План макета', 'Сохранить порядок карточек.', 'Выбран пробный вариант.');
  const other = seedBoard(api, 'План каталога', 'Проверить поля каталога.', 'Согласован список полей.');
  const block = seedHistory(api, source.id, 1)[0]!;
  block.content = CHAT_LINE;
  block.content_bytes = Buffer.byteLength(CHAT_LINE);
  api.blocks.set(block.id, { text: CHAT_LINE, rev: block.rev, state: 'final' });

  const context = page.context();
  const origin = new URL(baseURL).origin;
  await context.route('**/*', (route) => {
    const url = new URL(route.request().url());
    return url.origin === origin && !url.pathname.startsWith('/api/') ? route.continue() : route.abort();
  });
  const writes: string[] = [];
  context.on('request', (request) => {
    const { pathname } = new URL(request.url());
    const method = request.method();
    if (!pathname.startsWith('/api/') || ['GET', 'HEAD', 'OPTIONS'].includes(method)) return;
    // Вход в чат отмечает присутствие и прочитанное.
    if (method === 'POST' && /^\/api\/v1\/(presence|conversations\/[^/]+\/read)$/.test(pathname)) return;
    writes.push(`${method} ${pathname}`);
  });
  const connect = (tab: Page) => installChatRoutes(tab, hub, api, OWNER);
  await connect(page);
  return { api, source, other, writes, connect };
}

function isBoardRead(request: Request, board: Board): boolean {
  const url = new URL(request.url());
  return request.method() === 'GET' && url.pathname === '/api/v1/plan' && url.searchParams.get('orchestrator') === board.id;
}

async function openBoard(page: Page, board: Board) {
  const link = page.getByRole('main').getByRole('link', { name: new RegExp(board.title) });
  await expect(link).toHaveAttribute('href', board.path);
  const response = page.waitForResponse((response) => isBoardRead(response.request(), board));
  await link.click();
  expect((await response).status()).toBe(200);
  await expect(page).toHaveURL((url) => url.pathname === board.path);
  await expect(page.getByRole('link', { name: 'Открыть чат', exact: true })).toHaveAttribute('href', board.chatPath);
}

async function returnToBoards(page: Page) {
  await page.getByRole('link', { name: 'К планам', exact: true }).click();
  await expect(page).toHaveURL((url) => url.pathname === '/plan');
}

function boardTask(page: Page, board: Board) {
  return page.getByRole('main').getByRole('button', { name: `#${board.task.number} ${TASK} ждёт`, exact: true });
}

async function expandTask(page: Page, board: Board) {
  const task = boardTask(page, board);
  await expect(task).toHaveAttribute('aria-expanded', 'false');
  await task.click();
  await expect(task).toHaveAttribute('aria-expanded', 'true');
}

async function expectProjection(page: Page, board: Board, absent: Board) {
  const main = page.getByRole('main');
  await expect(main.getByText(board.note, { exact: true })).toBeVisible();
  await expect(main.getByText(board.finding, { exact: true })).toBeVisible();
  await expect(main.getByText(absent.note, { exact: true })).toHaveCount(0);
  await expect(main.getByText(absent.finding, { exact: true })).toHaveCount(0);
  await expect(main.getByText(CHAT_LINE, { exact: true })).toHaveCount(0);
}

test('phone board notes stay with their own tasks through a live revision and a reload', async ({ page, baseURL }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  const { api, source, other, writes } = await setup(page, baseURL!);
  await page.goto('/plan');
  await openBoard(page, source);
  await expandTask(page, source);
  await expectProjection(page, source, other);

  const revised = { ...source, note: 'Сверить порядок с распечаткой.', finding: 'Выбран вариант с двумя колонками.' };
  const revisedTask = api.pushPlanTask({ ...source.task, note: revised.note, findings: [revised.finding] });
  await expectProjection(page, revised, source);
  await expectProjection(page, revised, other);

  await returnToBoards(page);
  await openBoard(page, other);
  await expandTask(page, other);
  await expectProjection(page, other, revised);
  await page.reload();
  await expandTask(page, other);
  await expectProjection(page, other, revised);

  await returnToBoards(page);
  await openBoard(page, source);
  await expandTask(page, source);
  await expectProjection(page, revised, other);
  expect([...api.planTasks.values()]).toEqual([revisedTask, other.task]);
  expect(writes).toEqual([]);
});

test('phone closes a deleted source while a prior board read is in flight', async ({ page, baseURL }) => {
  await page.setViewportSize({ width: 412, height: 860 });
  const { api, source, other, writes, connect } = await setup(page, baseURL!);
  await page.goto('/plan');
  await openBoard(page, other);
  await expandTask(page, other);
  await expectProjection(page, other, source);
  await returnToBoards(page);
  await openBoard(page, source);
  await expandTask(page, source);
  await expectProjection(page, source, other);

  await page.getByRole('link', { name: 'Открыть чат', exact: true }).click();
  await expect(page.getByText(CHAT_LINE, { exact: true })).toBeVisible();
  await page.goBack();
  await expect(page).toHaveURL((url) => url.pathname === source.path);
  await expandTask(page, source);
  await expectProjection(page, source, other);

  const captured = Promise.withResolvers<Request>();
  const release = Promise.withResolvers<void>();
  const pattern = (url: URL) => url.pathname === '/api/v1/plan' && url.searchParams.get('orchestrator') === source.id;
  await page.route(pattern, async (route) => {
    const snapshot = api.planView(source.id);
    captured.resolve(route.request());
    await release.promise;
    await route.fulfill({ json: snapshot });
  }, { times: 1 });
  const revised = { ...source, note: 'Сверка макета отложена до утренней смены.' };
  const gone = page.getByText('Сессия оркестратора удалена, её плана больше нет', { exact: true });
  api.pushPlanTask({ ...source.task, note: revised.note });
  const pendingRead = await captured.promise;
  try {
    await expect(page.getByText(revised.note, { exact: true })).toBeVisible();
    await expect(page.getByText(source.note, { exact: true })).toHaveCount(0);
    api.deleteConversation(source.id);
    await expect(gone).toBeVisible();
  } finally {
    release.resolve();
  }
  const late = await pendingRead.response();
  expect(late?.status()).toBe(200);
  expect(await late?.json()).toMatchObject({ tasks: [{ id: source.task.id, note: revised.note }] });
  await expect(gone).toBeVisible();
  await expect(boardTask(page, source)).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Открыть чат', exact: true })).toHaveCount(0);
  await expect(page.getByText(revised.note, { exact: true })).toHaveCount(0);

  await returnToBoards(page);
  await expect(page.getByRole('main').getByRole('link', { name: new RegExp(source.title) })).toHaveCount(0);
  await page.goBack();
  await expect(page).toHaveURL((url) => url.pathname === source.path);
  await expect(gone).toBeVisible();
  await returnToBoards(page);
  await openBoard(page, other);
  await expandTask(page, other);
  await expectProjection(page, other, revised);

  const fresh = await page.context().newPage();
  await connect(fresh);
  const refused = fresh.waitForResponse((response) => isBoardRead(response.request(), source));
  await fresh.goto(source.path);
  expect((await refused).status()).toBe(404);
  await expect(fresh.getByText('В плане пока нет задач', { exact: true })).toBeVisible();
  await expect(fresh.getByRole('link', { name: 'Открыть чат', exact: true })).toHaveCount(0);
  await expect(fresh.getByText(revised.note, { exact: true })).toHaveCount(0);
  await fresh.goto(source.chatPath);
  await expect(fresh.getByRole('heading', { name: 'Сессия удалена', exact: true })).toBeVisible();
  await expect(fresh.getByText(CHAT_LINE, { exact: true })).toHaveCount(0);
  expect([...api.planTasks.values()]).toEqual([other.task]);
  expect(writes).toEqual([]);
});
