import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import { httpHealth } from '#lib/api/http.js';
import { PlanModel, type PlanTask, type PlanTaskDetail } from '#lib/stores/plan.svelte.js';
import PlanView from '#lib/screens/plan/PlanView.svelte';

const S1 = '00000000-0000-4000-8000-000000000001';
const S2 = '00000000-0000-4000-8000-000000000002';
const T = '00000000-0000-4000-8000-000000000003';
const U = '00000000-0000-4000-8000-000000000004';
const REPLACEMENT = '00000000-0000-4000-8000-000000000005';
const FIRST = '00000000-0000-4000-8000-000000000006';
const SECOND = '00000000-0000-4000-8000-000000000007';
const SIBLING = '00000000-0000-4000-8000-000000000008';
const REPORT_A1 = '00000000-0000-4000-8000-000000000009';
const REPORT_A3 = '00000000-0000-4000-8000-00000000000a';
const REPORT_U = '00000000-0000-4000-8000-00000000000b';
const AT = '2026-01-01T00:00:00Z';

const DISCOVERY = 'D0: валидатор отклонил пустую запись';
const OBSERVED_A1 = 'R1: валидатор снова отклонил пустую запись';
const INFRASTRUCTURE = 'R2: стенд отключился до проверки';
const OBSERVED_A3 = 'R3: валидатор по-прежнему отклоняет пустую запись';
const OTHER_FINDING = 'R1: найдено отдельное расхождение в конце файла';

const plan = new PlanModel();
const items = new SvelteMap();
const deleted = new SvelteSet();
vi.mock('#lib/app/runtime.js', () => ({
  getRuntime: () => ({ list: { plan, items, deleted } })
}));
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: () => {
    throw new Error('Expected the mounted plan to use the isolated runtime');
  }
}));

function task(patch: Partial<PlanTask> = {}): PlanTask {
  return {
    id: T,
    orchestrator_id: S1,
    number: 1,
    title: 'Проверить записи',
    state: 'waiting',
    note: 'Пустая запись принята валидатором',
    blocker: null,
    findings: [],
    executor_id: null,
    attempts: 0,
    revision: 1,
    created_at: AT,
    updated_at: AT,
    archived: false,
    ...patch
  };
}

function detail(task: PlanTask, report: string | null = null, seq: number | null = null): PlanTaskDetail {
  return {
    ...task,
    commits: [],
    commits_truncated: false,
    files_changed: 0,
    report_block_id: report,
    report_seq: seq
  };
}

const sibling = task({
  id: U, number: 2, title: 'Проверить указатель', note: 'Указатель прошёл проверку',
  state: 'done', executor_id: SIBLING, attempts: 1
});
const siblingDetail = detail(sibling, REPORT_U, 11);

function planUrl(board: string): string {
  return `/api/v1/plan?orchestrator=${board}`;
}

const responses = new Map<string, PlanTaskDetail[]>();
const fetchPlan = vi.fn(async (url: string, init?: RequestInit) => {
  const tasks = responses.get(url);
  if (init?.method !== 'GET' || !tasks) {
    throw new Error(`Unexpected request: ${init?.method} ${url}`);
  }
  return Response.json({ tasks });
});

const mounted = new Map<HTMLElement, ReturnType<typeof mount>>();

async function render(board: string): Promise<HTMLElement> {
  const target = document.createElement('main');
  document.body.appendChild(target);
  mounted.set(target, mount(PlanView, { target, props: { orchestratorId: board } }));
  await renderUpdates();
  return target;
}

async function renderUpdates(): Promise<void> {
  flushSync();
  await vi.runOnlyPendingTimersAsync();
  flushSync();
}

function row(view: HTMLElement, number: number): HTMLElement {
  const rows = view.querySelectorAll<HTMLElement>(`[data-plan-task="${number}"]`);
  expect(rows).toHaveLength(1);
  return rows[0]!;
}

function open(view: HTMLElement, number: number): HTMLElement {
  const entry = row(view, number);
  const button = entry.querySelector<HTMLButtonElement>('button[aria-expanded]')!;
  if (button.getAttribute('aria-expanded') === 'false') flushSync(() => button.click());
  expect(button.getAttribute('aria-expanded')).toBe('true');
  return entry;
}

function report(row: HTMLElement): string | null {
  return row.querySelector('[data-role="plan-report"]')?.getAttribute('href') ?? null;
}

function expectOnlyPlanReads(...boards: string[]): void {
  const reads = new Set(fetchPlan.mock.calls.map(([url, init]) => `${init?.method} ${url}`));
  expect(reads).toEqual(new Set(boards.map((board) => `GET ${planUrl(board)}`)));
}

