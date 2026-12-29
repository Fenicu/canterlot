import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { page } from '../stubs/app-state.svelte.js';
import type { ScopeApplier } from '#lib/sync/scope.js';

const navigate = vi.hoisted(() => vi.fn());
vi.mock('$app/navigation', () => ({ goto: navigate }));

let subscription: ScopeApplier;
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => ({
    list: { items: new Map() },
    connection: {
      subscribe: (_scope: string, applier: ScopeApplier) => {
        subscription = applier;
        void applier.loadSnapshot().then(({ data, cursor }) => applier.applySnapshot(data, cursor));
        return { release() {} };
      }
    }
  })
}));
const { default: SchedulesScreen } = await import('#lib/screens/settings/SchedulesScreen.svelte');

const row = {
  id: 'a', name: 'Утро', enabled: true, revision: 17, cron: '0 9 * * *', timezone: 'UTC',
  next_fire_at: '2026-11-26T09:00:00Z', target: { kind: 'new_session' }
};
const paused = { ...row, enabled: false, revision: 18 };
const other = { ...row, id: 'b', name: 'Вечер' };
const url = (view: string) => new URL('/settings?c=schedules&view=' + view, 'http://localhost');
const toggle = () => document.querySelector<HTMLInputElement>('[role=switch]')!;
function button(label: string) {
  const match = [...document.querySelectorAll('button')].find(b => b.textContent?.trim() === label);
  if (!match) throw new Error('missing button: ' + label);
  return match;
}
function refusal(code: string, status: number) {
  return Response.json({ error: { code, message: 'denied', scope: 'browser', retry: 'never', correlation_id: 'test' } }, { status });
}

let instance: ReturnType<typeof mount>;
afterEach(async () => {
  await unmount(instance);
  vi.unstubAllGlobals();
  navigate.mockClear();
  page.url = url('');
});

async function show(detail: boolean, enabled = true) {
  const initial = [{ ...row, enabled }, other];
  const list = vi.fn(async () => Response.json(initial));
  const change = vi.fn<() => Promise<Response>>();
  const writes: { path: string; init: RequestInit }[] = [];
  vi.stubGlobal('fetch', (path: string, init: RequestInit) => {
    if (init.method !== 'GET') {
      writes.push({ path, init });
      return change();
    }
    if (path === '/api/v1/schedules') return list();
    if (path.startsWith('/api/v1/events?')) return Response.json({ head: '1', events: [] });
    return Response.json({ items: [] });
  });
  page.url = url(detail ? 'a' : '');
  instance = mount(SchedulesScreen, { target: document.body });
  flushSync();
  await vi.waitFor(() => expect(document.body.textContent).toContain('Утро'));
  return { writes, change, list };
}

