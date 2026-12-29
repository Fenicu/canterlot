import { afterEach, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import { getGoAccounts } from '#lib/go/accounts.js';
import MainLimits from '#lib/limits/MainLimits.svelte';
import { DEFAULT_DISPLAY } from '#lib/limits/registry.js';
import { limitDisplay } from '#lib/limits/store.svelte.js';
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from '#lib/stores/limits.js';
import type { LimitsHistoryChange, ListStore } from '#lib/stores/list.svelte.js';
import { makeView, trialAccount } from '../go/fixtures.js';

vi.mock('#lib/go/accounts.js', () => ({ getGoAccounts: vi.fn() }));
vi.mock('#lib/stores/providerBilling.svelte.js', () => ({ providerBilling: { view: null }, refreshProviderBilling: vi.fn() }));
vi.mock('#lib/limits/store.svelte.js', async () => ({
  ...await vi.importActual('#lib/limits/store.svelte.js'), loadLimitDisplay: vi.fn()
}));

const at = '2026-01-01T10:00:00Z';
const now = Date.parse(at);
const target = document.createElement('div');
const row = (provider: string, used: number): ProviderLimits => ({
  provider, weekly: { used_permille: used, observed_at: at, resets_at: null }, weekly_reserve_active: false
});
const providers = [row('codex', 10), row('opencode', 1000)];
const readings = [trialAccount('main', 1000, at), trialAccount('secondary', 620, at)];
let instance: ReturnType<typeof mount>;

async function show(limits = providers) {
  limitDisplay.loaded = true;
  let notify: (change: LimitsHistoryChange) => void;
  const list: Pick<ListStore, 'onLimitsHistoryChanged'> = {
    onLimitsHistoryChanged(fn) { notify = fn; return () => {}; }
  };
  const props = { providers: limits, list, thresholds: DEFAULT_LIMIT_THRESHOLDS, now };
  instance = mount(MainLimits, { target, props });
  flushSync();
  await tick();
  await tick();
  return () => notify({ kind: 'snapshot' });
}

function rings() {
  return [...target.querySelectorAll('button[data-pair]')].map(button =>
    [button.getAttribute('data-pair'), button.querySelector('b')?.textContent]);
}

afterEach(async () => {
  await unmount(instance);
  limitDisplay.display = DEFAULT_DISPLAY;
  vi.resetAllMocks();
});

it('shows separate trial rings on Sessions even when the ordinary OpenCode counter is empty', async () => {
  vi.mocked(getGoAccounts).mockResolvedValue({ data: makeView(readings), status: 200, headers: new Headers() });
  await show();
  expect(rings()).toEqual([['codex', '99%'], ['opencode@main', '0%'], ['opencode@secondary', '38%']]);
  expect(target.textContent).toContain('main');
  expect(target.textContent).toContain('secondary');
  expect(target.querySelector('[data-pair="opencode@secondary"]')?.getAttribute('aria-label')).toContain('пробный');
  expect(providers).toHaveLength(2);
});

it('keeps ordinary limits when the extra reading fails', async () => {
  vi.mocked(getGoAccounts).mockRejectedValue(new Error('offline'));
  await show();
  expect(rings()).toEqual([['codex', '99%'], ['opencode', '0%']]);
});

it('respects hidden OpenCode without requesting Go settings', async () => {
  limitDisplay.display = { ...DEFAULT_DISPLAY, hidden: ['opencode'] };
  await show();
  expect(rings()).toEqual([['codex', '99%']]);
  expect(getGoAccounts).not.toHaveBeenCalled();
});

it('drops trials on a new snapshot and never overrides a published balance', async () => {
  const active = { ...row('opencode', 250), account: 'main' };
  const named = trialAccount('registered', 300, at);
  named.lifecycle.mode = 'named';
  vi.mocked(getGoAccounts)
    .mockResolvedValueOnce({ data: makeView([...readings, named]), status: 200, headers: new Headers() })
    .mockResolvedValueOnce({ data: makeView([]), status: 200, headers: new Headers() });
  const snapshot = await show([active]);
  expect(rings()).toEqual([['opencode@main', '75%'], ['opencode@secondary', '38%']]);
  snapshot();
  flushSync();
  await tick();
  expect(rings()).toEqual([['opencode@main', '75%']]);
  expect(getGoAccounts).toHaveBeenCalledTimes(2);
});

it('keeps the ordinary counter when trial measurements have expired', async () => {
  const old = trialAccount('other', 1000, '2025-12-30T10:00:00Z');
  vi.mocked(getGoAccounts).mockResolvedValue({ data: makeView([old]), status: 200, headers: new Headers() });
  await show();
  expect(rings()).toEqual([['codex', '99%'], ['opencode', '0%']]);
});
