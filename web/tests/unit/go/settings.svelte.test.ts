import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import { ApiError, NetworkError } from '#lib/api/http.js';
import GoAccountsSettings from '#lib/go/GoAccountsSettings.svelte';
import type { GoAccountsView } from '#lib/go/types.js';
import {
  CONVERSATION,
  M1,
  M2,
  MODEL,
  SCHEDULE,
  makeAccount,
  trialAccount,
  makeBlocker,
  makeConsumer,
  makePreview,
  makeView,
} from './fixtures.js';

const api = vi.hoisted(() => ({
  getGoAccounts: vi.fn(),
  putGoPermissions: vi.fn(),
  putGoNativePair: vi.fn(),
  putGoLegacyDecision: vi.fn(),
  putGoSelectionSettings: vi.fn(),
  previewGoConversion: vi.fn(),
  confirmGoConversion: vi.fn(),
  goAccountsUnavailable: vi.fn((error: unknown) => {
    const status = (error as { status?: unknown } | null)?.status;
    return status === 404 || status === 405;
  }),
}));

vi.mock('#lib/go/api.js', () => api);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

const NOW = new Date();

function settingsView(): GoAccountsView {
  const start = new Date(NOW.getTime() - 180_000).toISOString();
  const fetched = new Date(NOW.getTime() - 120_000).toISOString();
  const received = new Date(NOW.getTime() - 90_000).toISOString();
  const failed = new Date(NOW.getTime() - 60_000).toISOString();
  return makeView([
    makeAccount('go-primary', {
      permissions: { auto_enabled: false, delegates_allowed: false, revision: 3 },
      lifecycle: {
        mode: 'named',
        origin: 'fresh',
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: '2026-12-17T09:00:00.000Z',
        updated_at: '2026-12-17T09:00:00.000Z',
      },
      poll: {
        started_at: start,
        fetched_at: fetched,
        received_at: received,
        age_seconds: 180,
        last_failure_at: null,
        last_failure: null,
        retry_after_seconds: null,
        in_flight: false,
        last_good_retained: false,
      },
    }),
    makeAccount('owner', {
      status: 'conflicted',
      evidence: 'trial',
      permissions: { auto_enabled: false, delegates_allowed: false, revision: 2 },
      lifecycle: {
        mode: 'legacy',
        origin: 'legacy',
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: null,
        updated_at: '2026-12-17T09:00:00.000Z',
      },
      consumers: [],
      legacy_scopes: [
        { machine_id: M1, machine_name: 'workstation', harness: 'opencode' },
        { machine_id: M1, machine_name: 'workstation', harness: 'pi' },
      ],
      blockers: [makeBlocker('pair_not_named', 'RAW_SERVER_BLOCKER')],
      poll: {
        started_at: start,
        fetched_at: fetched,
        received_at: received,
        age_seconds: 180,
        last_failure_at: failed,
        last_failure: 'unauthorized',
        retry_after_seconds: 600,
        in_flight: false,
        last_good_retained: true,
      },
    }),
    makeAccount('go-new', {
      status: 'ready',
      evidence: 'none',
      permissions: { auto_enabled: false, delegates_allowed: false, revision: 1 },
      lifecycle: {
        mode: 'legacy',
        origin: null,
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: null,
        updated_at: null,
      },
      legacy_scopes: [],
      consumers: [makeConsumer({ harness: 'opencode' })],
      sources: [
        {
          machine_id: M1,
          machine_name: 'workstation',
          profile_id: '00000000-0000-4000-8000-000000000202',
          binding_revision: '00000000-0000-4000-8000-000000000302',
          source_state: 'ready',
          account_revision: 1,
        },
        {
          machine_id: M2,
          machine_name: 'machine-b',
          profile_id: '00000000-0000-4000-8000-000000000203',
          binding_revision: '00000000-0000-4000-8000-000000000303',
          source_state: 'ready',
          account_revision: 1,
        },
      ],
    }),
    makeAccount('go-missing', {
      status: 'missing',
      evidence: 'none',
      lifecycle: {
        mode: 'named',
        origin: 'fresh',
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: '2026-12-17T09:00:00.000Z',
        updated_at: '2026-12-17T09:00:00.000Z',
      },
      consumers: [],
      blockers: [makeBlocker('source_missing', 'RAW_SOURCE'), makeBlocker('catalog_missing', 'RAW_CAT')],
      poll: {
        started_at: null,
        fetched_at: null,
        received_at: null,
        age_seconds: null,
        last_failure_at: failed,
        last_failure: 'unavailable',
        retry_after_seconds: null,
        in_flight: false,
        last_good_retained: false,
      },
    }),
  ]);
}

function convertedView(): GoAccountsView {
  const view = settingsView();
  const owner = view.accounts.find((account) => account.account === 'owner')!;
  owner.status = 'ready';
  owner.evidence = 'published';
  owner.blockers = [];
  owner.legacy_scopes = [];
  owner.lifecycle = {
    mode: 'named',
    origin: 'conversion',
    polling_machine_id: M1,
    polling_machine_name: 'workstation',
    converted_at: '2026-12-17T10:00:00.000Z',
    updated_at: '2026-12-17T10:00:00.000Z',
  };
  return view;
}

let instance: ReturnType<typeof mount> | undefined;