describe.each([false, true])('schedule HTTP (detail=%s)', (detail) => {
  it.each(['pause', 'resume', 'delete'])('sends %s once and keeps confirmation if refresh fails', async action => {
    const enabled = action !== 'resume';
    const { writes, change, list } = await show(detail, enabled);
    const pending = Promise.withResolvers<Response>();
    change.mockReturnValue(pending.promise);
    list.mockRejectedValue(new Error('offline'));
    const deleting = action === 'delete';
    if (deleting) {
      button('Удалить расписание').click();
      flushSync();
      expect(writes).toHaveLength(0);
    }
    const control = deleting ? button('Удалить') : detail ? button(enabled ? 'Поставить на паузу' : 'Возобновить') : toggle();
    control.click();
    flushSync();
    control.click();
    expect(writes).toHaveLength(1);
    const { path, init } = writes[0]!;
    expect(path).toBe('/api/v1/schedules/a' + (deleting ? '' : '/' + action));
    expect(init.method).toBe(deleting ? 'DELETE' : 'POST');
    const headers = new Headers(init.headers);
    expect(headers.get('Idempotency-Key')).toMatch(/^[a-f0-9-]{36}$/);
    expect(headers.get('Content-Type')).toBe('application/json');
    expect(JSON.parse(String(init.body))).toEqual({ base_revision: 17 });
    pending.resolve(Response.json(deleting ? row : { ...paused, enabled: !enabled }));
    await vi.waitFor(() => expect(document.body.textContent).toContain('Не удалось загрузить расписания'));
    if (deleting) {
      expect(document.body.textContent).not.toContain('Утро');
      if (detail) expect(navigate).toHaveBeenCalledWith('/settings?c=schedules');
    }
    else if (detail) expect(button(enabled ? 'Возобновить' : 'Поставить на паузу')).toBeTruthy();
    else expect(toggle().checked).toBe(!enabled);
    expect(writes).toHaveLength(1);
  });

  it('requires fresh confirmation after a live edit and deletes only the newly shown revision', async () => {
    const { writes, change, list } = await show(detail);
    const edited = { ...row, name: 'Новое утро', revision: 18 };
    button('Удалить расписание').click();
    flushSync();
    const stale = button('Удалить');
    list.mockResolvedValueOnce(Response.json([edited, other]));
    const snapshot = await subscription.loadSnapshot();
    subscription.applySnapshot(snapshot.data, snapshot.cursor);
    flushSync();
    expect(document.body.textContent).toContain(edited.name);
    stale.click();
    flushSync();
    expect(writes).toHaveLength(0);
    expect(document.body.textContent).not.toContain('вместе с историей');
    button('Удалить расписание').click();
    flushSync();
    button('Отмена').click();
    flushSync();
    button('Удалить расписание').click();
    flushSync();
    expect(writes).toHaveLength(0);
    list.mockResolvedValue(Response.json([other]));
    change.mockResolvedValue(Response.json(edited));
    button('Удалить').click();
    await vi.waitFor(() => expect(document.body.textContent).not.toContain(edited.name));
    expect(writes).toHaveLength(1);
    expect(writes[0]!.path).toBe('/api/v1/schedules/a');
    expect(writes[0]!.init.method).toBe('DELETE');
    expect(JSON.parse(String(writes[0]!.init.body))).toEqual({ base_revision: 18 });
  });

  it('does not transfer consent to another ID with the same revision', async () => {
    const { writes, list } = await show(detail);
    button('Удалить расписание').click();
    flushSync();
    if (detail) page.url = url('b');
    else {
      list.mockResolvedValueOnce(Response.json([other]));
      const snapshot = await subscription.loadSnapshot();
      subscription.applySnapshot(snapshot.data, snapshot.cursor);
    }
    flushSync();
    expect(document.body.textContent).toContain('Вечер');
    expect(document.body.textContent).not.toContain('вместе с историей');
    button('Удалить расписание').click();
    flushSync();
    expect(button('Удалить')).toBeDefined();
    expect(writes).toHaveLength(0);
  });

  it('does not send a stale confirmation between snapshot application and rendering', async () => {
    const { writes, list } = await show(detail);
    button('Удалить расписание').click();
    flushSync();
    const stale = button('Удалить');
    list.mockResolvedValueOnce(Response.json([paused, other]));
    const snapshot = await subscription.loadSnapshot();
    subscription.applySnapshot(snapshot.data, snapshot.cursor);
    stale.click();
    flushSync();
    expect(writes).toHaveLength(0);
  });

  it('keeps consent for the same revision and reloads a delete conflict without replay', async () => {
    const { writes, change, list } = await show(detail);
    button('Удалить расписание').click();
    flushSync();
    const snapshot = await subscription.loadSnapshot();
    subscription.applySnapshot(snapshot.data, snapshot.cursor);
    flushSync();
    change.mockResolvedValue(refusal('schedule_revision_conflict', 409));
    list.mockResolvedValue(Response.json([{ ...paused, name: 'Новое утро' }, other]));
    button('Удалить').click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('Расписание изменено с другого устройства'));
    expect(writes).toHaveLength(1);
    expect(JSON.parse(String(writes[0]!.init.body))).toEqual({ base_revision: 17 });
    expect(document.body.textContent).toContain('Новое утро');
    expect(document.body.textContent).not.toContain('вместе с историей');
  });

  it('uses the confirmed revision and a fresh key on the next tap', async () => {
    const { change, list, writes } = await show(detail);
    list.mockRejectedValue(new Error('offline'));
    change.mockResolvedValueOnce(Response.json(paused)).mockResolvedValueOnce(Response.json({ ...row, revision: 19 }));
    (detail ? button('Поставить на паузу') : toggle()).click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('Не удалось загрузить расписания'));
    (detail ? button('Возобновить') : toggle()).click();
    await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(3));
    expect(writes[1]?.path).toBe('/api/v1/schedules/a/resume');
    expect(JSON.parse(String(writes[1]?.init.body))).toEqual({ base_revision: 18 });
    const keys = writes.map(({ init }) => new Headers(init.headers).get('Idempotency-Key'));
    expect(keys[1]).not.toBe(keys[0]);
  });

  it('reloads a conflict without replaying the write', async () => {
    const { writes, change, list } = await show(detail);
    change.mockResolvedValue(refusal('schedule_revision_conflict', 409));
    list.mockResolvedValue(Response.json([paused]));
    (detail ? button('Поставить на паузу') : toggle()).click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('Расписание изменено с другого устройства'));
    expect(list).toHaveBeenCalledTimes(2);
    expect(writes).toHaveLength(1);
    if (detail) expect(button('Возобновить')).toBeTruthy();
    else expect(toggle().checked).toBe(false);
  });

  it('reports a schedule already deleted even when the list cannot refresh', async () => {
    const { change, list, writes } = await show(detail);
    change.mockResolvedValue(refusal('not_found', 404));
    list.mockRejectedValue(new Error('offline'));
    (detail ? button('Поставить на паузу') : toggle()).click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('Расписание не найдено'));
    expect(document.body.textContent).not.toContain('Утро');
    expect(writes).toHaveLength(1);
  });

  it('distinguishes rejection from loss of the reply', async () => {
    const { change } = await show(detail);
    change.mockResolvedValueOnce(refusal('schedule_invalid', 400)).mockRejectedValueOnce(new Error('offline'));
    for (const message of ['Некорректное расписание', 'Результат неизвестен']) {
      (detail ? button('Поставить на паузу') : toggle()).click();
      await vi.waitFor(() => expect(document.body.textContent).toContain(message));
      if (!detail) expect(toggle().checked).toBe(true);
    }
  });
});