function expectSibling(view: HTMLElement): void {
  const done = view.querySelector<HTMLButtonElement>('[data-plan-group="done"] button[aria-expanded]')!;
  if (done.getAttribute('aria-expanded') === 'false') flushSync(() => done.click());
  const entry = open(view, sibling.number);
  expect(entry.textContent).toContain('#2 Проверить указатель');
  expect(entry.querySelector('[data-role="plan-state"]')?.textContent).toBe('готова');
  expect(entry.textContent).toContain('Указатель прошёл проверку');
  expect(report(entry)).toBe(`/c/${SIBLING}?block=${REPORT_U}&seq=11`);
  expect(plan.of(S1).find((item) => item.id === U)).toEqual(sibling);
}

describe('Обычная доска рядом с историей исправления', () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    vi.stubGlobal('fetch', fetchPlan);
    items.set(FIRST, { id: FIRST, title: 'Проверяющий записи', model: 'opus', activity: { state: 'idle' } });
    items.set(SECOND, { id: SECOND, title: 'Второй исполнитель', model: 'opus', activity: { state: 'working' } });
    items.set(SIBLING, { id: SIBLING, title: 'Проверяющий указатель', model: 'opus', activity: { state: 'idle' } });
  });

  afterEach(async () => {
    for (const [target, instance] of mounted) {
      await unmount(instance);
      target.remove();
    }
    mounted.clear();
    plan.clear();
    items.clear();
    responses.clear();
    httpHealth.reset();
    fetchPlan.mockClear();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('показывает находки и отчёт отдельно от числа назначений при смене исполнителя', async () => {
    const discovered = task({
      state: 'in_review', executor_id: FIRST, attempts: 1, revision: 2, findings: [DISCOVERY]
    });
    responses.set(planUrl(S1), [detail(discovered), siblingDetail]);
    plan.replace([discovered, sibling]);
    const view = await render(S1);
    expectSibling(view);
    expect(open(view, 1).textContent).toContain(DISCOVERY);
    expect(plan.tasks.get(T)?.attempts).toBe(1);

    // Новые находки и отчёт того же исполнителя не создают новую привязку.
    const reviewed = {
      ...discovered, revision: 3, findings: [DISCOVERY, OBSERVED_A1, OTHER_FINDING]
    };
    responses.set(planUrl(S1), [detail(reviewed, REPORT_A1, 21), siblingDetail]);
    expect(plan.apply(reviewed)).toBe(true);
    await renderUpdates();
    expect(report(open(view, 1))).toBe(`/c/${FIRST}?block=${REPORT_A1}&seq=21`);
    expect(plan.tasks.get(T)?.attempts).toBe(1);

    const interrupted: PlanTask = {
      ...reviewed, revision: 4, state: 'blocked', blocker: 'Проверка прервана',
      findings: [...reviewed.findings, INFRASTRUCTURE]
    };
    responses.set(planUrl(S1), [detail(interrupted, REPORT_A1, 21), siblingDetail]);
    expect(plan.apply(interrupted)).toBe(true);
    await renderUpdates();
    expect(open(view, 1).querySelector('[data-role="plan-state"]')?.textContent).toBe('заблокирована');
    expect(open(view, 1).textContent).toContain(INFRASTRUCTURE);
    expect(report(open(view, 1))).toBe(`/c/${FIRST}?block=${REPORT_A1}&seq=21`);
    expect(plan.tasks.get(T)?.attempts).toBe(1);

    const reassigned: PlanTask = {
      ...interrupted, revision: 5, state: 'in_progress', blocker: null, executor_id: SECOND, attempts: 2
    };
    responses.set(planUrl(S1), [detail(reassigned), siblingDetail]);
    expect(plan.apply(reassigned)).toBe(true);
    await renderUpdates();
    const current = open(view, 1);
    expect(current.querySelector('[data-role="plan-executor"] a')?.getAttribute('href')).toBe(`/c/${SECOND}`);
    expect(current.textContent).toContain('Второй исполнитель');
    expect(current.textContent).not.toContain('Проверяющий записи');
    expect(current.querySelector('[data-role="plan-blocker"]')).toBeNull();
    expect(report(current)).toBeNull();
    expect(plan.tasks.get(T)?.attempts).toBe(2);

    const latest: PlanTask = {
      ...reassigned, revision: 6, state: 'in_review', findings: [...reassigned.findings, OBSERVED_A3]
    };
    responses.set(planUrl(S1), [detail(latest, REPORT_A3, 31), siblingDetail]);
    expect(plan.apply(latest)).toBe(true);
    await renderUpdates();
    const finished = open(view, 1);
    for (const finding of latest.findings) expect(finished.textContent).toContain(finding);
    expect(report(finished)).toBe(`/c/${SECOND}?block=${REPORT_A3}&seq=31`);
    expect(plan.tasks.get(T)).toEqual(latest);
    expectSibling(view);
    expectOnlyPlanReads(S1);
  });

  it('показывает новое название и сохраняет находки и отчёт при поздней старой редакции', async () => {
    const original = task({
      state: 'in_review', executor_id: FIRST, attempts: 1, revision: 3, findings: [DISCOVERY, OBSERVED_A1]
    });
    plan.replace([original, sibling]);
    responses.set(planUrl(S1), [detail(original, REPORT_A1, 21), siblingDetail]);
    const view = await render(S1);
    expect(open(view, 1).textContent).toContain('#1 Проверить записи');
    expect(report(row(view, 1))).toBe(`/c/${FIRST}?block=${REPORT_A1}&seq=21`);
    expectSibling(view);

    const renamed = { ...original, revision: 4, title: 'Проверить пустые записи' };
    expect(plan.apply(renamed)).toBe(true);
    await renderUpdates();
    expect(open(view, 1).textContent).toContain('#1 Проверить пустые записи');
    expect(fetchPlan).toHaveBeenCalledTimes(2);

    // HTTP уже вернул старую редакцию при перечитывании, затем приходит старое событие.
    expect(plan.apply(original)).toBe(false);
    await renderUpdates();
    const current = row(view, 1);
    expect(current.textContent).not.toContain('#1 Проверить записи');
    expect(current.textContent).toContain(OBSERVED_A1);
    expect(report(current)).toBe(`/c/${FIRST}?block=${REPORT_A1}&seq=21`);
    expect(plan.of(S1)).toEqual([renamed, sibling]);
    expectSibling(view);
    expect(fetchPlan).toHaveBeenCalledTimes(2);
    expectOnlyPlanReads(S1);
  });

  it('различает перенесённую задачу и чужую задачу с тем же исходным номером', async () => {
    const original = task({
      title: 'Проверить пустые записи', state: 'in_review', executor_id: SECOND, attempts: 2,
      revision: 6, findings: [DISCOVERY, OBSERVED_A1, OTHER_FINDING, INFRASTRUCTURE, OBSERVED_A3]
    });
    const replacement = task({
      id: REPLACEMENT, orchestrator_id: S2, number: original.number, title: 'Проверить заголовок',
      note: 'У заголовка отдельный критерий', findings: ['Отсутствует заголовок']
    });
    plan.replace([original, sibling, replacement]);
    responses.set(planUrl(S1), [detail(original, REPORT_A3, 31), siblingDetail]);
    responses.set(planUrl(S2), [detail(replacement)]);
    const source = await render(S1);
    const destination = await render(S2);
    expect(report(open(source, 1))).toBe(`/c/${SECOND}?block=${REPORT_A3}&seq=31`);
    expectSibling(source);
    expect(open(destination, 1).textContent).toContain('#1 Проверить заголовок');
    expect(report(row(destination, 1))).toBeNull();

    const moved = { ...original, orchestrator_id: S2, number: 2, revision: 7 };
    responses.set(planUrl(S2), [detail(replacement), detail(moved, REPORT_A3, 31)]);
    expect(plan.apply(moved)).toBe(true);
    expect(plan.apply(original)).toBe(false);
    await renderUpdates();
    expect(source.querySelector('[data-plan-task="1"]')).toBeNull();
    expect(source.textContent).not.toContain(OBSERVED_A3);
    expectSibling(source);
    expect(plan.of(S1)).toEqual([sibling]);
    const transferred = open(destination, 2);
    expect(transferred.textContent).toContain('#2 Проверить пустые записи');
    for (const finding of original.findings) expect(transferred.textContent).toContain(finding);
    expect(report(transferred)).toBe(`/c/${SECOND}?block=${REPORT_A3}&seq=31`);
    const unrelated = row(destination, 1);
    expect(unrelated.textContent).toContain('У заголовка отдельный критерий');
    expect(unrelated.textContent).toContain('Отсутствует заголовок');
    expect(unrelated.textContent).not.toContain(DISCOVERY);
    expect(report(unrelated)).toBeNull();
    expect(plan.of(S2)).toEqual([replacement, moved]);
    expectOnlyPlanReads(S1, S2);
  });
});
