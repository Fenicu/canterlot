import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import NewSession from '#lib/screens/sessions/NewSession.svelte';
import { ApiError } from '#lib/api/http.js';
import type { GoAccountsView } from '#lib/go/types.js';
import type { ListRow } from '#lib/stores/list.svelte.js';
import { M1, M2, MODEL, MODEL_ALT, twoAccountsView } from './fixtures.js';

const DEEPSEEK_TITLE = 'DeepSeek V4.1 Flash';

const mocks = vi.hoisted(() => ({
  previewRouting: vi.fn(),
  policy: vi.fn(),
  getGoAccounts: vi.fn(),
  bodies: [] as Record<string, unknown>[],
  kinds: [] as string[],
  run: vi.fn(),
  goto: vi.fn(async () => undefined),
  state: {
    secondMachine: false,
    ambientModels: [] as { id: string; title: string; efforts: string[] }[],
    claudeModels: [{ id: 'opus', title: 'Opus', efforts: ['low', 'high'] }],
    previous: null as Partial<ListRow> | null
  }
}));

vi.mock('$app/state', () => ({ page: { url: new URL('https://chat.test/sessions/new') } }));
vi.mock('$app/navigation', () => ({ goto: mocks.goto }));
vi.mock('$app/paths', () => ({ resolve: (path: string) => path }));
vi.mock('#lib/go/api.js', () => ({
  getGoAccounts: mocks.getGoAccounts,
  goAccountsUnavailable: (err: unknown) =>
    Boolean(err && typeof err === 'object' && [404, 405].includes((err as { status?: number }).status ?? 0))
}));
vi.mock('#lib/api/client.js', () => ({
  recentWorkdirs: vi.fn(async () => ({ data: { workdirs: [] } })),
  suggestWorkdirs: vi.fn(async () => ({ data: { suggestions: [] } })),
  claudeHistories: vi.fn(async () => ({ data: { histories: [] } })),
  listPresets: vi.fn(async () => ({ data: [] })),
  getRoutingPolicy: vi.fn(async () => ({
    data: {
      policy: mocks.policy() ?? null,
      revision: 0,
      builtin: { task_types: { bugfix: { title: 'Исправление' } } }
    }
  })),
  previewRouting: mocks.previewRouting
}));
vi.mock('#lib/api/config.js', () => ({ loadConfig: vi.fn(async () => ({ defaults: {} })) }));

type TestMachine = { harnesses: readonly { id: string; permission_modes?: readonly string[] }[] };
let machines: SvelteMap<string, TestMachine>;

function machineCatalog(entries: (readonly [string, TestMachine])[]) {
  machines = new SvelteMap(entries);
  return machines;
}

function updatePermissions(modes: string[] | undefined) {
  const machine = machines.get(M1)!;
  machines.set(M1, {
    ...machine,
    harnesses: machine.harnesses.map((item) =>
      item.id === 'opencode' ? { ...item, permission_modes: modes } : item
    )
  });
}

vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => ({
    machines: {
      items: machineCatalog((mocks.state.secondMachine ? [M1, M2] : [M1]).map((id) =>
        [
          id,
          {
            id,
            name: id === M1 ? 'workstation' : 'machine-b',
            availability: 'ready',
            home_dir: '/srv/demo',
            capabilities: ['pilot_v1'],
            harnesses: [
              {
                id: 'claude_code',
                title: 'Claude Code',
                provider: 'claude',
                permission_modes: ['bypass', 'ask'],
                models: mocks.state.claudeModels
              },
              {
                id: 'opencode',
                title: 'OpenCode',
                provider: 'opencode',
                permission_modes: ['owner', 'bypass'],
                models: mocks.state.ambientModels
              },
              {
                id: 'pi',
                title: 'Pi',
                provider: 'pi',
                permission_modes: ['owner', 'bypass'],
                models: []
              }
            ]
          }
        ] as const
      ))
    },
    list: {
      presets: [],
      status: 'live',
      items: new Map(
        mocks.state.previous?.id ? [[mocks.state.previous.id, mocks.state.previous]] : []
      ),
      routingRevision: 0
    },
    journal: {
      ops: new Map(),
      begin: async (kind: string, body: Record<string, unknown>, opts: { key: string }) => {
        mocks.kinds.push(kind);
        mocks.bodies.push(body);
        return { key: opts.key, kind, body, state: 'saving' };
      },
      run: mocks.run,
      discard() {}
    }
  })
}));

function decision(goAccount: string | null = 'go-primary') {
  return {
    policy_revision: 3,
    task_type: 'bugfix',
    level: 'medium',
    harness: 'opencode',
    model: MODEL,
    effort: 'high',
    nudge: false,
    ...(goAccount ? { go_account: goAccount, go_pricing: 'paid', go_basis: 'auto_paid', go_intent: 'auto' } : {}),
    considered: []
  };
}