it('keeps a newer snapshot when an older pause arrives late', async () => {
  const { change, list } = await show(false);
  const pending = Promise.withResolvers<Response>();
  change.mockReturnValue(pending.promise);
  toggle().click();
  list.mockResolvedValueOnce(Response.json([{ ...row, revision: 19, name: 'Новое' }])).mockRejectedValue(new Error('offline'));
  const snapshot = await subscription.loadSnapshot();
  subscription.applySnapshot(snapshot.data, snapshot.cursor);
  flushSync();
  pending.resolve(Response.json(paused));
  await vi.waitFor(() => expect(toggle().disabled).toBe(false));
  expect(document.body.textContent).toContain('Новое');
  expect(toggle().checked).toBe(true);
});

it('does not navigate or carry confirmation to another record on a late delete', async () => {
  const { change, list } = await show(true);
  const pending = Promise.withResolvers<Response>();
  change.mockReturnValue(pending.promise);
  button('Удалить расписание').click();
  flushSync();
  button('Удалить').click();
  page.url = url('b');
  flushSync();
  list.mockResolvedValue(Response.json([other]));
  pending.resolve(Response.json(row));
  await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
  expect(document.querySelector('[data-schedule-detail] h2')?.textContent).toBe('Вечер');
  expect(navigate).not.toHaveBeenCalled();
  expect(document.body.textContent).not.toContain('вместе с историей');
});
