import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';

const release = vi.hoisted(() => ({ enabled: true }));
vi.mock('#lib/go/release.js', () => ({ goControlsEnabled: () => release.enabled }));
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => ({ list: { routingRevision: null } }),
}));

import RoutingScreen from '#lib/screens/settings/RoutingScreen.svelte';
import { MODEL, PRIVATE_BINDING, PRIVATE_PROFILE, accountsView, goTrace } from './fixtures.js';

type Call = { method: string; path: string; body: Record<string, unknown> | null };
let calls: Call[] = [];
let putBodies: Record<string, unknown>[] = [];
let policyData: unknown;
let accountsData: ReturnType<typeof accountsView>;
let machinesData: unknown[] = [];

function jsonResponse(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'Content-Type': 'application/json', 'X-Server-Time-Ms': String(Date.now()) },
  });
}

function policy() {
  return {
    task_types: {
      bugfix: {
        title: 'Исправление',
        isolated: false,
        candidates: [
          {
            harness: 'opencode',
            model: MODEL,
            effort: 'high',
            nudge: false,
            exclude_workdirs: [],
            go_intent: { kind: 'explicit', account: 'go-a' },
          },
          {
            harness: 'pi',
            model: MODEL,
            effort: 'high',
            nudge: false,
            exclude_workdirs: [],
            go_intent: { kind: 'auto' },
          },
          {
            harness: 'pi',
            model: MODEL,
            effort: 'high',
            nudge: false,
            exclude_workdirs: [],
            go_intent: { kind: 'explicit', account: 'go-missing' },
          },
        ],
      },
    },
    providers: {},
    max_parallel: {},
    unlimited_models: [],
    unknown_limits: 'allow',
  };
}

let component: ReturnType<typeof mount> | undefined;