async function settle(): Promise<void> {
  for (let i = 0; i < 8; i += 1) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

async function mountSettings(): Promise<HTMLElement> {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(GoAccountsSettings, {
    target,
    props: {
      enabled: true,
      machines: [
        { id: M1, name: 'workstation' },
        { id: M2, name: 'machine-b' },
      ],
    },
  });
  flushSync();
  await vi.waitFor(() => expect(document.querySelector('[data-go-account="go-primary"]')).not.toBeNull());
  return target;
}

function card(target: HTMLElement, account: string): HTMLElement {
  return target.querySelector<HTMLElement>(`[data-go-account="${account}"]`)!;
}

function button(root: ParentNode, text: string): HTMLButtonElement | undefined {
  return [...root.querySelectorAll<HTMLButtonElement>('button')].find(
    (item) => item.textContent?.trim() === text,
  );
}

function switchInput(root: ParentNode, label: string): HTMLInputElement {
  return root.querySelector<HTMLInputElement>(`input[role="switch"][aria-label="${label}"]`)!;
}

beforeEach(() => {
  api.getGoAccounts.mockReset();
  api.putGoPermissions.mockReset();
  api.putGoNativePair.mockReset();
  api.putGoLegacyDecision.mockReset();
  api.putGoSelectionSettings.mockReset();
  api.previewGoConversion.mockReset();
  api.confirmGoConversion.mockReset();
  api.getGoAccounts.mockResolvedValue({ data: settingsView() });
  api.putGoPermissions.mockImplementation(
    async (_account: string, body: { auto_enabled: boolean; delegates_allowed: boolean; base_revision: number }) => ({
      data: {
        auto_enabled: body.auto_enabled,
        delegates_allowed: body.delegates_allowed,
        revision: body.base_revision + 1,
      },
    }),
  );
  api.putGoSelectionSettings.mockImplementation(
    async (body: { turn_cost: number; base_revision: number }) => ({
      data: { turn_cost: body.turn_cost, revision: body.base_revision + 1 },
    }),
  );
  api.previewGoConversion.mockResolvedValue({ data: makePreview('owner', 'conversion') });
  api.confirmGoConversion.mockResolvedValue({ data: convertedView() });
});

afterEach(async () => {
  if (instance) await unmount(instance);
  instance = undefined;
  document.body.textContent = '';
  vi.clearAllMocks();
});

describe('GoAccountsSettings owner management', () => {
  it('separates irreversible shutdown from the current machine checklist and never carries consent forward', async () => {
    const view = (challenge: string | null) => ({
      data: {
        ...settingsView(),
        legacy_polling: {
          admission_closed: !!challenge,
          admission_machines: ['workstation', 'machine-b'],
          machines: [{
            machine_id: M1, name: 'workstation', accounts: ['owner'], unknown_addresses: true,
            status: challenge ? 'check_processes' : 'available', closed: !!challenge,
            preview: challenge ? null : 'scope', challenge, expires_at: '2026-12-17T10:00:00Z',
          }],
        },
      },
    });
    api.getGoAccounts.mockResolvedValueOnce(view(null)).mockResolvedValueOnce(view('first'))
      .mockResolvedValue(view('second'));
    const target = await mountSettings();
    expect(api.putGoLegacyDecision).not.toHaveBeenCalled();
    const area = () => target.querySelector<HTMLElement>('[data-go-shutdown]')!;
    expect(area()?.textContent).toContain('machine-b');
    expect(area().textContent).toContain('owner');
    button(area(), 'Начать переход')!.click();
    await settle();
    expect(api.putGoLegacyDecision).not.toHaveBeenCalled();
    const begin = button(area(), 'Отключить старый опрос')!;
    begin.click();
    begin.click();
    await settle();
    expect(api.putGoLegacyDecision).toHaveBeenCalledTimes(1);
    expect(api.putGoLegacyDecision.mock.calls[0]![0]).toEqual({
      machine_id: M1, action: 'begin', revision: 'scope',
    });
    const check = () => area().querySelector<HTMLInputElement>('input[type=checkbox]')!;
    expect(check().checked).toBe(false);
    check().click();
    await settle();
    button(target, 'Обновить данные')!.click();
    await settle();
    expect(check().checked).toBe(false);
    check().click();
    await settle();
    button(area(), 'Подтвердить проверку')!.click();
    await settle();
    expect(api.putGoLegacyDecision.mock.calls[1]![0]).toEqual({
      machine_id: M1, action: 'confirm_extinction', revision: 'second',
    });
  });

  it('warns about the interrupted legacy reader before shutdown and confirmation', async () => {
    const view = (closed: boolean) => ({
      data: {
        ...settingsView(),
        legacy_polling: {
          admission_closed: closed,
          admission_machines: ['workstation'],
          machines: [{
            machine_id: M1, name: 'workstation', accounts: ['owner', 'archive'],
            unknown_addresses: false, closed, status: closed ? 'check_interrupted' : 'interrupted',
            preview: closed ? null : 'scope', challenge: closed ? 'check' : null,
            expires_at: '2026-12-17T10:00:00Z',
          }],
        },
      },
    });
    api.getGoAccounts.mockResolvedValueOnce(view(false)).mockResolvedValue(view(true));
    const target = await mountSettings();
    const area = () => target.querySelector<HTMLElement>('[data-go-shutdown]')!;
    button(area(), 'Начать переход')!.click();
    await settle();
    expect(area().textContent).toContain('Прежний опрос прерван');
    expect(area().textContent).toContain('потомков');
    expect(api.putGoLegacyDecision).not.toHaveBeenCalled();
    button(area(), 'Отключить старый опрос')!.click();
    await settle();
    expect(area().textContent).toContain('Прежний опрос прерван');
    expect(area().textContent).toContain('Перезапуск');
    expect(button(area(), 'Подтвердить проверку')).toBeFalsy();
  });

  it('shows the remaining trial windows even when the launch catalog is missing', async () => {
    api.getGoAccounts.mockResolvedValueOnce({ data: makeView([makeAccount('go-primary'), trialAccount('secondary', 620, NOW.toISOString())]), status: 200, headers: new Headers() });
    const target = await mountSettings();
    expect(card(target, 'secondary').textContent).toContain('38%');
  });

  it('loads without writes and shows accounts, blockers, pollers, evidence and warnings', async () => {
    const target = await mountSettings();
    expect(api.getGoAccounts).toHaveBeenCalledOnce();
    expect(api.putGoPermissions).not.toHaveBeenCalled();
    expect(api.putGoSelectionSettings).not.toHaveBeenCalled();
    expect(api.previewGoConversion).not.toHaveBeenCalled();
    expect(api.confirmGoConversion).not.toHaveBeenCalled();

    const text = target.textContent ?? '';
    expect(text).toContain('Подписки OpenCode Go');
    expect(text).toContain('Extra Usage');
    expect(text).toContain('OpenCode Console');
    expect(text).toContain('не передаются в хаб');
    expect(text).toContain('MCP');
    expect(text).toContain('проектный конфиг');
    expect(text).not.toContain('OPENCODE_DISABLE_PROJECT_CONFIG');
    expect(text).not.toContain('M вычитается');
    expect(text).not.toContain('Стоимость хода');
    expect(text).not.toContain('Именованная пара');
    expect(text).not.toContain('доступен всегда');
    expect(text).toContain('Запас на ход');
    expect(text).toContain('целое от 0 до 100');
    expect(text).toContain('Как считается запас на ход');

    const heading = target.querySelector('h2')!;
    const firstAccount = target.querySelector('[data-go-account]')!;
    const notice = target.querySelector('[data-go-notice]')!;
    const kCard = target.querySelector('[data-go-turn-cost-card]')!;
    expect(heading.compareDocumentPosition(firstAccount) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(firstAccount.compareDocumentPosition(notice) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(firstAccount.compareDocumentPosition(kCard) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    const primary = card(target, 'go-primary').textContent ?? '';
    expect(primary).toContain('Именованная подписка');
    expect(primary).toContain('Готова');
    expect(primary).toContain('Опубликована');
    expect(primary).toContain('Свежий снимок');
    expect(primary).toContain('Опрашивает: workstation');
    expect(primary).toContain('Расходуют: workstation · OpenCode, workstation · Pi');

    const owner = card(target, 'owner').textContent ?? '';
    expect(owner).toContain('Конфликт');
    expect(owner).toContain('Пробный опрос');
    expect(owner).toContain('сохранён');
    expect(owner).toContain('ключ не принят');
    expect(owner).toContain('не переведена');
    expect(owner).not.toContain('RAW_SERVER_BLOCKER');

    const missing = card(target, 'go-missing').textContent ?? '';
    expect(missing).toContain('Нет данных');
    expect(missing).toContain('источник');
    expect(missing).toContain('каталог');
    expect(missing).toContain('провайдер недоступен');
    expect(missing).not.toContain('RAW_SOURCE');

    const primaryCard = card(target, 'go-primary');
    expect(switchInput(primaryCard, 'Участвует в Авто').checked).toBe(false);
    expect(switchInput(primaryCard, 'Разрешён делегатам').checked).toBe(false);
    expect(target.querySelector<HTMLInputElement>('[data-go-turn-cost]')?.value).toBe('5');
  });

  it('saves independent permission toggles once on double tap and uses the current revision', async () => {
    const target = await mountSettings();
    const first = deferred<{ data: { auto_enabled: boolean; delegates_allowed: boolean; revision: number } }>();
    api.putGoPermissions.mockImplementationOnce(() => first.promise);

    const auto = switchInput(card(target, 'go-primary'), 'Участвует в Авто');
    auto.click();
    flushSync();
    auto.click();
    flushSync();
    await settle();
    expect(api.putGoPermissions).toHaveBeenCalledTimes(1);
    expect(api.putGoPermissions.mock.calls[0]![0]).toBe('go-primary');
    expect(api.putGoPermissions.mock.calls[0]![1]).toEqual({
      auto_enabled: true,
      delegates_allowed: false,
      base_revision: 3,
    });
    expect(typeof api.putGoPermissions.mock.calls[0]![2]).toBe('string');

    first.resolve({ data: { auto_enabled: true, delegates_allowed: false, revision: 4 } });
    await settle();
    await vi.waitFor(() => expect(switchInput(card(target, 'go-primary'), 'Участвует в Авто').checked).toBe(true));

    switchInput(card(target, 'go-primary'), 'Разрешён делегатам').click();
    flushSync();
    await settle();
    expect(api.putGoPermissions).toHaveBeenCalledTimes(2);
    expect(api.putGoPermissions.mock.calls[1]![1]).toEqual({
      auto_enabled: true,
      delegates_allowed: true,
      base_revision: 4,
    });
  });

  it('retries a permission network failure with the same key and reloads after a stale conflict', async () => {
    const target = await mountSettings();
    api.putGoPermissions
      .mockRejectedValueOnce(new NetworkError('timeout'))
      .mockImplementationOnce(
        async (_account: string, body: { auto_enabled: boolean; delegates_allowed: boolean; base_revision: number }) => ({
          data: {
            auto_enabled: body.auto_enabled,
            delegates_allowed: body.delegates_allowed,
            revision: body.base_revision + 1,
          },
        }),
      );

    const auto = switchInput(card(target, 'go-primary'), 'Участвует в Авто');
    auto.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(card(target, 'go-primary').textContent).toContain('Связь'));
    expect(auto.checked).toBe(false);

    auto.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoPermissions).toHaveBeenCalledTimes(2));
    expect(api.putGoPermissions.mock.calls[0]![2]).toBe(api.putGoPermissions.mock.calls[1]![2]);
    expect(api.putGoPermissions.mock.calls[1]![1]).toEqual(api.putGoPermissions.mock.calls[0]![1]);

    const updated = settingsView();
    updated.accounts[0]!.permissions = { auto_enabled: false, delegates_allowed: false, revision: 9 };
    api.putGoPermissions.mockRejectedValueOnce(
      new ApiError(409, 'go_accounts_conflict', 'RAW', 'browser', 'after_condition', 'c', {
        detail: 'secret-internal',
      }),
    );
    api.getGoAccounts.mockResolvedValueOnce({ data: updated });
    const delegates = switchInput(card(target, 'go-primary'), 'Разрешён делегатам');
    delegates.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledTimes(2));
    expect(card(target, 'go-primary').textContent).toContain('уже изменились');
    expect(card(target, 'go-primary').textContent).not.toContain('secret-internal');
  });

  it('serializes manual refresh with permission save and disables other controls while busy', async () => {
    const target = await mountSettings();
    const refresh = deferred<{ data: GoAccountsView }>();
    api.getGoAccounts.mockImplementationOnce(() => refresh.promise);
    const auto = switchInput(card(target, 'go-primary'), 'Участвует в Авто');
    button(target, 'Обновить данные')!.click();
    flushSync();

    await vi.waitFor(() => expect(target.querySelector('[data-go-busy]')).not.toBeNull());
    expect(target.querySelector('[data-go-busy]')?.textContent).toContain('Обновляю');
    expect(auto.disabled).toBe(true);
    expect(button(target, 'Обновить данные')!.disabled).toBe(true);
    expect(target.querySelector<HTMLInputElement>('[data-go-turn-cost]')!.disabled).toBe(true);
    expect(button(card(target, 'owner'), 'Перевести прежний вход…')!.disabled).toBe(true);

    auto.checked = true;
    auto.dispatchEvent(new Event('change', { bubbles: true }));
    flushSync();
    await settle();
    expect(api.putGoPermissions).not.toHaveBeenCalled();
    expect(auto.checked).toBe(false);

    const fresh = settingsView();
    refresh.resolve({ data: fresh });
    await settle();
    await vi.waitFor(() => expect(switchInput(card(target, 'go-primary'), 'Участвует в Авто').disabled).toBe(false));
    expect(switchInput(card(target, 'go-primary'), 'Участвует в Авто').checked).toBe(false);
    expect(target.querySelector('[data-go-busy]')).toBeNull();

    switchInput(card(target, 'go-primary'), 'Участвует в Авто').click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoPermissions).toHaveBeenCalledTimes(1));
  });

  it('keeps confirm pending controls locked and prevents closing or reopening another subscription', async () => {
    const target = await mountSettings();
    const preview = makePreview('owner', 'conversion');
    api.previewGoConversion.mockResolvedValueOnce({ data: preview });
    const confirm = deferred<{ data: GoAccountsView }>();
    api.confirmGoConversion.mockImplementationOnce(() => confirm.promise);

    button(card(target, 'owner'), 'Перевести прежний вход…')!.click();
    flushSync();
    button(card(target, 'owner'), 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() =>
      expect(button(card(target, 'owner').querySelector('[data-go-conversion]')!, 'Подтвердить перевод')?.disabled).toBe(false),
    );
    const panel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    button(panel, 'Подтвердить перевод')!.click();
    flushSync();
    await settle();
    expect(api.confirmGoConversion).toHaveBeenCalledTimes(1);

    const lockedPanel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(target.querySelector('[data-go-busy]')?.textContent).toContain('Подтверждаю');
    expect(button(lockedPanel, 'Закрыть')!.disabled).toBe(true);
    expect(button(lockedPanel, 'Проверить условия')!.disabled).toBe(true);
    expect(button(lockedPanel, 'Подтвердить перевод')!.disabled).toBe(true);
    expect(button(card(target, 'go-new'), 'Зарегистрировать новую подписку…')!.disabled).toBe(true);
    expect(switchInput(card(target, 'go-primary'), 'Участвует в Авто').disabled).toBe(true);
    expect(target.querySelector<HTMLInputElement>('[data-go-turn-cost]')!.disabled).toBe(true);

    button(lockedPanel, 'Закрыть')!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    button(card(target, 'go-new'), 'Зарегистрировать новую подписку…')!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    flushSync();
    expect(card(target, 'owner').querySelector('[data-go-conversion]')).not.toBeNull();
    expect(card(target, 'go-new').querySelector('[data-go-conversion]')).toBeNull();

    confirm.resolve({ data: convertedView() });
    await settle();
    await vi.waitFor(() => expect(target.textContent).toContain('переведён'));
    expect(card(target, 'owner').querySelector('[data-go-conversion]')).toBeNull();
    expect(card(target, 'go-new').querySelector('[data-go-conversion]')).toBeNull();
    expect(target.querySelector('[data-go-busy]')).toBeNull();
  });

  it('validates K, saves the revision and retries a lost answer with the same key', async () => {
    const target = await mountSettings();
    const input = target.querySelector<HTMLInputElement>('[data-go-turn-cost]')!;
    expect(input.value).toBe('5');
    input.value = '101';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    expect(target.textContent).toContain('от 0 до 100');
    expect(api.putGoSelectionSettings).not.toHaveBeenCalled();

    input.value = '7';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoSelectionSettings).toHaveBeenCalledTimes(1));
    expect(api.putGoSelectionSettings.mock.calls[0]![0]).toEqual({ turn_cost: 7, base_revision: 4 });
    expect(typeof api.putGoSelectionSettings.mock.calls[0]![1]).toBe('string');

    api.putGoSelectionSettings
      .mockRejectedValueOnce(new NetworkError('timeout'))
      .mockImplementationOnce(async (body: { turn_cost: number; base_revision: number }) => ({
        data: { turn_cost: body.turn_cost, revision: body.base_revision + 1 },
      }));
    input.value = '8';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoSelectionSettings).toHaveBeenCalledTimes(2));
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoSelectionSettings).toHaveBeenCalledTimes(3));
    expect(api.putGoSelectionSettings.mock.calls[1]![1]).toBe(api.putGoSelectionSettings.mock.calls[2]![1]);
  });

  it('reloads a stale K conflict inside the operation and shows confirmed value with edited draft', async () => {
    const target = await mountSettings();
    const updated = settingsView();
    updated.turn_cost = { turn_cost: 6, revision: 9 };
    const reload = deferred<{ data: GoAccountsView }>();
    api.putGoSelectionSettings.mockRejectedValueOnce(
      new ApiError(409, 'go_accounts_conflict', 'RAW', 'browser', 'after_condition', 'c', {
        detail: 'revision_conflict',
      }),
    );
    api.getGoAccounts.mockImplementationOnce(() => reload.promise);
    const input = target.querySelector<HTMLInputElement>('[data-go-turn-cost]')!;
    input.value = '7';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledTimes(2));
    expect(api.putGoSelectionSettings).toHaveBeenCalledOnce();
    expect(input.disabled).toBe(true);
    expect(target.querySelector('[data-go-busy]')).not.toBeNull();

    reload.resolve({ data: updated });
    await settle();
    await vi.waitFor(() => expect(target.textContent).toContain('уже изменилась'));
    expect(input.value).toBe('7');
    expect(input.disabled).toBe(false);
    expect(target.querySelector('[data-go-confirmed-k]')?.textContent).toContain('6');
    expect(target.querySelector('[data-go-success]')).toBeNull();

    api.putGoSelectionSettings.mockImplementationOnce(
      async (body: { turn_cost: number; base_revision: number }) => ({
        data: { turn_cost: body.turn_cost, revision: body.base_revision + 1 },
      }),
    );
    button(target, 'Сохранить K')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.putGoSelectionSettings).toHaveBeenCalledTimes(2));
    expect(api.putGoSelectionSettings.mock.calls[1]![0]).toEqual({ turn_cost: 7, base_revision: 9 });
    await vi.waitFor(() =>
      expect(target.querySelector('[data-go-success]')?.textContent).toContain('Запас на ход сохранён'),
    );
  });

  it('previews and confirms legacy conversion with exact expected, affected lists and double-submit guard', async () => {
    const target = await mountSettings();
    const preview = makePreview('owner', 'conversion', {
      affected: {
        chats: [
          {
            conversation_id: CONVERSATION,
            title: 'Старый чат Go',
            machine_id: M1,
            machine_name: 'workstation',
            harness: 'opencode',
            model: MODEL,
          },
        ],
        rules: [
          {
            machine_id: M1,
            harness: 'opencode',
            group_kind: 'native',
            provider_group: 'opencode-go',
            target_kind: 'pair',
            target_subscription: 'opencode',
            target_account: 'owner',
            revision: 2,
          },
        ],
        schedules: [{ schedule_id: SCHEDULE, name: 'Утренний отчёт', enabled: true, revision: 3 }],
      },
    });
    api.previewGoConversion.mockResolvedValueOnce({ data: preview });
    const confirm = deferred<{ data: GoAccountsView }>();
    api.confirmGoConversion.mockImplementationOnce(() => confirm.promise);

    button(card(target, 'owner'), 'Перевести прежний вход…')!.click();
    flushSync();
    expect(api.previewGoConversion).not.toHaveBeenCalled();
    const panel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(panel.textContent).toContain('Машина опроса');
    expect(panel.textContent).toContain('workstation · OpenCode');
    expect(panel.textContent).toContain('workstation · Pi');

    button(panel, 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.previewGoConversion).toHaveBeenCalledTimes(1));
    expect(api.previewGoConversion.mock.calls[0]![0]).toEqual({
      kind: 'conversion',
      account: 'owner',
      polling_machine_id: M1,
      legacy_scopes: [
        { machine_id: M1, harness: 'opencode' },
        { machine_id: M1, harness: 'pi' },
      ],
    });

    const readyPanel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    const readyText = readyPanel.textContent ?? '';
    expect(readyText).toContain('Старый чат Go');
    expect(readyText).toContain('Утренний отчёт');
    expect(readyText).toContain('workstation');
    expect(readyText).toContain('не переносит');
    expect(readyText).toContain('Права: ревизия 1');
    expect(readyText).toContain('Поколение каталога');

    const confirmButton = button(readyPanel, 'Подтвердить перевод')!;
    confirmButton.click();
    flushSync();
    confirmButton.click();
    flushSync();
    await settle();
    expect(api.confirmGoConversion).toHaveBeenCalledTimes(1);
    expect(api.confirmGoConversion.mock.calls[0]![0]).toEqual({
      preview_id: preview.preview_id,
      confirmation_id: preview.confirmation_id,
      kind: 'conversion',
      account: 'owner',
      expected: preview.expected,
    });
    expect(typeof api.confirmGoConversion.mock.calls[0]![1]).toBe('string');

    confirm.resolve({ data: convertedView() });
    await settle();
    await vi.waitFor(() => expect(target.textContent).toContain('переведён'));
    expect(card(target, 'owner').querySelector('[data-go-conversion]')).toBeNull();
    expect(button(card(target, 'owner'), 'Перевести прежний вход…')).toBeUndefined();
  });

  it('requires a new same-subscription decision for each recovery preview', async () => {
    const view = settingsView();
    const pair = view.accounts.find((row) => row.account === 'go-new')!;
    pair.lifecycle.origin = 'fresh';
    pair.lifecycle.polling_machine_id = null;
    api.getGoAccounts.mockResolvedValueOnce({ data: view });
    const target = await mountSettings();
    const row = card(target, 'go-new');
    const check = () => row.querySelector<HTMLInputElement>('[data-go-recovery]')!;
    const submit = () => button(row, 'Подтвердить восстановление')!;
    api.previewGoConversion.mockResolvedValue({
      data: { ...makePreview('go-new', 'fresh'), kind: 'recovery' },
    });
    button(row, 'Восстановить подписку…')!.click();
    flushSync();
    for (let i = 0; i < 2; i++) {
      button(row, 'Проверить условия')!.click();
      await settle();
      expect(api.previewGoConversion).toHaveBeenLastCalledWith({
        kind: 'recovery', account: 'go-new', polling_machine_id: M1,
      });
      expect(check().checked).toBe(false);
      expect(submit().disabled).toBe(true);
      check().click();
      flushSync();
      expect(submit().disabled).toBe(false);
    }
    expect(api.confirmGoConversion).not.toHaveBeenCalled();
    submit().click();
    await settle();
    expect(api.confirmGoConversion).toHaveBeenCalledWith(
      expect.objectContaining({ kind: 'recovery', same_subscription: true, account: 'go-new' }),
      expect.any(String),
    );
    expect(target.textContent).toContain('Подписка go-new восстановлена');
  });

  it('handles fresh registration separately and sends no legacy scopes', async () => {
    const target = await mountSettings();
    const freshPreview = makePreview('go-new', 'fresh');
    api.previewGoConversion.mockResolvedValueOnce({ data: freshPreview });
    button(card(target, 'go-new'), 'Зарегистрировать новую подписку…')!.click();
    flushSync();
    const panel = card(target, 'go-new').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(panel.textContent).toContain('Новая подписка');
    button(panel, 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.previewGoConversion).toHaveBeenCalledTimes(1));
    const body = api.previewGoConversion.mock.calls[0]![0] as Record<string, unknown>;
    expect(body).toEqual({ kind: 'fresh', account: 'go-new', polling_machine_id: M1 });
    expect('legacy_scopes' in body).toBe(false);
    await vi.waitFor(() =>
      expect(button(card(target, 'go-new').querySelector('[data-go-conversion]')!, 'Подтвердить регистрацию')).toBeTruthy(),
    );
  });

  it('shows blockers and keeps confirmation disabled for a blocked preview', async () => {
    const target = await mountSettings();
    api.previewGoConversion.mockResolvedValueOnce({
      data: makePreview('owner', 'conversion', {
        status: 'conflicted',
        blockers: [makeBlocker('source_conflict', 'RAW_SERVER_BLOCKER')],
      }),
    });
    button(card(target, 'owner'), 'Перевести прежний вход…')!.click();
    flushSync();
    button(card(target, 'owner'), 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(card(target, 'owner').textContent).toContain('машинах'));
    const panel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(panel.textContent).not.toContain('RAW_SERVER_BLOCKER');
    const confirm = button(panel, 'Подтвердить перевод')!;
    expect(confirm.disabled).toBe(true);
    expect(panel.textContent).toContain('Устраните препятствия');
    confirm.click();
    flushSync();
    expect(api.confirmGoConversion).not.toHaveBeenCalled();
  });

  it('rejects a stale confirmation, reloads and requires a new preview before confirming again', async () => {
    const target = await mountSettings();
    const preview1 = makePreview('owner', 'conversion');
    const preview2 = makePreview('owner', 'conversion', {
      preview_id: 'preview-2',
      confirmation_id: '00000000-0000-4000-8000-000000000402',
    });
    api.previewGoConversion.mockResolvedValueOnce({ data: preview1 }).mockResolvedValueOnce({ data: preview2 });
    api.confirmGoConversion
      .mockRejectedValueOnce(
        new ApiError(409, 'go_accounts_conflict', 'RAW', 'browser', 'after_condition', 'c', {
          detail: 'preview_changed',
        }),
      )
      .mockResolvedValueOnce({ data: convertedView() });
    const updated = settingsView();
    updated.turn_cost = { turn_cost: 6, revision: 8 };
    api.getGoAccounts.mockResolvedValueOnce({ data: settingsView() }).mockResolvedValueOnce({ data: updated });

    button(card(target, 'owner'), 'Перевести прежний вход…')!.click();
    flushSync();
    button(card(target, 'owner'), 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() =>
      expect(button(card(target, 'owner').querySelector('[data-go-conversion]')!, 'Подтвердить перевод')).toBeTruthy(),
    );
    button(card(target, 'owner').querySelector('[data-go-conversion]')!, 'Подтвердить перевод')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledTimes(2));
    expect(api.confirmGoConversion).toHaveBeenCalledTimes(1);
    const panel = card(target, 'owner').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(panel.textContent).toContain('устарело');
    expect(button(panel, 'Подтвердить перевод')!.disabled).toBe(true);

    button(panel, 'Проверить условия')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() =>
      expect(button(card(target, 'owner').querySelector('[data-go-conversion]')!, 'Подтвердить перевод')!.disabled).toBe(false),
    );
    button(card(target, 'owner').querySelector('[data-go-conversion]')!, 'Подтвердить перевод')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.confirmGoConversion).toHaveBeenCalledTimes(2));
    expect(api.confirmGoConversion.mock.calls[0]![1]).not.toBe(api.confirmGoConversion.mock.calls[1]![1]);
    expect(api.confirmGoConversion.mock.calls[1]![0]).toMatchObject({
      preview_id: 'preview-2',
      confirmation_id: '00000000-0000-4000-8000-000000000402',
    });
  });

  it('keeps preview pending controls locked and invalidates preview after manual refresh', async () => {
    const target = await mountSettings();
    const preview = makePreview('go-new', 'fresh', {
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
    });
    const first = deferred<{ data: typeof preview }>();
    api.previewGoConversion.mockImplementationOnce(() => first.promise);

    button(card(target, 'go-new'), 'Зарегистрировать новую подписку…')!.click();
    flushSync();
    const panel = card(target, 'go-new').querySelector<HTMLElement>('[data-go-conversion]')!;
    const machineSelect = panel.querySelector<HTMLSelectElement>('select')!;
    expect(machineSelect.value).toBe(M1);
    button(panel, 'Проверить условия')!.click();
    flushSync();
    await vi.waitFor(() => expect(target.querySelector('[data-go-busy]')?.textContent).toContain('Проверяю'));
    expect(machineSelect.disabled).toBe(true);
    expect(button(panel, 'Проверить условия')!.disabled).toBe(true);
    expect(button(panel, 'Закрыть')!.disabled).toBe(true);
    expect(button(panel, 'Подтвердить регистрацию')!.disabled).toBe(true);

    machineSelect.value = M2;
    machineSelect.dispatchEvent(new Event('change', { bubbles: true }));
    flushSync();
    await settle();
    expect(card(target, 'go-new').querySelector<HTMLSelectElement>('select')!.value).toBe(M1);
    expect(api.previewGoConversion).toHaveBeenCalledTimes(1);
    expect(api.previewGoConversion.mock.calls[0]![0]).toEqual({
      kind: 'fresh',
      account: 'go-new',
      polling_machine_id: M1,
    });

    first.resolve({ data: preview });
    await settle();
    await vi.waitFor(() => expect(card(target, 'go-new').querySelector('[data-go-preview]')).not.toBeNull());
    expect(card(target, 'go-new').textContent).toContain('workstation');

    const updated = settingsView();
    updated.turn_cost = { turn_cost: 9, revision: 10 };
    api.getGoAccounts.mockResolvedValueOnce({ data: updated });
    button(target, 'Обновить данные')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledTimes(2));
    const stalePanel = card(target, 'owner').querySelector('[data-go-conversion]')
      ?? card(target, 'go-new').querySelector<HTMLElement>('[data-go-conversion]')!;
    expect(stalePanel.textContent).toContain('изменились после предпросмотра');
    expect(button(stalePanel, 'Подтвердить регистрацию')!.disabled).toBe(true);
  });

  it('hides management on old 404/405 hubs and for an empty inventory', async () => {
    for (const status of [404, 405]) {
      if (instance) await unmount(instance);
      instance = undefined;
      document.body.textContent = '';
      api.getGoAccounts.mockReset();
      api.getGoAccounts.mockRejectedValueOnce(
        new ApiError(status, status === 404 ? 'not_found' : 'method_not_allowed', 'RAW', 'browser', 'never', 'c'),
      );
      const target = document.createElement('div');
      document.body.appendChild(target);
      instance = mount(GoAccountsSettings, { target, props: { enabled: true } });
      flushSync();
      await settle();
      await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledOnce());
      expect(target.textContent?.trim()).toBe('');
      expect(target.querySelector('[data-go-settings]')).toBeNull();
      expect(target.querySelector('[data-go-turn-cost]')).toBeNull();
      expect(api.putGoPermissions).not.toHaveBeenCalled();
    }

    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
    api.getGoAccounts.mockReset();
    api.getGoAccounts.mockResolvedValueOnce({ data: makeView([]) });
    const emptyTarget = document.createElement('div');
    document.body.appendChild(emptyTarget);
    instance = mount(GoAccountsSettings, { target: emptyTarget, props: { enabled: true } });
    flushSync();
    await settle();
    await vi.waitFor(() => expect(api.getGoAccounts).toHaveBeenCalledOnce());
    expect(emptyTarget.textContent?.trim()).toBe('');
    expect(emptyTarget.querySelector('[data-go-settings]')).toBeNull();
  });

  it('keeps transient initial load recoverable and disables refresh-failed view until retry', async () => {
    api.getGoAccounts.mockRejectedValueOnce(new NetworkError('down'));
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(GoAccountsSettings, { target, props: { enabled: true } });
    flushSync();
    await settle();
    await vi.waitFor(() => expect(target.textContent).toContain('Не удалось загрузить'));
    expect(target.querySelector<HTMLInputElement>('[data-go-turn-cost]')).toBeNull();
    expect(button(target, 'Повторить')).toBeTruthy();

    api.getGoAccounts.mockResolvedValueOnce({ data: settingsView() });
    button(target, 'Повторить')!.click();
    flushSync();
    await vi.waitFor(() => expect(document.querySelector('[data-go-account="go-primary"]')).not.toBeNull());
    const mounted = document.body;
    const primary = card(mounted, 'go-primary');
    api.getGoAccounts.mockRejectedValueOnce(new NetworkError('down'));
    button(mounted, 'Обновить данные')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(mounted.textContent).toContain('Не удалось обновить'));
    expect(card(mounted, 'go-primary')).toBeTruthy();
    expect(switchInput(primary, 'Участвует в Авто').disabled).toBe(true);
    expect(mounted.querySelector<HTMLInputElement>('[data-go-turn-cost]')!.disabled).toBe(true);
    api.getGoAccounts.mockResolvedValueOnce({ data: settingsView() });
    button(mounted, 'Повторить')!.click();
    flushSync();
    await settle();
    await vi.waitFor(() => expect(switchInput(primary, 'Участвует в Авто').disabled).toBe(false));
  });

  it('renders nothing and performs no fetch when the explicit off seam is set', async () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(GoAccountsSettings, { target, props: { enabled: false } });
    flushSync();
    await settle();
    expect(target.textContent?.trim()).toBe('');
    expect(api.getGoAccounts).not.toHaveBeenCalled();
  });
});

