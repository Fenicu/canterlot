import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';

vi.mock('#lib/go/release.js', () => ({ goControlsEnabled: () => true }));

import ScheduleEditor from '#lib/screens/settings/ScheduleEditor.svelte';
import { sessionGoAccount } from '#lib/screens/settings/schedules.js';
import {
  CONVERSATION_ID,
  M1,
  MODEL,
  SCHEDULE_ID,
  accountsView,
  scheduleFixture,
} from './fixtures.js';

type Call = { method: string; path: string; body: Record<string, unknown> | null };

function jsonResponse(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'Content-Type': 'application/json', 'X-Server-Time-Ms': String(Date.now()) },
  });
}

function envelope(code: string, message: string, details?: Record<string, unknown>): Response {
  return jsonResponse(
    {
      error: {
        code,
        message,
        scope: 'browser',
        retry: 'never',
        correlation_id: '00000000-0000-4000-8000-0000000000c1',
        ...(details ? { details } : {}),
      },
    },
    422,
  );
}

let calls: Call[] = [];
let patchBodies: Record<string, unknown>[] = [];
let createBodies: Record<string, unknown>[] = [];
let previewAuto: () => Response | Promise<Response>;
let nextPatchFailure: Response | null = null;
let nextCreateFailure: Response | null = null;
let component: ReturnType<typeof mount> | undefined;
let done = vi.fn();
let routingTasks: Record<string, { title?: string; isolated?: boolean; candidates: unknown[] }>;
let accountsData: ReturnType<typeof accountsView>;

const runtime = {
  machines: {
    items: new Map([
      [
        M1,
        {
          id: M1,
          name: 'workstation',
          role: 'machine',
          availability: 'online',
          capabilities: ['pilot_v1'],
          harnesses: [
            {
              id: 'opencode',
              title: 'OpenCode',
              provider: 'opencode',
              models: [{ id: MODEL, title: 'DeepSeek', efforts: ['high'], free: false }],
              permission_modes: ['ask', 'bypass'],
            },
          ],
        },
      ],
    ]),
  },
  list: {
    items: new Map(),
    groups: [],
    presets: [],
  },
};

beforeEach(() => {
  calls = [];
  patchBodies = [];
  createBodies = [];
  previewAuto = () => jsonResponse({ origin: 'owner', saved: [], candidates: [], revision: null });
  nextPatchFailure = null;
  nextCreateFailure = null;
  done = vi.fn();
  routingTasks = {
    bugfix: { title: 'Исправление', candidates: [{ harness: 'opencode', model: MODEL }] },
  };
  accountsData = accountsView('two');
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const method = (init?.method ?? 'GET').toUpperCase();
      const path = new URL(String(input), 'http://localhost').pathname;
      const raw = typeof init?.body === 'string' ? init.body : null;
      const body = raw ? (JSON.parse(raw) as Record<string, unknown>) : null;
      calls.push({ method, path, body });
      if (method === 'GET' && path === '/api/v1/routing-policy') {
        return jsonResponse({
          policy: { task_types: routingTasks },
          revision: 1,
          builtin: { task_types: {} },
        });
      }
      if (method === 'GET' && path === '/api/v1/schedules/defaults') {
        return jsonResponse({ timezone: 'UTC' });
      }
      if (method === 'POST' && path === '/api/v1/schedules/native-auto-preview') return previewAuto();
      if (method === 'POST' && path === '/api/v1/schedules/preview') {
        return jsonResponse([]);
      }
      if (method === 'GET' && path === '/api/v1/go-accounts') {
        return jsonResponse(accountsData);
      }
      if (method === 'PATCH' && path.startsWith('/api/v1/schedules/')) {
        patchBodies.push(body ?? {});
        if (nextPatchFailure) {
          const failure = nextPatchFailure;
          nextPatchFailure = null;
          return failure;
        }
        return jsonResponse(scheduleFixture({ ...(body ?? {}) }));
      }
      if (method === 'POST' && path === '/api/v1/schedules') {
        createBodies.push(body ?? {});
        if (nextCreateFailure) {
          const failure = nextCreateFailure;
          nextCreateFailure = null;
          return failure;
        }
        return jsonResponse({ ...scheduleFixture(), ...(body ?? {}), id: '00000000-0000-4000-8000-000000000702' });
      }
      return jsonResponse(
        {
          error: {
            code: 'not_found',
            message: 'Не найдено',
            scope: 'browser',
            retry: 'never',
            correlation_id: '00000000-0000-4000-8000-0000000000c2',
          },
        },
        404,
      );
    }),
  );
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.textContent = '';
  runtime.list.items.clear();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