function previewBody(body: Record<string, unknown>) {
  const go = body.go_intent as { kind?: string; account?: string } | undefined;
  return {
    data: {
      decision: decision(),
      considered: [],
      machine: { stale: false },
      guard: { stale: false, blocked: false, violations: [] },
      go: {
        policy_revision: 3,
        turn_cost: 5,
        selected: {
          account: 'go-primary',
          harness: 'opencode',
          model: MODEL,
          pricing: 'paid',
          intent: go?.kind ?? 'auto',
          basis: go?.kind === 'explicit' ? 'explicit' : 'auto_paid'
        },
        candidates: [
          {
            harness: 'opencode',
            model: MODEL,
            account_intent: go?.kind === 'explicit' ? `explicit:${go.account}` : 'auto',
            verdict: 'chosen',
            reason: '',
            selected_account: 'go-primary',
            accounts: [
              {
                account: 'go-primary',
                outcome: 'selected',
                reason: '',
                score: {
                  M: 60,
                  K: 5,
                  score: 55,
                  active_paid: 0,
                  awaiting_reflection_paid: 0,
                  unobserved: 0
                }
              }
            ]
          }
        ]
      }
    }
  };
}

let instance: ReturnType<typeof mount> | undefined;

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await vi.advanceTimersByTimeAsync(400);
    await tick();
  }
  flushSync();
}

async function open(props: Record<string, unknown> = {}): Promise<HTMLElement> {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(NewSession, { target, props: { goEnabled: true, ...props } as never });
  await settle();
  return target;
}

const radio = (target: HTMLElement, value: string) =>
  target.querySelector<HTMLInputElement>(`input[type="radio"][value="${value}"]`)!;

function selectOf(target: HTMLElement, label: string): HTMLSelectElement | null {
  const node = [...target.querySelectorAll('label')].find((item) => item.textContent?.trim() === label);
  return node ? target.querySelector<HTMLSelectElement>(`#${CSS.escape(node.htmlFor)}`) : null;
}

async function choose(select: HTMLSelectElement | null, value: string): Promise<void> {
  expect(select).not.toBeNull();
  select!.value = value;
  select!.dispatchEvent(new Event('change', { bubbles: true }));
  await settle();
}

async function pick(target: HTMLElement, harness: string): Promise<void> {
  radio(target, harness).click();
  await settle();
}

function pickerSelect(target: HTMLElement): HTMLSelectElement | null {
  return target.querySelector<HTMLSelectElement>('[data-go-picker] select');
}

const button = (target: HTMLElement, text: string) =>
  [...target.querySelectorAll('button')].find((item) => item.textContent?.trim() === text)!;

beforeEach(() => {
  vi.useFakeTimers();
  mocks.bodies.length = 0;
  mocks.kinds.length = 0;
  mocks.state.ambientModels = [];
  mocks.state.secondMachine = false;
  mocks.state.previous = null;
  mocks.getGoAccounts.mockReset();
  mocks.getGoAccounts.mockResolvedValue({ data: twoAccountsView() satisfies GoAccountsView });
  mocks.previewRouting.mockReset();
  mocks.previewRouting.mockImplementation(async (body: Record<string, unknown>) => previewBody(body));
  mocks.run.mockReset();
  mocks.run.mockImplementation(async (op: { state: string; result?: unknown }) => {
    op.state = 'committed';
    op.result = { conversation_id: 'conv-new' };
  });
});

