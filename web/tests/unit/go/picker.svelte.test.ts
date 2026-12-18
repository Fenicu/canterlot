import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import GoSubscriptionPicker from '#lib/go/GoSubscriptionPicker.svelte';
import type { GoAccountsView, GoChoice, GoConsumerScope } from '#lib/go/types.js';
import {
  M1,
  MODEL,
  MODEL_ALT,
  makeAccount,
  makeBlocker,
  makeConsumer,
  makeModel,
  makeView,
} from './fixtures.js';

interface Props {
  view?: GoAccountsView | null;
  scope: GoConsumerScope;
  value?: GoChoice;
  actor?: 'owner' | 'delegate';
  loading?: boolean;
  unavailable?: boolean;
  refusal?: string | null;
  disabled?: boolean;
  enabled?: boolean;
  onchange?: (choice: GoChoice) => void;
}

const scopeOpencode: GoConsumerScope = {
  machineId: M1,
  harness: 'opencode',
  model: MODEL,
  effort: 'high',
};
const scopePi: GoConsumerScope = { ...scopeOpencode, harness: 'pi' };

function baseView(): GoAccountsView {
  const primary = makeAccount('go-primary', {
    permissions: { auto_enabled: true, delegates_allowed: false, revision: 2 },
  });
  const piOnly = makeAccount('go-second', {
    consumers: [
      makeConsumer({
        harness: 'pi',
        models: [
          makeModel(MODEL, ['medium', 'high'], 'medium'),
          makeModel(MODEL_ALT, ['high'], 'high'),
        ],
      }),
    ],
  });
  const legacy = makeAccount('owner', {
    evidence: 'trial',
    lifecycle: {
      mode: 'legacy',
      origin: 'legacy',
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
      converted_at: null,
      updated_at: '2026-12-17T09:00:00.000Z',
    },
    consumers: [],
    legacy_scopes: [{ machine_id: M1, machine_name: 'workstation', harness: 'opencode' }],
    blockers: [makeBlocker('pair_not_named')],
  });
  return makeView([primary, piOnly, legacy]);
}

let instance: ReturnType<typeof mount> | undefined;

function render(initial: Partial<Props> = {}) {
  const onchange = vi.fn();
  const props = $state<Props>({
    view: baseView(),
    scope: scopeOpencode,
    value: { kind: 'absent' },
    actor: 'owner',
    loading: false,
    unavailable: false,
    refusal: null,
    disabled: false,
    enabled: true,
    onchange,
    ...initial,
  });
  const target = document.createElement('div');
  document.body.replaceChildren(target);
  instance = mount(GoSubscriptionPicker, { target, props });
  flushSync();
  return { target, props, onchange, change: (next: Partial<Props>) => { Object.assign(props, next); flushSync(); } };
}

function select(target: HTMLElement): HTMLSelectElement | null {
  return target.querySelector<HTMLSelectElement>('select');
}

function values(target: HTMLElement): string[] {
  return [...(select(target)?.options ?? [])].map((option) => option.value);
}

async function choose(target: HTMLElement, value: string): Promise<void> {
  const element = select(target)!;
  element.value = value;
  element.dispatchEvent(new Event('change', { bubbles: true }));
  flushSync();
  await tick();
}

afterEach(async () => {
  if (instance) await unmount(instance);
  instance = undefined;
  document.body.textContent = '';
  vi.clearAllMocks();
});