async function settle(): Promise<void> {
  for (let i = 0; i < 10; i += 1) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

function labelControl(root: ParentNode, labelText: string): HTMLElement | null {
  const label = [...root.querySelectorAll<HTMLLabelElement>('label')].find(
    (item) => item.textContent?.trim() === labelText,
  );
  if (!label?.htmlFor) return null;
  return root.querySelector<HTMLElement>(`#${CSS.escape(label.htmlFor)}`);
}

function field(root: ParentNode, labelText: string): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement {
  const control = labelControl(root, labelText);
  if (!control) throw new Error(`no control for ${labelText}`);
  return control as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
}

function setValue(control: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement, value: string): void {
  control.value = value;
  control.dispatchEvent(new Event(control.tagName === 'SELECT' ? 'change' : 'input', { bubbles: true }));
  flushSync();
}

function values(select: HTMLSelectElement): string[] {
  return [...select.options].map((option) => option.value);
}

function chooseRadio(root: ParentNode, name: string, value: string): void {
  const input = root.querySelector<HTMLInputElement>(`input[name="${name}"][value="${value}"]`);
  if (!input) throw new Error(`radio ${name}=${value} missing`);
  input.checked = true;
  input.dispatchEvent(new Event('change', { bubbles: true }));
  flushSync();
}

function sessionRow(goAccount: string | null = null) {
  return {
    id: CONVERSATION_ID,
    title: 'Рабочий чат',
    title_source: 'owner',
    color: null,
    pinned: false,
    archived: false,
    trashed_at: null,
    groups: [],
    group_pins: [],
    parent_id: null,
    side_of: null,
    spawn_depth: 0,
    machine: { id: M1, name: 'workstation' },
    harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
    workdir: '/work',
    created_at: '2026-12-17T09:00:00.000Z',
    last_activity_at: '2026-12-17T09:05:00.000Z',
    model: MODEL,
    effort: 'high',
    permission_mode: 'ask',
    activity: { state: 'idle' },
    unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    crunch: { enabled: false },
    go_account: goAccount,
  };
}

function saveButton(root: ParentNode): HTMLButtonElement {
  const button = [...root.querySelectorAll<HTMLButtonElement>('button')].find(
    (item) => item.textContent?.trim() === 'Сохранить',
  );
  if (!button) throw new Error('save button missing');
  return button;
}

async function openEditor(schedule: Record<string, unknown> | null = scheduleFixture()) {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(ScheduleEditor, {
    target,
    props: {
      schedule: schedule as never,
      runtime: runtime as never,
      store: { load: vi.fn(async () => undefined) } as never,
      done,
      cancel: vi.fn(),
    },
  });
  flushSync();
  await settle();
  return target;
}

describe('ScheduleEditor Go intent', () => {
  it('shows the saved Go choice on a new-session route and keeps it by omission on cosmetic edits', async () => {
    const target = await openEditor();
    const wrapper = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-schedule-go]');
        expect(found, 'schedule Go block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    const select = wrapper.querySelector<HTMLSelectElement>('select');
    expect(select?.value).toBe('explicit:go-a');

    setValue(field(target, 'Название'), 'Новое имя');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(patchBodies[0]!, 'go_intent')).toBe(false);
    expect(patchBodies[0]!.name).toBe('Новое имя');
    await vi.waitFor(() => expect(done).toHaveBeenCalledWith(SCHEDULE_ID), { timeout: 800 });
  });

  it.each([
    ['Рабочая папка', 'workdir', '/other'],
    ['Режим разрешений', 'permission_mode', 'bypass'],
  ])('offers explicit reselection of the same native label after refusing %s', async (label, key, value) => {
    accountsData = Object.assign(accountsView('none'), {
      native_start_available: true,
      native_choices: [{
        machine_id: M1, harness: 'opencode', model: MODEL, effort: 'high',
        label: 'go-a', revision: 'confirmed', status: 'measured',
      }],
    });
    const target = await openEditor();
    setValue(field(target, label), value);
    nextPatchFailure = envelope('schedule_invalid', 'Некорректное расписание', { field: 'go_intent' });
    saveButton(target).click();
    await settle();
    expect(patchBodies).toHaveLength(1);
    expect(patchBodies[0]).not.toHaveProperty('go_intent');
    expect(patchBodies[0]).toMatchObject({ base_revision: 3, target: { [key]: value } });
    expect(done).not.toHaveBeenCalled();
    const picker = target.querySelector<HTMLElement>('[data-schedule-go]')!;
    expect(picker.querySelector('[role="alert"]')?.textContent).toContain('Выберите подписку Go заново');
    expect(field(target, label).value).toBe(value);
    expect(field(target, 'Подписка Go').value).toBe('explicit:go-a');
    const confirm = [...picker.querySelectorAll('button')].find((button) =>
      button.textContent?.includes('Снова выбрать «go-a»'),
    );
    expect(confirm).toBeDefined();
    confirm!.click();
    await settle();
    expect(picker.querySelector('[role="alert"]')).toBeNull();
    expect(patchBodies).toHaveLength(1);
    saveButton(target).click();
    await settle();
    expect(patchBodies[1]).toEqual({
      ...patchBodies[0], go_intent: { kind: 'explicit', account: 'go-a' },
    });
    expect(done).toHaveBeenCalledWith(SCHEDULE_ID);
  });

  it('sends null only on a deliberate clear from the Go picker', async () => {
    const target = await openEditor();
    const wrapper = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-schedule-go]');
        expect(found, 'schedule Go block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    const select = wrapper.querySelector<HTMLSelectElement>('select')!;
    setValue(select, 'absent');
    setValue(field(target, 'Название'), 'Очистка выбора');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
  });

  it('preserves an unknown old Go intent on edit and explains it without raw payload', async () => {
    const target = await openEditor(
      scheduleFixture({ go_intent: { kind: 'future', marker: 'RAW_OLD_GO' } as never, go_account: null }),
    );
    const note = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-unknown"]');
        expect(found, 'unknown schedule Go note').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(note.textContent).toContain('не распознан');
    expect(note.textContent).not.toContain('RAW_OLD_GO');
    setValue(field(target, 'Название'), 'Косметика');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(patchBodies[0]!, 'go_intent')).toBe(false);
  });

  it('pins an existing chat continuation without offering another account', async () => {
    const target = await openEditor(
      scheduleFixture({
        target: { kind: 'existing_session', conversation_id: CONVERSATION_ID },
      }),
    );
    const note = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'pinned schedule chat note').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(note.textContent).toContain('не меняется');
    expect(target.querySelector('[data-schedule-go] select')).toBeNull();
    setValue(field(target, 'Название'), 'Косметика чата');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(patchBodies[0]!, 'go_intent')).toBe(false);
  });

  it.each(['pi', 'opencode'])('saves an explicit native %s subscription without enabling auto', async (harness) => {
    const row = {
      machine_id: M1, harness, model: MODEL, effort: 'high',
      label: 'go-only', revision: 'confirmed', status: 'measured',
    };
    routingTasks = { bugfix: { candidates: [{ harness, model: MODEL, effort: 'high' }] } };
    accountsData = Object.assign(accountsView('none'), {
      native_start_available: true,
      native_choices: [
        row,
        { ...row, label: 'wrong-machine', machine_id: 'other' },
        { ...row, label: 'wrong-effort', effort: 'low' },
        { ...row, label: 'not-approved', status: 'unapproved', revision: null },
        { ...row, label: 'ambiguous' },
        { ...row, label: 'ambiguous', revision: 'different' },
      ],
    });
    const target = await openEditor(null);
    setValue(field(target, 'Название'), 'Проверка');
    setValue(field(target, 'Машина'), M1);
    setValue(field(target, 'Рабочая папка'), '/work');
    setValue(field(target, 'Тип задачи'), 'bugfix');
    setValue(field(target, 'Подсказка'), 'Прогони тесты');
    await settle();
    const select = target.querySelector<HTMLSelectElement>('[data-schedule-go] select');
    expect(select).not.toBeNull();
    expect(values(select!)).toEqual(['absent', 'explicit:go-only']);
    setValue(select!, 'explicit:go-only');
    saveButton(target).click();
    await settle();
    expect(createBodies[0]?.go_intent).toEqual({ kind: 'explicit', account: 'go-only' });
  });

  function splitAuto(ownerAllowed: boolean) {
    const candidates = ['opencode', 'pi'].map((harness) => ({ harness, model: MODEL, effort: 'high' }));
    routingTasks = { bugfix: { isolated: false, candidates } };
    const [main, secondary] = candidates.map((candidate, i) => ({
      ...candidate, label: i ? 'secondary' : 'main',
    }));
    accountsData = Object.assign(accountsView('none'), {
      native_start_available: true,
      native_choices: [main, secondary].map((candidate, i) => ({
        ...candidate, machine_id: M1, owner_auto_allowed: !i && ownerAllowed,
        revision: String(i), status: 'measured',
      })),
    });
    const data = { origin: 'delegate', saved: [main], candidates: [secondary], revision: 'regrant' };
    previewAuto = () => jsonResponse(data);
    return data;
  }

  it.each([true, false])('uses delegated native Auto after regrant with owner consent %s', async (ownerAllowed) => {
    splitAuto(ownerAllowed);
    const schedule = scheduleFixture({ go_intent: { kind: 'native_auto' }, go_account: null });
    const root = await openEditor(schedule);
    const block = root.querySelector('[data-schedule-go]')!;
    expect(block.textContent).toContain('secondary');
    expect(block.querySelector('[data-auto-saved]')?.textContent).toContain('main');
    const fresh = block.querySelector('[data-auto-candidates]')!;
    expect(fresh.textContent).toContain('secondary');
    expect(fresh.textContent).not.toContain('main');
    expect(calls.find((c) => c.path.endsWith('/native-auto-preview'))?.body).toEqual({
      target: schedule.target, schedule_id: schedule.id, base_revision: schedule.revision,
    });
    reselectAuto(block);
    await settle();
    saveButton(root).click();
    await settle();
    expect(patchBodies[0]).toMatchObject({ go_intent: { kind: 'native_auto' }, native_auto_revision: 'regrant' });
  });

  function reselectAuto(root: ParentNode) {
    const button = [...root.querySelectorAll('button')].find((item) => item.textContent?.includes('Снова выбрать Авто'));
    expect(button).toBeDefined();
    button!.click();
    flushSync();
  }

  it('discards late native Auto previews and never submits a changed target without reselection', async () => {
    const data = splitAuto(true);
    const root = await openEditor(scheduleFixture({ go_intent: { kind: 'native_auto' }, go_account: null }));
    reselectAuto(root);
    let resolve!: (response: Response) => void;
    previewAuto = () => new Promise<Response>((done) => { resolve = done; });
    setValue(field(root, 'Рабочая папка'), '/old');
    await settle();
    expect(root.querySelector('[data-auto-candidates]')).toBeNull();
    previewAuto = () => jsonResponse({ ...data, revision: 'current' });
    setValue(field(root, 'Рабочая папка'), '/current');
    await settle();
    resolve(jsonResponse({ ...data, candidates: data.saved, revision: 'late' }));
    await settle();
    expect(root.querySelector('[data-auto-candidates]')?.textContent).toContain('secondary');
    saveButton(root).click();
    await settle();
    expect(patchBodies).toHaveLength(0);
    reselectAuto(root);
    saveButton(root).click();
    await settle();
    expect(patchBodies[0]).toMatchObject({ target: { workdir: '/current' }, native_auto_revision: 'current' });
  });

  it('requires a new deliberate choice after native Auto refusal', async () => {
    const data = splitAuto(false);
    const root = await openEditor(scheduleFixture({ go_intent: { kind: 'native_auto' }, go_account: null }));
    reselectAuto(root);
    nextPatchFailure = envelope('schedule_invalid', 'Отказ', { field: 'go_intent' });
    previewAuto = () => jsonResponse({ ...data, candidates: data.saved, revision: 'replacement' });
    saveButton(root).click();
    await settle();
    expect(root.querySelector('[data-auto-candidates]')?.textContent).toContain('main');
    saveButton(root).click();
    await settle();
    expect(patchBodies).toHaveLength(1);
    reselectAuto(root);
    saveButton(root).click();
    await settle();
    expect(patchBodies[1]?.native_auto_revision).toBe('replacement');
  });

  it('keeps saved native Auto by omission if the preview fails without falling back to owner labels', async () => {
    splitAuto(true);
    previewAuto = () => envelope('schedule_invalid', 'Отказ');
    const root = await openEditor(scheduleFixture({ go_intent: { kind: 'native_auto' }, go_account: null }));
    expect(root.querySelector('[data-schedule-go]')?.textContent).not.toContain('main');
    setValue(field(root, 'Название'), 'Проверка');
    saveButton(root).click();
    await settle();
    expect(patchBodies).toHaveLength(1);
    expect(patchBodies[0]).not.toHaveProperty('go_intent');
    expect(patchBodies[0]).not.toHaveProperty('native_auto_revision');
  });

  it('keeps native Auto distinct on a paired schedule until deliberately selected', async () => {
    const candidates = ['pi', 'opencode'].map((harness) => ({ harness, model: MODEL, effort: 'high' }));
    routingTasks = { bugfix: { isolated: false, candidates } };
    accountsData = Object.assign(accountsView('none'), {
      native_start_available: true,
      native_choices: candidates.map((candidate) => ({
        ...candidate, machine_id: M1, owner_auto_allowed: true,
        label: 'go-' + candidate.harness, revision: candidate.harness, status: 'measured'
      }))
    });
    previewAuto = () => jsonResponse({
      origin: 'owner', saved: [], revision: 'new-owner',
      candidates: candidates.map((row) => ({ ...row, label: 'go-' + row.harness })),
    });
    const target = await openEditor(null);
    setValue(field(target, 'Название'), 'Проверка');
    setValue(field(target, 'Машина'), M1);
    setValue(field(target, 'Рабочая папка'), '/work');
    setValue(field(target, 'Тип задачи'), 'bugfix');
    setValue(field(target, 'Подсказка'), 'Прогони тесты');
    await settle();
    const select = target.querySelector<HTMLSelectElement>('[data-schedule-go] select');
    expect(select?.value).toBe('absent');
    expect(values(select!)).toContain('native_auto');
    setValue(select!, 'native_auto');
    saveButton(target).click();
    await settle();
    expect(createBodies[0]?.go_intent).toEqual({ kind: 'native_auto' });
    expect(createBodies[0]?.native_auto_revision).toBe('new-owner');
    const previews = calls.filter((c) => c.path.endsWith('/native-auto-preview'));
    expect(previews.map((c) => c.body)).toEqual([{ target: createBodies[0]?.target }]);
  });

  it('creates a route schedule without go_intent by default and sends auto only when chosen', async () => {
    const target = await openEditor(null);
    setValue(field(target, 'Название'), 'Новое расписание');
    setValue(field(target, 'Машина'), M1);
    setValue(field(target, 'Рабочая папка'), '/work');
    setValue(field(target, 'Тип задачи'), 'bugfix');
    setValue(field(target, 'Подсказка'), 'Прогони тесты');
    await settle();

    const wrapper = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-schedule-go]');
        expect(found, 'schedule Go block on create').not.toBeNull();
        const select = found!.querySelector<HTMLSelectElement>('select');
        expect(select, 'schedule Go select').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    const select = wrapper.querySelector<HTMLSelectElement>('select')!;
    expect(select.value).toBe('absent');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(createBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(createBodies[0]!, 'go_intent')).toBe(false);

    // Второе создание: явно выбираем Авто в том же открытом редакторе после возврата.
    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    createBodies = [];
    const second = await openEditor(null);
    setValue(field(second, 'Название'), 'Авто расписание');
    setValue(field(second, 'Машина'), M1);
    setValue(field(second, 'Рабочая папка'), '/work');
    setValue(field(second, 'Тип задачи'), 'bugfix');
    setValue(field(second, 'Подсказка'), 'Прогони тесты');
    await settle();
    const secondWrapper = await vi.waitFor(
      () => {
        const found = second.querySelector<HTMLElement>('[data-schedule-go] select');
        expect(found).not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    setValue(secondWrapper as HTMLSelectElement, 'auto');
    saveButton(second).click();
    flushSync();
    await vi.waitFor(() => expect(createBodies).toHaveLength(1), { timeout: 800 });
    expect(createBodies[0]!.go_intent).toEqual({ kind: 'auto' });
    expect(JSON.stringify(createBodies[0]!.go_intent)).not.toContain('account');
  });

  it('shows a server target refusal for a new-session schedule instead of swallowing it', async () => {
    const target = await openEditor();
    nextPatchFailure = envelope('schedule_invalid', 'Некорректное расписание', { field: 'target' });
    setValue(field(target, 'Название'), 'Отказ');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    const error = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-target-error"]');
        expect(found, 'schedule target refusal').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(error.textContent).toContain('Некорректное расписание');
    expect(done).not.toHaveBeenCalled();
  });


  it('scopes Go accounts to the selected task candidates and retains an explained stale saved choice', async () => {
    const scoped = accountsView('two');
    const goBPi = scoped.accounts[1]!.consumers.find((consumer) => consumer.harness === 'pi')!;
    goBPi.models = [{ model: MODEL, efforts: ['low'], default_effort: 'low' }];
    accountsData = scoped;
    routingTasks = {
      bugfix: { title: 'Исправление', candidates: [{ harness: 'pi', model: MODEL, effort: 'low' }] },
      docs: { title: 'Документы', candidates: [{ harness: 'codex', model: 'default' }] },
      limited: {
        title: 'Уровень',
        candidates: [{ harness: 'pi', model: MODEL, levels: ['xhigh'] }],
      },
    };

    const target = await openEditor(scheduleFixture({ go_intent: null, go_account: null }));
    const select = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLSelectElement>('[data-schedule-go] select');
        expect(found, 'scoped Go select').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(values(select)).toEqual(['absent', 'explicit:go-b', 'auto']);
    expect(values(select)).not.toContain('explicit:go-a');

    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    const docs = await openEditor(
      scheduleFixture({
        target: {
          kind: 'new_session',
          machine_id: M1,
          workdir: '/work',
          route: { task_type: 'docs' },
          permission_mode: 'ask',
          preset: 'clean',
        },
        go_intent: null,
        go_account: null,
      }),
    );
    await settle();
    expect(docs.querySelector('[data-schedule-go] select')).toBeNull();

    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    const limited = await openEditor(
      scheduleFixture({
        target: {
          kind: 'new_session',
          machine_id: M1,
          workdir: '/work',
          route: { task_type: 'limited', level: 'high' },
          permission_mode: 'ask',
          preset: 'clean',
        },
        go_intent: null,
        go_account: null,
      }),
    );
    await settle();
    expect(limited.querySelector('[data-schedule-go] select')).toBeNull();

    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    const stale = await openEditor(
      scheduleFixture({
        target: {
          kind: 'new_session',
          machine_id: M1,
          workdir: '/work',
          route: { task_type: 'docs' },
          permission_mode: 'ask',
          preset: 'clean',
        },
        go_intent: { kind: 'explicit', account: 'go-a' },
        go_account: 'go-a',
      }),
    );
    const staleSelect = await vi.waitFor(
      () => {
        const found = stale.querySelector<HTMLSelectElement>('[data-schedule-go] select');
        expect(found, 'stale Go select').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(staleSelect.value).toBe('explicit:go-a');
    expect(values(staleSelect)).toContain('explicit:go-a');
    expect(values(staleSelect)).not.toContain('explicit:go-b');
    expect(stale.textContent).toContain('недоступен');
    setValue(staleSelect, 'absent');
    setValue(field(stale, 'Название'), 'Очистить устаревший выбор');
    saveButton(stale).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
  });

  it('blocks hidden Go choice on a manual executor, allows clear and sends null on PATCH', async () => {
    const target = await openEditor();
    await vi.waitFor(() => expect(target.querySelector('[data-schedule-go] select')).not.toBeNull(), { timeout: 800 });
    chooseRadio(target, 'schedule-executor', 'explicit');
    chooseRadio(target, 'schedule-harness', 'opencode');
    setValue(field(target, 'Модель'), MODEL);
    setValue(field(target, 'Усилие'), 'high');
    await settle();
    const blocked = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
    expect(blocked, 'manual incompatible Go block').not.toBeNull();
    expect(blocked!.textContent).toContain('Очистите выбор');
    expect(blocked!.textContent).not.toContain('не действует');
    expect(blocked!.textContent).not.toContain('сохранится без изменений');
    expect(target.querySelector('[data-schedule-go] select')).toBeNull();
    saveButton(target).click();
    flushSync();
    await settle();
    expect(patchBodies).toHaveLength(0);
    const clear = target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button');
    expect(clear, 'clear Go action').not.toBeNull();
    clear!.click();
    flushSync();
    expect(target.querySelector('[data-role="schedule-go-incompatible"]')).toBeNull();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
    expect((patchBodies[0]!.target as { executor: unknown }).executor).toEqual({
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    });
  });

  it('blocks hidden Go choice on a report target and allows clearing without returning to a route', async () => {
    runtime.list.items.set(CONVERSATION_ID, sessionRow(null));
    const target = await openEditor();
    await vi.waitFor(() => expect(target.querySelector('[data-schedule-go] select')).not.toBeNull(), { timeout: 800 });
    chooseRadio(target, 'schedule-target', 'session_report');
    setValue(field(target, 'Сессия'), CONVERSATION_ID);
    await settle();
    const blocked = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
    expect(blocked, 'report incompatible Go block').not.toBeNull();
    expect(blocked!.textContent).toContain('Очистите выбор');
    saveButton(target).click();
    flushSync();
    await settle();
    expect(patchBodies).toHaveLength(0);
    target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button')!.click();
    flushSync();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
    expect((patchBodies[0]!.target as { kind: string }).kind).toBe('session_report');
  });

  it('shows the selected session row pinned account without schedule intent and never treats Auto as an account', async () => {
    runtime.list.items.set(CONVERSATION_ID, sessionRow('go-b'));
    const existingTarget = { kind: 'existing_session', conversation_id: CONVERSATION_ID };
    const target = await openEditor(
      scheduleFixture({ target: existingTarget, go_intent: null, go_account: null }),
    );
    const note = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'pinned account from selected row').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(note.textContent).toContain('go-b');
    expect(note.textContent).not.toMatch(/аккаунт\s+Авто/i);
    expect(target.querySelector('[data-schedule-go] select')).toBeNull();
    setValue(field(target, 'Название'), 'Косметика закреплённого чата');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(patchBodies[0]!, 'go_intent')).toBe(false);

    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    patchBodies = [];
    runtime.list.items.clear();
    const autoTarget = await openEditor(
      scheduleFixture({
        target: existingTarget,
        go_intent: { kind: 'auto' },
        go_account: null,
      }),
    );
    const autoNote = await vi.waitFor(
      () => {
        const found = autoTarget.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'auto existing chat note').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(autoNote.textContent).toContain('Авто');
    expect(autoNote.textContent).not.toContain('закреплённом выборе (Авто)');
    expect(autoNote.textContent).not.toMatch(/аккаунт\s+Авто/i);
  });

  it('blocks conflicting explicit Go choice on an existing pinned chat and clears it with null', async () => {
    runtime.list.items.set(CONVERSATION_ID, sessionRow('go-b'));
    const target = await openEditor(
      scheduleFixture({
        target: { kind: 'existing_session', conversation_id: CONVERSATION_ID },
        go_intent: { kind: 'explicit', account: 'go-a' },
        go_account: 'go-a',
      }),
    );
    const blocked = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
        expect(found, 'conflicting pinned account block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(blocked.textContent).toContain('go-b');
    expect(blocked.textContent).toContain('сохранение');
    expect(blocked.textContent).not.toContain('отклонит запуск');
    saveButton(target).click();
    flushSync();
    await settle();
    expect(patchBodies).toHaveLength(0);
    target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button')!.click();
    flushSync();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
  });

  it('keeps literal lowercase auto as an account name separate from automatic intent', async () => {
    expect(sessionGoAccount({ go_account: 'auto' })).toBe('auto');
    expect(sessionGoAccount({ go_account: 'go-b' })).toBe('go-b');
    expect(sessionGoAccount({ go_account: null })).toBe('');
    expect(sessionGoAccount(undefined)).toBe('');

    const existingTarget = { kind: 'existing_session', conversation_id: CONVERSATION_ID };
    runtime.list.items.set(CONVERSATION_ID, sessionRow('auto'));
    const target = await openEditor(
      scheduleFixture({
        target: existingTarget,
        go_intent: { kind: 'explicit', account: 'auto' },
        go_account: 'auto',
      }),
    );
    const note = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'literal auto pinned account note').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(note.textContent).toContain('закреплённом аккаунте auto');
    expect(note.textContent).not.toContain('аккаунт Авто');
    expect(target.querySelector('[data-role="schedule-go-incompatible"]')).toBeNull();

    await unmount(component!);
    component = undefined;
    document.body.textContent = '';
    const automatic = await openEditor(
      scheduleFixture({
        target: existingTarget,
        go_intent: { kind: 'auto' },
        go_account: null,
      }),
    );
    const autoNote = await vi.waitFor(
      () => {
        const found = automatic.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'automatic intent note with literal auto account').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(autoNote.textContent).toContain('закреплённом аккаунте auto');
    expect(autoNote.textContent).toContain('Выбор расписания — Авто');
    expect(automatic.querySelector('[data-role="schedule-go-incompatible"]')).toBeNull();
  });

  it('blocks create route selection switched to an ordinary chat and omits go_intent after clear', async () => {
    runtime.list.items.set(CONVERSATION_ID, sessionRow(null));
    const target = await openEditor(null);
    setValue(field(target, 'Название'), 'Расписание в чат');
    setValue(field(target, 'Машина'), M1);
    setValue(field(target, 'Рабочая папка'), '/work');
    setValue(field(target, 'Тип задачи'), 'bugfix');
    setValue(field(target, 'Подсказка'), 'Прогони тесты');
    await settle();
    const picker = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLSelectElement>('[data-schedule-go] select');
        expect(found, 'create route Go select').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    setValue(picker, 'auto');
    chooseRadio(target, 'schedule-target', 'existing_session');
    setValue(field(target, 'Сессия'), CONVERSATION_ID);
    await settle();
    const blocked = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
        expect(found, 'ordinary chat create block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(blocked.textContent).toContain('нет закреплённой подписки');
    expect(blocked.textContent).toContain('сохранение');
    expect(blocked.textContent).not.toContain('отклонит запуск');
    expect(blocked.textContent).not.toContain('закреплённом выборе');
    saveButton(target).click();
    flushSync();
    await settle();
    expect(createBodies).toHaveLength(0);
    target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button')!.click();
    flushSync();
    expect(target.querySelector('[data-role="schedule-go-incompatible"]')).toBeNull();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(createBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(createBodies[0]!, 'go_intent')).toBe(false);
    expect((createBodies[0]!.target as { kind: string }).kind).toBe('existing_session');
  });

  it('blocks edit Auto selection moved to an ordinary chat and sends null on clear', async () => {
    runtime.list.items.set(CONVERSATION_ID, sessionRow(null));
    const target = await openEditor(scheduleFixture({ go_intent: { kind: 'auto' }, go_account: null }));
    chooseRadio(target, 'schedule-target', 'existing_session');
    setValue(field(target, 'Сессия'), CONVERSATION_ID);
    await settle();
    const blocked = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
        expect(found, 'ordinary chat edit block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(blocked.textContent).toContain('нет закреплённой подписки');
    expect(blocked.textContent).toContain('сохранение');
    expect(blocked.textContent).not.toContain('отклонит запуск');
    expect(blocked.textContent).not.toContain('закреплённом выборе');
    saveButton(target).click();
    flushSync();
    await settle();
    expect(patchBodies).toHaveLength(0);
    target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button')!.click();
    flushSync();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
    expect((patchBodies[0]!.target as { kind: string }).kind).toBe('existing_session');
  });

  it('warns unconfirmed binding for an incomplete selected row and blocks until clear', async () => {
    const incomplete = sessionRow(null) as Record<string, unknown>;
    delete incomplete.go_account;
    runtime.list.items.set(CONVERSATION_ID, incomplete as never);
    const target = await openEditor();
    chooseRadio(target, 'schedule-target', 'existing_session');
    setValue(field(target, 'Сессия'), CONVERSATION_ID);
    await settle();
    const blocked = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-incompatible"]');
        expect(found, 'incomplete row block').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(blocked.textContent).toContain('нет сведений');
    expect(blocked.textContent).toContain('сохранение');
    expect(blocked.textContent).not.toContain('отклонит запуск');
    expect(blocked.textContent).not.toContain('закреплённом выборе');
    saveButton(target).click();
    flushSync();
    await settle();
    expect(patchBodies).toHaveLength(0);
    target.querySelector<HTMLButtonElement>('[data-role="schedule-go-clear"] button')!.click();
    flushSync();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(patchBodies[0]!.go_intent).toBeNull();
  });

  it('preserves cosmetic edit of unchanged existing target with unloaded row without claiming a binding', async () => {
    runtime.list.items.clear();
    const existingTarget = { kind: 'existing_session', conversation_id: CONVERSATION_ID };
    const target = await openEditor(
      scheduleFixture({
        target: existingTarget,
        go_intent: { kind: 'explicit', account: 'go-a' },
        go_account: 'go-a',
      }),
    );
    const note = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="schedule-go-pinned"]');
        expect(found, 'legacy unloaded row note').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(note.textContent).toContain('не подтверждена');
    expect(note.textContent).not.toContain('закреплённом аккаунте');
    expect(note.textContent).toContain('не меняется');
    expect(target.querySelector('[data-role="schedule-go-incompatible"]')).toBeNull();
    setValue(field(target, 'Название'), 'Косметика без строки чата');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(patchBodies).toHaveLength(1), { timeout: 800 });
    expect(Object.prototype.hasOwnProperty.call(patchBodies[0]!, 'go_intent')).toBe(false);
  });

});