afterEach(() => {
  if (instance) unmount(instance);
  instance = undefined;
  document.body.replaceChildren();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('sessions/new Go picker', () => {
  it('shows both same-model accounts on Pi, only A on OpenCode, and sends explicit without account null', async () => {
    const target = await open();
    expect(selectOf(target, 'Модель')).not.toBeNull();

    await pick(target, 'pi');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    const piPicker = pickerSelect(target);
    expect(piPicker).not.toBeNull();
    expect([...piPicker!.options].map((option) => option.value)).toEqual([
      'absent',
      'explicit:go-primary',
      'explicit:go-pi',
      'auto'
    ]);
    expect(target.textContent).toContain('Проектный конфиг OpenCode отключён');

    await pick(target, 'opencode');
    const opencodePicker = pickerSelect(target);
    expect(opencodePicker).not.toBeNull();
    expect([...opencodePicker!.options].map((option) => option.value)).toEqual([
      'absent',
      'explicit:go-primary',
      'auto'
    ]);
    await choose(opencodePicker, 'explicit:go-primary');
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      machine_id: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });
    expect(JSON.stringify(mocks.bodies[0]!.go_intent)).not.toContain('null');
  });

  it('does not implicitly choose Go from a previous session or its assigned account', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    mocks.state.previous = {
      id: 'prev-go',
      title: 'Прошлый именованный чат',
      title_source: 'user',
      color: null,
      pinned: false,
      archived: false,
      groups: [],
      group_pins: [],
      parent_id: null,
      spawn_depth: 0,
      machine: { id: M1, name: 'workstation' },
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      workdir: '/srv/demo',
      created_at: '2026-12-17T09:00:00.000Z',
      model: MODEL,
      effort: 'high',
      permission_mode: 'bypass',
      activity: { state: 'idle', evidence: {} },
      unread_count: 0,
      queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
      crunch: { enabled: false },
      last_activity_at: null,
      go_account: 'go-primary',
      go_confirmed: true
    };
    const target = await open();
    const edit = target.querySelector<HTMLButtonElement>('[data-role="new-session-summary"] + button');
    if (edit) {
      edit.click();
      await settle();
    }
    const picker = pickerSelect(target);
    expect(picker).not.toBeNull();
    expect(picker!.value).toBe('absent');
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect('go_intent' in mocks.bodies[0]!).toBe(false);
    expect(mocks.bodies[0]!.start).toBe(true);
  });

  it('hides the Go picker for another provider even after an explicit choice', async () => {
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(pickerSelect(target)).not.toBeNull();

    await pick(target, 'claude_code');
    await choose(selectOf(target, 'Модель'), 'opus');
    await choose(selectOf(target, 'Усилие'), 'high');
    expect(pickerSelect(target)).toBeNull();
  });

  it('requires an explicit Go choice for a model only declared by a named profile', async () => {
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');

    const create = button(target, 'Создать');
    expect(create.disabled).toBe(true);
    expect(target.textContent).toContain('Выберите подписку Go');
    expect(pickerSelect(target)!.value).toBe('absent');

    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(button(target, 'Создать').disabled).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });
  });

  it('rejects a mismatched explicit choice until the owner edits it', async () => {
    const target = await open();
    await pick(target, 'pi');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    await choose(pickerSelect(target), 'explicit:go-pi');

    await pick(target, 'opencode');
    expect(pickerSelect(target)).not.toBeNull();
    expect(pickerSelect(target)!.value).toBe('explicit:go-pi');
    expect(button(target, 'Создать').disabled).toBe(true);
    expect(target.textContent).toContain('не подходит');
    expect(mocks.bodies).toEqual([]);

    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(button(target, 'Создать').disabled).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });
  });

  it('preserves an explicit choice across a transient failure and ignores a stale inventory response', async () => {
    const stale = Promise.withResolvers<{ data: GoAccountsView }>();
    mocks.getGoAccounts.mockResolvedValueOnce({ data: twoAccountsView() });
    mocks.getGoAccounts.mockReturnValueOnce(stale.promise);
    mocks.getGoAccounts.mockResolvedValueOnce({ data: twoAccountsView() });

    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    await choose(pickerSelect(target), 'explicit:go-primary');

    const unavailable = new ApiError(
      409,
      'invalid_state',
      'declaration changed',
      'browser',
      'never',
      'c-1',
      { reason: 'go_declaration_changed' }
    );
    mocks.run.mockRejectedValueOnce(unavailable);
    button(target, 'Создать').click();
    await settle();
    // Обновление инвентаря временно не удалось: прежний снимок и выбор остаются пригодны.
    expect(pickerSelect(target)).not.toBeNull();
    expect(pickerSelect(target)!.value).toBe('explicit:go-primary');
    expect(button(target, 'Создать').disabled).toBe(false);

    mocks.run.mockRejectedValueOnce(unavailable);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.getGoAccounts).toHaveBeenCalledTimes(3);
    // Запоздалый пустой ответ первого обновления не стирает более новый снимок.
    stale.resolve({ data: { accounts: [], notice: '', turn_cost: { turn_cost: 5, revision: 1 } } });
    await settle();
    expect(pickerSelect(target)).not.toBeNull();
    expect(pickerSelect(target)!.value).toBe('explicit:go-primary');
    expect([...pickerSelect(target)!.options].map((option) => option.value)).toContain(
      'explicit:go-primary'
    );
    expect(button(target, 'Создать').disabled).toBe(false);
  });

  it('explains history once inside the unobserved workload for a refused paid Auto account', async () => {
    mocks.previewRouting.mockImplementation(async (body: Record<string, unknown>) => {
      const answer = previewBody(body);
      const refused = {
        account: 'go-other',
        outcome: 'refused',
        basis: null,
        effective_price: 'paid',
        refusal: { code: 'score_not_positive', detail: 'RAW_REFUSAL_DETAIL' },
        reason: 'refused: historical_paid=1',
        score: {
          M: 8,
          K: 5,
          active_paid: 0,
          awaiting_reflection_paid: 0,
          historical_paid: 1,
          unobserved: 1,
          score: -2
        }
      };
      answer.data.go.candidates[0]!.accounts.push(refused);
      return answer;
    });
    const target = await open();
    await pick(target, 'auto');
    const row = target.querySelector('[data-go-account="go-other"]');
    expect(row?.textContent).toContain(
      'запас 8, K 5, оценка -2 · вне снимка=1 (из них до 1 — с других подписок)'
    );
    expect(row?.textContent).toContain('Недостаточный запас подписки для следующего хода');
    expect(row?.textContent?.match(/вне снимка=1/g)).toHaveLength(1);
    expect(row?.textContent?.match(/с других подписок/g)).toHaveLength(1);
    expect(row?.textContent).not.toContain('historical_paid');
    expect(row?.textContent).not.toContain('RAW_REFUSAL_DETAIL');
  });

  it('shows the route Go picker after a Go preview, sends go_intent to preview and create, and never invents a separate candidate choice', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    const target = await open();
    await pick(target, 'auto');
    const preview = target.querySelector<HTMLElement>('[data-role="auto-preview"]')!;
    expect(preview.textContent).toContain('go-primary');
    expect(preview.textContent).toContain('запас на ход');
    expect(preview.textContent).toContain('запас 60, K 5, оценка 55');
    expect(preview.textContent).not.toContain('с других подписок');
    expect(preview.textContent).not.toContain('стоимость');
    const picker = pickerSelect(target);
    expect(picker).not.toBeNull();
    expect(mocks.previewRouting).toHaveBeenCalled();
    expect('go_intent' in mocks.previewRouting.mock.calls[0]![0]!).toBe(false);

    await choose(picker, 'explicit:go-primary');
    const lastPreview = mocks.previewRouting.mock.calls.at(-1)![0] as Record<string, unknown>;
    expect(lastPreview.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });

    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      machine_id: M1,
      workdir: '/srv/demo',
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });
    for (const key of ['harness', 'model', 'effort']) {
      expect(key in mocks.bodies[0]!).toBe(false);
    }
  });

  it('keeps an explicit route override visible and sends it when a mixed rule falls back to a non-Go winner', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    mocks.previewRouting.mockImplementation(async (body: Record<string, unknown>) => {
      const intent = body.go_intent as { kind?: string } | undefined;
      if (intent) {
        return {
          data: {
            decision: {
              policy_revision: 3,
              task_type: 'bugfix',
              level: body.level ?? 'medium',
              harness: 'claude_code',
              model: 'opus',
              effort: 'high',
              nudge: false,
              considered: []
            },
            considered: [],
            machine: { stale: false },
            guard: { stale: false, blocked: false, violations: [] },
            go: null
          }
        };
      }
      return previewBody(body);
    });
    const target = await open();
    await pick(target, 'auto');
    expect(pickerSelect(target)).not.toBeNull();
    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({
      go_intent: { kind: 'explicit', account: 'go-primary' }
    });
    const picker = pickerSelect(target);
    expect(picker).not.toBeNull();
    expect(picker!.value).toBe('explicit:go-primary');
    expect([...picker!.options].map((option) => option.value)).toContain('absent');
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });
  });

  it('sends the same route override while a newer preview is still pending', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    const pending = Promise.withResolvers<unknown>();
    mocks.previewRouting.mockImplementation(async (body: Record<string, unknown>) => {
      const intent = body.go_intent as { kind?: string } | undefined;
      if (intent && body.level === 'high') return pending.promise;
      if (intent) {
        return {
          data: {
            decision: {
              policy_revision: 3,
              task_type: 'bugfix',
              level: body.level ?? 'medium',
              harness: 'claude_code',
              model: 'opus',
              effort: 'high',
              nudge: false,
              considered: []
            },
            considered: [],
            machine: { stale: false },
            guard: { stale: false, blocked: false, violations: [] },
            go: null
          }
        };
      }
      return previewBody(body);
    });
    const target = await open();
    await pick(target, 'auto');
    await choose(pickerSelect(target), 'explicit:go-primary');
    await choose(selectOf(target, 'Уровень'), 'high');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({
      level: 'high',
      go_intent: { kind: 'explicit', account: 'go-primary' }
    });
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      route: { task_type: 'bugfix', level: 'high' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });
    pending.resolve({ data: {} });
    await settle();
  });

  it('allows a stored-policy named-only routed winner without forcing an override or claiming legacy', async () => {
    const target = await open();
    await pick(target, 'auto');
    const preview = target.querySelector<HTMLElement>('[data-role="auto-preview"]')!;
    expect(preview.textContent).toContain('go-primary');
    expect(target.textContent).not.toContain('Прежний путь');
    expect(button(target, 'Создать').disabled).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      route: { task_type: 'bugfix', level: 'medium' },
      start: true
    });
    expect('go_intent' in mocks.bodies[0]!).toBe(false);
  });

  it('preserves a named-only explicit model and selection when a refresh drops its declaration', async () => {
    mocks.state.ambientModels = [{ id: 'ambient/other', title: 'Другая', efforts: ['medium', 'high'] }];
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    await choose(pickerSelect(target), 'explicit:go-primary');

    const dropped = structuredClone(twoAccountsView());
    for (const item of dropped.accounts) item.consumers = [];
    mocks.getGoAccounts.mockResolvedValueOnce({ data: dropped });
    mocks.run.mockRejectedValueOnce(
      new ApiError(409, 'invalid_state', 'declaration changed', 'browser', 'never', 'c-2', {
        reason: 'go_declaration_changed'
      })
    );
    button(target, 'Создать').click();
    await settle();
    expect(selectOf(target, 'Модель')!.value).toBe(MODEL);
    expect(pickerSelect(target)).not.toBeNull();
    expect(pickerSelect(target)!.value).toBe('explicit:go-primary');
    expect(button(target, 'Создать').disabled).toBe(true);
    expect(target.textContent).toContain('не подходит');
  });

  it('requires Go when the ambient catalog does not support the exact declared effort', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium'] }];
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    expect(button(target, 'Создать').disabled).toBe(true);
    expect(target.textContent).toContain('Выберите подписку Go');
    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(button(target, 'Создать').disabled).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });
  });

  it('stays on the legacy path without extra requests when the Go gate is off', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    mocks.getGoAccounts.mockClear();
    const target = await open({ goEnabled: false });
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    expect(mocks.getGoAccounts).not.toHaveBeenCalled();
    expect(pickerSelect(target)).toBeNull();
  });

  it('labels the absent routed choice as the rule default and explains the saved candidate choice', async () => {
    const target = await open();
    await pick(target, 'auto');
    const preview = target.querySelector<HTMLElement>('[data-role="auto-preview"]')!;
    expect(preview.textContent).toContain('go-primary');
    expect(button(target, 'Создать').disabled).toBe(false);
    const picker = pickerSelect(target);
    expect(picker, 'named-only saved winner picker').not.toBeNull();
    expect(picker!.value).toBe('absent');
    const absent = [...picker!.options].find((option) => option.value === 'absent');
    expect(absent?.textContent).toBe('По правилу');
    expect(target.textContent).toContain('сохранённый выбор');
    expect(target.textContent).toContain('переопредел');
    expect(target.textContent).not.toContain('Прежний путь');
    expect('go_intent' in (mocks.previewRouting.mock.calls.at(-1)![0] as Record<string, unknown>)).toBe(false);
  });

  it('overrides a named-only saved routed winner with explicit and Auto, and clears to the saved policy', async () => {
    const target = await open();
    await pick(target, 'auto');
    expect(pickerSelect(target)).not.toBeNull();
    expect(pickerSelect(target)!.value).toBe('absent');

    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({
      go_intent: { kind: 'explicit', account: 'go-primary' }
    });
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });

    await choose(pickerSelect(target), 'absent');
    expect(pickerSelect(target)!.value).toBe('absent');
    expect('go_intent' in (mocks.previewRouting.mock.calls.at(-1)![0] as Record<string, unknown>)).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(2);
    expect('go_intent' in mocks.bodies[1]!).toBe(false);

    await choose(pickerSelect(target), 'auto');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({ go_intent: { kind: 'auto' } });
    expect(JSON.stringify(mocks.previewRouting.mock.calls.at(-1)![0].go_intent)).not.toContain('account');
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(3);
    expect(mocks.bodies[2]).toMatchObject({
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'auto' },
      start: true
    });
    expect(JSON.stringify(mocks.bodies[2]!.go_intent)).not.toContain('account');

    await choose(pickerSelect(target), 'absent');
    expect('go_intent' in (mocks.previewRouting.mock.calls.at(-1)![0] as Record<string, unknown>)).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(4);
    expect('go_intent' in mocks.bodies[3]!).toBe(false);
  });

  it('labels the absent routed choice as the rule default with ambient catalog and keeps override and clear bodies', async () => {
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    const target = await open();
    await pick(target, 'auto');
    const preview = target.querySelector<HTMLElement>('[data-role="auto-preview"]')!;
    expect(preview.textContent).toContain('go-primary');
    const picker = pickerSelect(target);
    expect(picker).not.toBeNull();
    expect(picker!.value).toBe('absent');
    expect([...picker!.options].find((option) => option.value === 'absent')?.textContent).toBe('По правилу');
    expect(target.textContent).toContain('сохранённый выбор');
    expect(target.textContent).not.toContain('Прежний путь');
    expect(button(target, 'Создать').disabled).toBe(false);

    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({
      go_intent: { kind: 'explicit', account: 'go-primary' }
    });
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(1);
    expect(mocks.bodies[0]).toMatchObject({
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });

    await choose(pickerSelect(target), 'absent');
    expect('go_intent' in (mocks.previewRouting.mock.calls.at(-1)![0] as Record<string, unknown>)).toBe(false);
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(2);
    expect('go_intent' in mocks.bodies[1]!).toBe(false);

    await choose(pickerSelect(target), 'auto');
    expect(mocks.previewRouting.mock.calls.at(-1)![0]).toMatchObject({ go_intent: { kind: 'auto' } });
    button(target, 'Создать').click();
    await settle();
    expect(mocks.bodies).toHaveLength(3);
    expect(mocks.bodies[2]).toMatchObject({ go_intent: { kind: 'auto' }, start: true });
    expect(JSON.stringify(mocks.bodies[2]!.go_intent)).not.toContain('account');
  });

  it('keeps the direct picker legacy wording for an absent choice', async () => {
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    const picker = pickerSelect(target);
    expect(picker).not.toBeNull();
    expect([...picker!.options].find((option) => option.value === 'absent')?.textContent).toBe('Как раньше');
    expect(target.textContent).toContain('Прежний путь: именованный профиль Go не выбран.');
  });

});