describe('решение по подготовленному профилю Go', () => {
  function snapshot(approved = false, allowed = false, online = true, generation = 7) {
    return {
      ...settingsView(),
      native_start_available: true,
      native_pairs: [{
        machine_name: 'workstation', harness: 'pi', profile: 'phone-pi', usage_source: 'go-primary',
        account_revision: 3, generation, approved, delegates_allowed: allowed,
        delegation_revision: allowed ? 1 : 0,
        revision: 'private-saved', live_revision: online ? 'private-live' : null,
      }],
    };
  }

  async function click(root: ParentNode, label: string) {
    const control = button(root, label);
    expect(control, label).toBeDefined();
    control!.click();
    await settle();
  }

  it('keeps native Auto consents independent and refreshes a stale revocation', async () => {
    function view(owner: boolean, delegate: boolean) {
      const current = snapshot(true);
      return { data: { ...current, native_pairs: current.native_pairs.map((pair) => ({
        ...pair, owner_auto_allowed: owner, delegate_auto_allowed: delegate
      })) } };
    }
    api.getGoAccounts.mockResolvedValueOnce(view(false, false))
      .mockResolvedValueOnce(view(true, false))
      .mockResolvedValueOnce(view(true, true))
      .mockResolvedValueOnce(view(false, true));
    api.putGoNativePair.mockResolvedValueOnce({ data: null }).mockResolvedValueOnce({ data: null })
      .mockRejectedValueOnce(new ApiError(409, 'go_accounts_conflict', 'RAW', 'browser', 'after_condition', 'c'));
    const target = await mountSettings();
    const root = card(target, 'go-primary');
    await click(root, 'Включить Авто для моих чатов');
    await click(root, 'Подтвердить разрешение');
    await click(root, 'Включить Авто для делегатов');
    await click(root, 'Подтвердить разрешение');
    await click(root, 'Отключить Авто для моих чатов');
    await click(root, 'Подтвердить отзыв');
    expect(button(root, 'Включить Авто для моих чатов')).toBeDefined();
    expect(button(root, 'Отключить Авто для делегатов')).toBeDefined();
    expect(button(root, 'Разрешить делегатам')).toBeDefined();
    expect(api.putGoNativePair.mock.calls.map(([body]) => body)).toEqual([
      { action: 'grant_owner_auto', revision: 'private-live' },
      { action: 'grant_delegate_auto', revision: 'private-live' },
      { action: 'revoke_owner_auto', revision: 'private-saved' },
    ]);
    expect(api.putGoPermissions).not.toHaveBeenCalled();
    expect(root.textContent).not.toContain('RAW');
  });

  it('previews the exact pair and reloads confirmed state before offering delegation', async () => {
    api.getGoAccounts.mockResolvedValueOnce({ data: snapshot() });
    const answer = deferred<unknown>();
    api.putGoNativePair.mockReturnValueOnce(answer.promise);
    const target = await mountSettings();
    const root = card(target, 'go-primary');
    expect(root.textContent).toContain('phone-pi');
    expect(root.textContent).toContain('Поколение пары 7');
    expect(root.textContent).toContain('Источник go-primary');
    expect(root.textContent).not.toContain('private-');
    expect(button(root, 'Разрешить делегатам')).toBeUndefined();
    await click(root, 'Связать профиль');
    expect(api.putGoNativePair).not.toHaveBeenCalled();
    await click(root, 'Отмена');
    await click(root, 'Связать профиль');
    await click(root, 'Подтвердить связь');
    expect(api.putGoNativePair).toHaveBeenCalledExactlyOnceWith(
      { action: 'confirm', revision: 'private-live' }, expect.any(String),
    );
    expect(root.textContent).not.toContain('Связь подтверждена');
    api.getGoAccounts.mockResolvedValueOnce({ data: snapshot(true) });
    answer.resolve({ data: null });
    await vi.waitFor(() => expect(button(root, 'Разрешить делегатам')).toBeDefined());
    expect(root.textContent).toContain('Связь подтверждена');
    expect(root.textContent).toContain('Делегатам запрещено');
    expect(root.textContent).toContain('новый замер');
    expect(api.putGoPermissions).not.toHaveBeenCalled();
    expect(card(target, 'owner').textContent).not.toContain('phone-pi');
  });

  it('refreshes after a lost grant and can revoke then disable the saved pair offline', async () => {
    api.getGoAccounts.mockResolvedValueOnce({ data: snapshot(true) })
      .mockResolvedValueOnce({ data: snapshot(true, true, false) })
      .mockResolvedValueOnce({ data: snapshot(true, false, false) })
      .mockResolvedValueOnce({ data: snapshot(false, false, false, 8) });
    api.putGoNativePair.mockRejectedValueOnce(new NetworkError('timeout')).mockResolvedValue({ data: null });
    const target = await mountSettings();
    const root = card(target, 'go-primary');
    await click(root, 'Разрешить делегатам');
    expect(root.textContent).toContain('Делегатам запрещено');
    await click(root, 'Подтвердить разрешение');
    await vi.waitFor(() => expect(button(root, 'Отозвать разрешение')).toBeDefined());
    expect(root.textContent).toContain('Профиль недоступен');
    expect(api.putGoNativePair).toHaveBeenCalledTimes(1);
    await click(root, 'Отозвать разрешение');
    await click(root, 'Подтвердить отзыв');
    await vi.waitFor(() => expect(root.textContent).toContain('Делегатам запрещено'));
    expect(button(root, 'Разрешить делегатам')).toBeUndefined();
    await click(root, 'Отключить профиль');
    await click(root, 'Подтвердить отключение');
    await vi.waitFor(() => expect(root.textContent).toContain('Поколение пары 8'));
    expect(button(root, 'Связать профиль')).toBeUndefined();
    expect(api.putGoNativePair.mock.calls.map(([body]) => body)).toEqual([
      { action: 'grant', revision: 'private-live' },
      { action: 'revoke', revision: 'private-saved' },
      { action: 'disable', revision: 'private-saved' },
    ]);
    expect(api.putGoPermissions).not.toHaveBeenCalled();
  });

  it('discards stale confirmation without changing the new pair or the ordinary switches', async () => {
    api.getGoAccounts.mockResolvedValueOnce({ data: snapshot(true) })
      .mockResolvedValueOnce({ data: snapshot(false, false, true, 9) });
    api.putGoNativePair.mockRejectedValueOnce(
      new ApiError(409, 'go_accounts_conflict', 'RAW', 'browser', 'after_condition', 'c'),
    );
    const target = await mountSettings();
    const root = card(target, 'go-primary');
    await click(root, 'Разрешить делегатам');
    await click(root, 'Подтвердить разрешение');
    await vi.waitFor(() => expect(root.textContent).toContain('Поколение пары 9'));
    expect(button(root, 'Подтвердить разрешение')).toBeUndefined();
    expect(button(root, 'Связать профиль')).toBeDefined();
    expect(target.textContent).not.toContain('RAW');
    expect(switchInput(root, 'Разрешён делегатам').checked).toBe(false);
    expect(api.putGoNativePair).toHaveBeenCalledTimes(1);
  });

  it('keeps the existing subscription controls when the hub omits native decisions', async () => {
    const target = await mountSettings();
    expect(button(target, 'Связать профиль')).toBeUndefined();
    expect(button(target, 'Разрешить делегатам')).toBeUndefined();
    expect(switchInput(card(target, 'go-primary'), 'Разрешён делегатам').disabled).toBe(false);
  });
});

it('requires explicit inspection of destroyed cloud instances without starting a new one', async () => {
  api.getGoAccounts.mockResolvedValueOnce({ data: {
    ...settingsView(),
    legacy_polling: {
      admission_closed: true, admission_machines: ['job-runner'],
      machines: [{
        machine_id: M2, name: 'job-runner', accounts: [], unknown_addresses: true,
        status: 'runner_cloud_check', closed: true, preview: null, challenge: 'inspection',
        expires_at: '2026-12-17T10:00:00Z',
      }],
    },
  } });
  const target = await mountSettings();
  const area = target.querySelector<HTMLElement>('[data-go-shutdown]')!;
  expect(area.textContent).toContain('все прежние серверы удалены');
  expect(area.querySelector<HTMLInputElement>('input[type=checkbox]')?.checked).toBe(false);
  expect(api.putGoLegacyDecision).not.toHaveBeenCalled();
});