beforeEach(() => {
  release.enabled = true;
  calls = [];
  putBodies = [];
  policyData = policy();
  accountsData = accountsView('only-a');
  machinesData = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const method = (init?.method ?? 'GET').toUpperCase();
      const path = new URL(String(input), 'http://localhost').pathname;
      const raw = typeof init?.body === 'string' ? init.body : null;
      const body = raw ? (JSON.parse(raw) as Record<string, unknown>) : null;
      calls.push({ method, path, body });
      if (method === 'GET' && path === '/api/v1/routing-policy') {
        return jsonResponse({ policy: policyData, revision: 1, builtin: { task_types: {} } });
      }
      if (method === 'GET' && path === '/api/v1/spawn-whitelist') {
        return jsonResponse({ entries: [{ harness: 'opencode', model: MODEL }, { harness: 'pi', model: MODEL }], is_default: false, revision: 1 });
      }
      if (method === 'GET' && path === '/api/v1/machines') {
        return jsonResponse(machinesData);
      }
      if (method === 'GET' && path === '/api/v1/go-accounts') {
        return jsonResponse(accountsData);
      }
      if (method === 'PUT' && path === '/api/v1/routing-policy') {
        putBodies.push(body ?? {});
        return jsonResponse({ policy: body?.policy ?? null, revision: 2, builtin: { task_types: {} } });
      }
      if (method === 'POST' && path === '/api/v1/routing-policy/preview') {
        return jsonResponse({
          decision: goTrace().decision,
          machine: { free_disk_gb: 72, load_per_core: 0.6, mem_available_gb: 41, observed_at: '2026-12-17T10:00:00Z', stale: false },
          guard: { stale: false, blocked: false, detail: null, violations: [] },
          considered: [],
          go: goTrace(),
        });
      }
      return jsonResponse(
        {
          error: {
            code: 'not_found',
            message: 'Не найдено',
            scope: 'browser',
            retry: 'never',
            correlation_id: '00000000-0000-4000-8000-0000000000c3',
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

async function openScreen() {
  const target = document.createElement('div');
  document.body.appendChild(target);
  component = mount(RoutingScreen, { target, props: { embedded: false, active: true } });
  flushSync();
  await settle();
  return target;
}

function candidate(target: ParentNode, pair: string, index = 0): HTMLElement {
  const rows = [...target.querySelectorAll<HTMLElement>(`[data-candidate][data-pair="${pair}"]`)];
  const found = rows[index];
  if (!found) throw new Error(`candidate ${pair}#${index} missing`);
  return found;
}

function values(select: HTMLSelectElement): string[] {
  return [...select.options].map((option) => option.value);
}

function saveButton(root: ParentNode): HTMLButtonElement {
  const found = [...root.querySelectorAll<HTMLButtonElement>('button')].find(
    (item) => item.textContent?.trim() === 'Сохранить',
  );
  if (!found) throw new Error('save button missing');
  return found;
}


const NEW_MODEL = 'opencode-go/new-declared';

function declaredAccounts(model = NEW_MODEL) {
  const view = accountsView('two');
  for (const account of view.accounts) {
    for (const consumer of account.consumers) {
      if (consumer.harness !== 'pi' && consumer.harness !== 'opencode') continue;
      consumer.models = [{ model, efforts: ['high'], default_effort: 'high' }];
    }
  }
  return view;
}

function choose(select: HTMLSelectElement, value: string): void {
  select.value = value;
  select.dispatchEvent(new Event('change', { bubbles: true }));
  flushSync();
}

function selectByLabel(root: ParentNode, labelText: string): HTMLSelectElement {
  const label = [...root.querySelectorAll<HTMLLabelElement>('label')].find(
    (item) => item.textContent?.trim() === labelText,
  );
  if (!label?.htmlFor) throw new Error(`no label ${labelText}`);
  const control = root.querySelector<HTMLSelectElement>(`#${CSS.escape(label.htmlFor)}`);
  if (!control) throw new Error(`no select for ${labelText}`);
  return control;
}

function openDetails(root: ParentNode): void {
  const details = root.querySelector<HTMLDetailsElement>('details.more');
  if (details) details.open = true;
}

describe('RoutingScreen candidate Go choices', () => {
  it('offers independent same-model A/B choices from declarations without ambient catalog and no reordering', async () => {
    const target = await openScreen();
    await vi.waitFor(
      () => {
        expect(target.querySelectorAll('[data-candidate]').length).toBe(3);
        expect(target.querySelector('[data-go-picker] select')).not.toBeNull();
      },
      { timeout: 800 },
    );
    const opencode = candidate(target, `opencode/${MODEL}`, 0);
    const piAuto = candidate(target, `pi/${MODEL}`, 0);
    const piStale = candidate(target, `pi/${MODEL}`, 1);
    expect([...target.querySelectorAll<HTMLElement>('[data-candidate]')].map((row) => row.dataset.pair)).toEqual([
      `opencode/${MODEL}`,
      `pi/${MODEL}`,
      `pi/${MODEL}`,
    ]);

    const opencodeSelect = opencode.querySelector<HTMLSelectElement>('[data-go-picker] select')!;
    expect(opencodeSelect).not.toBeNull();
    expect(values(opencodeSelect)).toEqual(['absent', 'explicit:go-a', 'auto']);
    expect(opencodeSelect.value).toBe('explicit:go-a');

    const piAutoSelect = piAuto.querySelector<HTMLSelectElement>('[data-go-picker] select')!;
    expect(values(piAutoSelect)).toEqual(['absent', 'explicit:go-a', 'auto']);
    expect(piAutoSelect.value).toBe('auto');

    const piStaleSelect = piStale.querySelector<HTMLSelectElement>('[data-go-picker] select')!;
    expect(values(piStaleSelect)).toContain('explicit:go-missing');
    expect(piStaleSelect.value).toBe('explicit:go-missing');
    expect(piStale.textContent).toContain('не заменён');
    expect(piStale.textContent).not.toContain(PRIVATE_PROFILE);
    expect(piStale.textContent).not.toContain(PRIVATE_BINDING);
  });

  it('saves explicit, auto and stale explicit choices in the original order without account:null', async () => {
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('[data-go-picker] select')).not.toBeNull(), { timeout: 800 });
    const title = target.querySelector<HTMLInputElement>('[aria-label="Название типа bugfix"]')!;
    title.value = 'Исправление задач';
    title.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(putBodies).toHaveLength(1), { timeout: 800 });
    const saved = (putBodies[0]!.policy as { task_types: Record<string, { candidates: Array<Record<string, unknown>> }> }).task_types.bugfix!;
    expect(saved.candidates.map((item) => [item.harness, item.model])).toEqual([
      ['opencode', MODEL],
      ['pi', MODEL],
      ['pi', MODEL],
    ]);
    expect(saved.candidates[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-a' });
    expect(saved.candidates[1]!.go_intent).toEqual({ kind: 'auto' });
    expect(JSON.stringify(saved.candidates[1]!.go_intent)).not.toContain('account');
    expect(saved.candidates[2]!.go_intent).toEqual({ kind: 'explicit', account: 'go-missing' });
  });

  it('renders the public Go trace in the preview check and decision account', async () => {
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('input[placeholder]')).not.toBeNull(), { timeout: 800 });
    const check = [...target.querySelectorAll<HTMLButtonElement>('button')].find(
      (item) => item.textContent?.trim() === 'Проверить',
    );
    expect(check).toBeDefined();
    check!.click();
    flushSync();
    const trace = await vi.waitFor(
      () => {
        const found = target.querySelector<HTMLElement>('[data-role="go-trace"]');
        expect(found, 'preview go trace').not.toBeNull();
        return found!;
      },
      { timeout: 800 },
    );
    expect(trace.textContent).toContain('go-b');
    expect(target.textContent).toContain('Подписка Go');
    expect(trace.textContent).toContain('M=6');
    expect(trace.textContent).toContain('K=5');
    expect(trace.textContent).not.toContain(PRIVATE_PROFILE);
    expect(trace.textContent).not.toContain('RAW_REFUSAL_DETAIL');
  });


  it('selects and saves a newly declared-only model from the add picker on its real harness', async () => {
    policyData = {
      task_types: {
        bugfix: {
          title: 'Исправление',
          isolated: false,
          candidates: [{ harness: 'codex', model: 'default', nudge: false, exclude_workdirs: [] }],
        },
      },
      providers: {},
      max_parallel: {},
      unlimited_models: [],
      unknown_limits: 'allow',
    };
    accountsData = declaredAccounts();
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('.add')).not.toBeNull(), { timeout: 800 });
    const add = target.querySelector<HTMLElement>('.add')!;
    const harness = selectByLabel(add, 'Агент');
    expect(values(harness)).toContain('pi');
    choose(harness, 'pi');
    const model = selectByLabel(add, 'Модель');
    expect(values(model)).toContain(NEW_MODEL);
    choose(model, NEW_MODEL);
    const addButton = [...add.querySelectorAll<HTMLButtonElement>('button')].find(
      (item) => item.textContent?.trim() === 'Добавить кандидата',
    )!;
    addButton.click();
    flushSync();
    await settle();
    const added = candidate(target, `pi/${NEW_MODEL}`, 0);
    const go = selectByLabel(added, 'Подписка Go');
    expect(values(go)).toEqual(['absent', 'explicit:go-a', 'explicit:go-b', 'auto']);
    choose(go, 'explicit:go-a');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(putBodies).toHaveLength(1), { timeout: 800 });
    const saved = (putBodies[0]!.policy as { task_types: Record<string, { candidates: Array<Record<string, unknown>> }> }).task_types.bugfix!;
    expect(saved.candidates).toHaveLength(2);
    expect(saved.candidates[1]).toMatchObject({
      harness: 'pi',
      model: NEW_MODEL,
      go_intent: { kind: 'explicit', account: 'go-a' },
    });
  });

  it('selects and saves a newly declared-only model in edit without ambient catalog', async () => {
    policyData = {
      task_types: {
        bugfix: {
          title: 'Исправление',
          isolated: false,
          candidates: [{ harness: 'codex', model: 'default', nudge: false, exclude_workdirs: [] }],
        },
      },
      providers: {},
      max_parallel: {},
      unlimited_models: [],
      unknown_limits: 'allow',
    };
    accountsData = declaredAccounts();
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('[data-candidate]')).not.toBeNull(), { timeout: 800 });
    const row = candidate(target, 'codex/default', 0);
    openDetails(row);
    choose(selectByLabel(row, 'Агент'), 'pi');
    await settle();
    const model = selectByLabel(row, 'Модель');
    expect(values(model)).toContain(NEW_MODEL);
    choose(model, NEW_MODEL);
    await settle();
    choose(selectByLabel(row, 'Подписка Go'), 'explicit:go-a');
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(putBodies).toHaveLength(1), { timeout: 800 });
    const saved = (putBodies[0]!.policy as { task_types: Record<string, { candidates: Array<Record<string, unknown>> }> }).task_types.bugfix!;
    expect(saved.candidates).toHaveLength(1);
    expect(saved.candidates[0]).toMatchObject({
      harness: 'pi',
      model: NEW_MODEL,
      go_intent: { kind: 'explicit', account: 'go-a' },
    });
  });

  it('preserves Go choice across unrelated model or harness changes, blocks save and clears only explicitly', async () => {
    machinesData = [{ harnesses: [{ id: 'claude_code', title: 'Claude Code', models: [{ id: 'claude-opus', title: 'Claude Opus' }] }] }];
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('[data-candidate]')).not.toBeNull(), { timeout: 800 });
    const row = candidate(target, `opencode/${MODEL}`, 0);
    openDetails(row);
    choose(selectByLabel(row, 'Модель'), 'default');
    await settle();
    const blocked = row.querySelector<HTMLElement>('[data-role="go-choice-incompatible"]');
    expect(blocked, 'incompatible model warning').not.toBeNull();
    expect(blocked!.textContent).toContain('Очистить выбор подписки Go');
    expect(saveButton(target).disabled).toBe(true);

    choose(selectByLabel(row, 'Модель'), MODEL);
    await settle();
    expect(row.querySelector('[data-role="go-choice-incompatible"]')).toBeNull();
    expect(selectByLabel(row, 'Подписка Go').value).toBe('explicit:go-a');

    choose(selectByLabel(row, 'Агент'), 'claude_code');
    await settle();
    expect(row.querySelector('[data-role="go-choice-incompatible"]')).not.toBeNull();
    choose(selectByLabel(row, 'Агент'), 'opencode');
    await settle();
    expect(selectByLabel(row, 'Подписка Go').value).toBe('explicit:go-a');

    choose(selectByLabel(row, 'Модель'), 'default');
    await settle();
    const clear = [...row.querySelectorAll<HTMLButtonElement>('button')].find(
      (item) => item.textContent?.trim() === 'Очистить выбор подписки Go',
    );
    expect(clear).toBeDefined();
    clear!.click();
    flushSync();
    expect(row.querySelector('[data-role="go-choice-incompatible"]')).toBeNull();
    expect(saveButton(target).disabled).toBe(false);
    saveButton(target).click();
    flushSync();
    await vi.waitFor(() => expect(putBodies).toHaveLength(1), { timeout: 800 });
    const saved = (putBodies[0]!.policy as { task_types: Record<string, { candidates: Array<Record<string, unknown>> }> }).task_types.bugfix!;
    expect(saved.candidates[0]).toMatchObject({ harness: 'opencode', model: 'default' });
    expect(Object.prototype.hasOwnProperty.call(saved.candidates[0]!, 'go_intent')).toBe(false);
  });

  it('stays old-path when the release gate is off and makes no Go accounts request', async () => {
    release.enabled = false;
    const target = await openScreen();
    await vi.waitFor(() => expect(target.querySelector('[aria-label="Название типа bugfix"]')).not.toBeNull(), { timeout: 800 });
    expect(calls.some((call) => call.path === '/api/v1/go-accounts')).toBe(false);
    expect(target.querySelector('[data-go-picker]')).toBeNull();
    titleChangeAndSave(target);
    await vi.waitFor(() => expect(putBodies).toHaveLength(1), { timeout: 800 });
    const saved = putBodies[0]!.policy as { task_types: Record<string, { candidates: Array<Record<string, unknown>> }> };
    expect(Object.prototype.hasOwnProperty.call(saved.task_types.bugfix!.candidates[0]!, 'go_intent')).toBe(true);
    expect(title(target)).toBe('Без Go');
  });
});

function title(target: ParentNode): string {
  const input = target.querySelector<HTMLInputElement>('[aria-label="Название типа bugfix"]')!;
  return input.value;
}

function titleChangeAndSave(target: ParentNode): void {
  const input = target.querySelector<HTMLInputElement>('[aria-label="Название типа bugfix"]')!;
  input.value = 'Без Go';
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
  saveButton(target).click();
  flushSync();
}