describe('manual native Go profile preview', () => {
  const native = (target: HTMLElement) => selectOf(target, 'Профиль Go');
  const create = (target: HTMLElement) => button(target, 'Создать');
  const row = {
    label: 'go-primary', machine_id: M1, harness: 'opencode', model: MODEL,
    effort: 'high', status: 'measured', revision: 'binding-a'
  };
  function inventory(revision = row.revision) {
    return {
      data: {
        ...twoAccountsView(),
        native_choices: [
          { ...row, revision },
          { ...row, label: 'other-machine', machine_id: M2 },
          { ...row, label: 'other-harness', harness: 'pi' },
          { ...row, label: 'other-effort', effort: 'medium' },
          { ...row, label: 'other-model', model: MODEL_ALT },
          ...['unapproved', 'source_unavailable', 'awaiting_measurement', 'unsupported', 'unknown']
            .map((status) => ({ ...row, label: status, status, revision: undefined }))
        ]
      }
    };
  }
  async function ready(second = false, startAvailable = false) {
    mocks.state.secondMachine = second;
    mocks.state.ambientModels = [{ id: MODEL, title: DEEPSEEK_TITLE, efforts: ['medium', 'high'] }];
    const view = inventory();
    mocks.getGoAccounts.mockResolvedValue({
      data: { ...view.data, ...(startAvailable ? { native_start_available: true } : {}) }
    });
    const target = await open();
    if (second) await choose(selectOf(target, 'Машина'), M1);
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    return target;
  }

  const permission = (target: HTMLElement) => selectOf(target, 'Режим разрешений');

  const freeRow = { ...row, model: MODEL_ALT, status: 'known_free', revision: 'binding-free' };

  async function mixedInventory() {
    const target = await ready(false, true);
    const mixed = {
      data: { ...inventory().data, native_start_available: true, native_choices: [row, freeRow] }
    };
    mocks.getGoAccounts.mockResolvedValueOnce(mixed);
    button(target, 'Обновить профили').click();
    await settle();
    expect([...native(target)!.options].find((item) => item.value === row.revision)?.textContent)
      .toBe(row.label);
    await choose(selectOf(target, 'Модель'), MODEL_ALT);
    await choose(selectOf(target, 'Усилие'), 'high');
    return { target, mixed };
  }

  it('asks the hub for a routed choice and displays the committed winner before opening', async () => {
    const candidates = ['opencode', 'pi'].map((harness) => ({ harness, model: MODEL, effort: 'high' }));
    mocks.policy.mockReturnValueOnce({ task_types: { bugfix: { isolated: false, candidates } } });
    mocks.getGoAccounts.mockResolvedValue({ data: {
      ...inventory().data, native_start_available: true, native_choices: candidates.map((candidate) => ({
        ...row, ...candidate, label: candidate.harness, owner_auto_allowed: true
      }))
    } });
    mocks.run.mockImplementationOnce(async (op) => {
      op.state = 'committed';
      op.result = { conversation_id: 'chosen', started: false, label: 'secondary', harness: 'pi',
        candidate_index: 1, model: MODEL, effort: 'high', reason: 'highest_headroom' };
    });
    const target = await open();
    await pick(target, 'auto');
    expect(native(target)!.value).toBe('');
    await choose(native(target), 'native_auto');
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native_auto']);
    expect(mocks.bodies).toEqual([{
      kind: 'native_auto', machine_id: M1, model: MODEL, task_type: 'bugfix', level: 'medium',
      workdir: '/srv/demo', permission_mode: 'bypass'
    }]);
    expect(target.textContent).toContain('secondary');
    expect(target.textContent).toContain('запас');
    button(target, 'Открыть чат').click();
    await settle();
    expect(mocks.goto).toHaveBeenCalledWith('/c/chosen');
  });

  it('keeps native Auto opt-in and fixed to the selected harness', async () => {
    const target = await ready(false, true);
    mocks.getGoAccounts.mockResolvedValueOnce({ data: {
      ...inventory().data, native_start_available: true, native_choices: [{ ...row, owner_auto_allowed: true }]
    } });
    button(target, 'Обновить профили').click();
    await settle();
    expect(native(target)!.value).toBe('');
    expect([...native(target)!.options].map((o) => o.value)).toContain('native_auto');
    await choose(native(target), 'native_auto');
    expect(target.textContent).toContain('Только OpenCode');
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native_auto']);
    expect(mocks.bodies).toEqual([{
      kind: 'native_auto', machine_id: M1, harness: row.harness, model: MODEL, effort: 'high',
      workdir: '/srv/demo', permission_mode: 'bypass'
    }]);
  });

  it('offers the known free model in a mixed profile and submits only the explicit native choice', async () => {
    const { target } = await mixedInventory();
    const option = [...native(target)!.options].find((item) => item.value === freeRow.revision);
    expect(option?.disabled).toBe(false);
    expect(option?.textContent).toContain('Бесплатная модель');
    expect(create(target).disabled).toBe(true);
    await choose(native(target), freeRow.revision);
    expect(create(target).disabled).toBe(false);
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    expect(mocks.bodies).toEqual([{
      machine_id: M1, harness: row.harness, model: MODEL_ALT, effort: 'high',
      label: row.label, revision: freeRow.revision, workdir: '/srv/demo', permission_mode: 'bypass'
    }]);
  });

  it('requires an explicit new choice after the free status disappears or changes price', async () => {
    const { target, mixed } = await mixedInventory();
    await choose(native(target), freeRow.revision);
    expect(create(target).disabled).toBe(false);
    for (const replacement of [
      { ...freeRow, status: undefined },
      { ...freeRow, status: 'measured', revision: 'binding-paid' }
    ]) {
      mocks.getGoAccounts.mockResolvedValueOnce({
        data: { ...mixed.data, native_choices: [row, replacement] }
      });
      button(target, 'Обновить профили').click();
      await settle();
      expect(native(target)?.value).toBe('');
      expect(target.textContent).toContain('Выбор профиля устарел');
      expect(create(target).disabled).toBe(true);
      create(target).click();
      expect(mocks.bodies).toEqual([]);
    }
    await choose(native(target), 'binding-paid');
    expect(create(target).disabled).toBe(false);
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    expect(mocks.bodies[0]?.revision).toBe('binding-paid');
  });

  async function withPermission() {
    const target = await ready(false, true);
    await choose(native(target), row.revision);
    expect(permission(target)?.value).toBe('bypass');
    await choose(permission(target), 'owner');
    expect(create(target).disabled).toBe(false);
    return target;
  }

  it('blocks a withdrawn native permission before and after rendering until the sole replacement is chosen', async () => {
    const target = await withPermission();
    const enabled = create(target);
    updatePermissions(['bypass']);
    enabled.click();
    await settle();
    expect(mocks.kinds).toEqual([]);
    expect(native(target)?.value).toBe(row.revision);
    create(target).click();
    await settle();
    expect(mocks.bodies).toEqual([]);
    expect(create(target).disabled).toBe(true);
    expect(permission(target)?.value).toBe('');
    expect(target.textContent).toContain('Выберите режим разрешений заново');

    await choose(permission(target), 'bypass');
    expect(create(target).disabled).toBe(false);
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    expect(mocks.bodies).toEqual([{
      machine_id: M1, harness: row.harness, model: MODEL, effort: row.effort,
      label: row.label, revision: row.revision, workdir: '/srv/demo', permission_mode: 'bypass'
    }]);
  });

  it.each([
    { kind: 'missing', modes: undefined },
    { kind: 'empty', modes: [] },
    { kind: 'blank', modes: [''] }
  ])('requires reselection after a $kind native permission list even when the original mode returns', async ({ modes }) => {
    const target = await withPermission();
    updatePermissions(modes);
    await settle();
    expect(create(target).disabled).toBe(true);
    expect(target.textContent).toContain('Нет доступных режимов разрешений');
    updatePermissions(['bypass', 'owner']);
    await settle();
    expect(native(target)?.value).toBe(row.revision);
    expect(create(target).disabled).toBe(true);
    expect(permission(target)?.value).toBe('');
    expect(mocks.kinds).toEqual([]);
    await choose(permission(target), 'owner');
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    expect(mocks.bodies[0]?.permission_mode).toBe('owner');
  });

  it('keeps a still available native permission across a catalog replacement', async () => {
    const target = await withPermission();
    updatePermissions(['bypass', 'owner']);
    await settle();
    expect(permission(target)?.value).toBe('owner');
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    expect(mocks.bodies[0]?.permission_mode).toBe('owner');
  });

  it.each(['absent', 'explicit:go-primary'])('retains the ordinary permission default with subscription %s', async (choice) => {
    const target = await ready(false, true);
    await choose(pickerSelect(target), choice);
    await choose(permission(target), 'owner');
    updatePermissions(['bypass']);
    await settle();
    expect(permission(target)?.value).toBe('bypass');
    create(target).click();
    await settle();
    expect(mocks.kinds).toEqual(['create_conversation']);
    expect(mocks.bodies[0]?.permission_mode).toBe('bypass');
    expect(mocks.bodies[0]?.go_intent).toEqual(choice === 'absent'
      ? undefined : { kind: 'explicit', account: row.label });
  });

  it('pins the exact native choice through a double tap and a late replacement', async () => {
    const target = await ready(false, true);
    await choose(native(target), row.revision);
    const response = Promise.withResolvers<void>();
    mocks.run.mockImplementationOnce(async (op: { state: string; result?: unknown }) => {
      await response.promise;
      op.state = 'committed';
      op.result = { conversation_id: 'native-chat' };
    });
    const createButton = create(target);
    expect(createButton.disabled).toBe(false);
    createButton.click();
    createButton.click();
    await settle();
    expect(mocks.kinds).toEqual(['create_go_native']);
    const request = {
      machine_id: M1, harness: 'opencode', model: MODEL, effort: 'high',
      label: row.label, revision: row.revision, workdir: '/srv/demo', permission_mode: 'bypass'
    };
    expect(mocks.bodies).toEqual([request]);
    const replacement = inventory('binding-b');
    mocks.getGoAccounts.mockResolvedValueOnce({ data: { ...replacement.data, native_start_available: true } });
    button(target, 'Обновить профили').click();
    await settle();
    expect(mocks.bodies).toEqual([request]);
    response.resolve();
    await settle();
    expect(mocks.goto).toHaveBeenLastCalledWith('/c/native-chat');
  });

  it('requires clean instructions and no automatic continuation for native Start', async () => {
    const target = await ready(false, true);
    await choose(native(target), row.revision);
    await choose(selectOf(target, 'Инструкции'), 'owner');
    expect(create(target).disabled).toBe(true);
    expect(target.textContent).toContain('Выберите чистые инструкции');
    await choose(selectOf(target, 'Инструкции'), 'clean');
    expect(create(target).disabled).toBe(false);
    target.querySelector<HTMLButtonElement>('[role="switch"]')!.click();
    await settle();
    expect(create(target).disabled).toBe(true);
    expect(target.textContent).toContain('Отключите кранч');
    expect(mocks.bodies).toEqual([]);
  });

  it('only previews exact measured pairs, keeps reasons visible and never creates managed intent from the same label', async () => {
    const target = await ready();
    const select = native(target);
    expect(select).not.toBeNull();
    expect(select!.value).toBe('');
    expect([...select!.options].filter((o) => !o.disabled).map((o) => o.value)).toEqual(['', row.revision]);
    expect(select!.options).toHaveLength(7);
    expect(target.textContent).toContain('Нет подтверждения владельца');
    expect(target.textContent).toContain('Источник лимитов недоступен');
    expect(target.textContent).toContain('Нужен свежий замер');
    expect(target.textContent).toContain('Воркер не поддерживает');
    expect(target.textContent).toContain('Нет данных');
    expect(create(target).disabled).toBe(false);
    await choose(native(target), row.revision);
    expect(native(target)!.value).toBe(row.revision);
    expect(target.textContent).toContain('Запуск с профилем пока недоступен');
    expect(create(target).disabled).toBe(true);
    create(target).click();
    await settle();
    expect(mocks.bodies).toEqual([]);
    button(target, 'Сбросить выбор профиля').click();
    await settle();
    await choose(pickerSelect(target), 'explicit:go-primary');
    expect(native(target)!.disabled).toBe(true);
    create(target).click();
    await settle();
    expect(mocks.bodies[0]?.go_intent).toEqual({ kind: 'explicit', account: row.label });
    expect(JSON.stringify(mocks.bodies)).not.toContain(row.revision);
  });

  it.each(['machine', 'harness', 'model', 'effort'])('requires a new choice after a change of %s, even on return', async (part) => {
    const target = await ready(part === 'machine');
    await choose(native(target), row.revision);
    if (part === 'harness') {
      await pick(target, 'pi');
      await pick(target, 'opencode');
    } else {
      const [label, other, original] = part === 'machine' ? ['Машина', M2, M1]
        : part === 'model' ? ['Модель', MODEL_ALT, MODEL] : ['Усилие', 'medium', 'high'];
      await choose(selectOf(target, label!), other!);
      await choose(selectOf(target, label!), original!);
    }
    expect(target.textContent).toContain('Выбор профиля устарел');
    expect(native(target)?.value ?? '').toBe('');
    expect(create(target).disabled).toBe(true);
    expect(mocks.bodies).toEqual([]);
  });

  it('does not restore a choice from a late refresh after binding replacement', async () => {
    const target = await ready();
    await choose(native(target), row.revision);
    const earlier = Promise.withResolvers<unknown>();
    mocks.getGoAccounts.mockReturnValueOnce(earlier.promise).mockResolvedValueOnce(inventory('binding-b'));
    button(target, 'Обновить профили').click();
    await settle();
    button(target, 'Обновить профили').click();
    await settle();
    earlier.resolve(inventory());
    await settle();
    expect(native(target)!.value).toBe('');
    expect([...native(target)!.options].map((o) => o.value)).toContain('binding-b');
    expect(target.textContent).toContain('Выбор профиля устарел');
    expect(create(target).disabled).toBe(true);
    expect(mocks.bodies).toEqual([]);
  });

  it('never submits a native-only model as ambient and fails closed on an old response', async () => {
    mocks.getGoAccounts.mockResolvedValueOnce({ data: {
      ...twoAccountsView(), accounts: [], native_choices: [row]
    } });
    const target = await open();
    await pick(target, 'opencode');
    expect([...selectOf(target, 'Модель')!.options].map((o) => o.value)).toContain(MODEL);
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    expect(create(target).disabled).toBe(true);
    await choose(native(target), row.revision);
    button(target, 'Обновить профили').click();
    await settle();
    expect(native(target)).toBeNull();
    expect(target.textContent).toContain('Выбор профиля устарел');
    expect(create(target).disabled).toBe(true);
    expect(mocks.bodies).toEqual([]);
  });

  it('invalidates a selected profile when the latest refresh fails and requires explicit reselection', async () => {
    const target = await ready();
    await choose(native(target), row.revision);
    mocks.getGoAccounts.mockRejectedValueOnce(new Error('offline'));
    button(target, 'Обновить профили').click();
    await settle();
    expect(native(target)!.disabled).toBe(true);
    expect(target.textContent).toContain('Не удалось обновить профили');
    button(target, 'Обновить профили').click();
    await settle();
    expect(native(target)!.value).toBe('');
    expect(target.textContent).toContain('Выбор профиля устарел');
    expect(create(target).disabled).toBe(true);
    await choose(native(target), row.revision);
    expect(native(target)!.value).toBe(row.revision);
    expect(target.textContent).not.toContain('Выбор профиля устарел');
    await pick(target, 'auto');
    expect(native(target)).toBeNull();
    expect(create(target).disabled).toBe(true);
    expect(mocks.bodies).toEqual([]);
  });

  it('keeps the native preview hidden for old responses and Auto', async () => {
    const target = await open();
    await pick(target, 'opencode');
    await choose(selectOf(target, 'Модель'), MODEL);
    await choose(selectOf(target, 'Усилие'), 'high');
    expect(native(target)).toBeNull();
    expect(target.textContent).not.toContain('Обновить профили');
    await pick(target, 'auto');
    expect(native(target)).toBeNull();
  });
});