describe('go subscription picker', () => {
  it('is an accessible Russian picker constrained by machine, harness, exact model and effort', () => {
    const { target, onchange } = render();
    const element = select(target)!;
    expect(target.textContent).toContain('Подписка Go');
    const label = target.querySelector('label');
    expect(label?.textContent).toContain('Подписка Go');
    expect(label?.htmlFor).toBe(element.id);
    expect(values(target)).toEqual(['absent', 'explicit:go-primary', 'auto']);
    expect([...element.options].find((option) => option.value === 'absent')?.textContent).toBe(
      'Как раньше',
    );
    expect([...element.options].find((option) => option.value === 'explicit:go-primary')?.textContent).toBe(
      'go-primary',
    );
    expect(element.value).toBe('absent');
    expect(onchange).not.toHaveBeenCalled();
  });

  it('offers Pi-only B only on Pi and keeps A on both Pi and OpenCode', () => {
    const opencode = render({ scope: scopeOpencode });
    expect(values(opencode.target)).toEqual(['absent', 'explicit:go-primary', 'auto']);

    const pi = render({ scope: scopePi, view: baseView() });
    expect(values(pi.target)).toEqual(['absent', 'explicit:go-primary', 'explicit:go-second', 'auto']);
    const missingEffort = render({
      scope: { ...scopeOpencode, effort: 'max' },
      view: baseView(),
    });
    expect(missingEffort.target.querySelector('select')).toBeNull();
    const missingModel = render({
      scope: { ...scopeOpencode, model: MODEL_ALT, harness: 'opencode' },
      view: baseView(),
    });
    expect(missingModel.target.querySelector('select')).toBeNull();
  });

  it('emits explicit, auto and absent without ever defaulting to Auto or account null', async () => {
    const { target, onchange, props } = render();
    expect(onchange).not.toHaveBeenCalled();
    await choose(target, 'explicit:go-primary');
    expect(onchange).toHaveBeenLastCalledWith({ kind: 'explicit', account: 'go-primary' });
    expect(props.value).toEqual({ kind: 'explicit', account: 'go-primary' });

    await choose(target, 'auto');
    expect(onchange).toHaveBeenLastCalledWith({ kind: 'auto' });
    expect(props.value).toEqual({ kind: 'auto' });

    await choose(target, 'absent');
    expect(onchange).toHaveBeenLastCalledWith({ kind: 'absent' });
    expect(JSON.stringify({ kind: 'auto' })).not.toContain('account');
  });

  it('allows explicit owner when delegate rights are off and hides Auto from delegates without rights', () => {
    const view = baseView();
    view.accounts.push(
      makeAccount('owner', {
        consumers: [makeConsumer({ harness: 'opencode' })],
        permissions: { auto_enabled: false, delegates_allowed: false, revision: 1 },
      }),
    );
    const owner = render({ view, actor: 'owner' });
    expect(values(owner.target)).toContain('explicit:owner');
    const explicitOwner = [...select(owner.target)!.options].find(
      (option) => option.value === 'explicit:owner',
    );
    expect(explicitOwner?.disabled).toBe(false);

    const delegate = render({ view: baseView(), actor: 'delegate' });
    expect(values(delegate.target)).toContain('explicit:go-primary');
    expect(values(delegate.target)).not.toContain('auto');
  });

  it('explains account status, blockers and refusal reasons in Russian without raw payloads', () => {
    const view = makeView([
      makeAccount('go-primary', {
        status: 'conflicted',
        blockers: [makeBlocker('source_conflict', 'RAW_SERVER_BLOCKER')],
      }),
    ]);
    const { target } = render({
      view,
      value: { kind: 'explicit', account: 'go-primary' },
      refusal: 'delegates_not_allowed',
    });
    const text = target.textContent ?? '';
    expect(text).toContain('Конфликт');
    expect(text).toContain('делегат');
    expect(text).not.toContain('RAW_SERVER_BLOCKER');
    expect(text).not.toContain('source_conflict');
  });

  it('preserves a saved explicit or Auto value on refresh, disappearance and temporary unavailability', () => {
    const saved = render({ value: { kind: 'explicit', account: 'go-primary' } });
    expect(select(saved.target)!.value).toBe('explicit:go-primary');

    saved.change({ view: null, unavailable: true, loading: false });
    expect(select(saved.target)!.value).toBe('explicit:go-primary');
    expect(select(saved.target)!.disabled).toBe(true);
    expect(saved.target.textContent).toContain('временно недоступны');
    expect(saved.target.textContent).toContain('не изменён');
    expect(saved.onchange).not.toHaveBeenCalled();

    saved.change({
      view: makeView([makeAccount('go-second', { consumers: [makeConsumer({ harness: 'pi' })] })]),
      unavailable: false,
    });
    expect(select(saved.target)!.value).toBe('explicit:go-primary');
    expect(values(saved.target)).toContain('explicit:go-primary');
    expect(saved.target.textContent).toContain('не заменён');
    expect(saved.onchange).not.toHaveBeenCalled();
    expect(saved.props.value).toEqual({ kind: 'explicit', account: 'go-primary' });

    const auto = render({ value: { kind: 'auto' } });
    auto.change({ view: baseView() });
    expect(select(auto.target)!.value).toBe('auto');
    auto.change({ view: makeView([makeAccount('go-primary')]) });
    expect(select(auto.target)!.value).toBe('auto');
    expect(values(auto.target)).toContain('auto');
    expect(auto.target.textContent).toContain('не заменён');
    expect(auto.onchange).not.toHaveBeenCalled();
  });

  it('stays out of legacy, old-hub, no-profile and gate-off builds', () => {
    const legacy = makeView([
      makeAccount('owner', {
        lifecycle: {
          mode: 'legacy',
          origin: 'legacy',
          polling_machine_id: M1,
          polling_machine_name: 'workstation',
          converted_at: null,
          updated_at: null,
        },
        consumers: [],
      }),
    ]);
    expect(render({ view: legacy }).target.querySelector('select')).toBeNull();
    expect(render({ view: null, unavailable: true }).target.querySelector('select')).toBeNull();
    expect(render({ view: null, loading: true }).target.querySelector('select')).toBeNull();
    expect(render({ view: null }).target.querySelector('select')).toBeNull();
    expect(render({ enabled: false }).target.querySelector('select')).toBeNull();
  });
});
