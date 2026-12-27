import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import { GO_NOW, goLimits, retainedPi } from '../../../testing/fake-hub/go-limits.js';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY } from '#lib/limits/registry.js';
import { buildOverview, limitsSheet } from '#lib/limits/subscriptions.js';
import { currentBlocks } from '#lib/screens/limits/model.js';
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from '#lib/stores/limits.js';
import LimitsCards from '#lib/limits/LimitsCards.svelte';
import SubscriptionSheet from '#lib/limits/SubscriptionSheet.svelte';
import { page } from '../stubs/app-state.svelte.js';

vi.mock('#lib/api/client.js', () => ({ refreshLimits: async () => ({}) }));

const main = goLimits('main', 'opencode');
const secondary = goLimits('secondary', 'pi');
const target = document.createElement('div');
let instance: ReturnType<typeof mount>;

function overview(...limits: ProviderLimits[]) {
  return buildOverview({
    registry: BUILTIN_SUBSCRIPTIONS, display: DEFAULT_DISPLAY, thresholds: DEFAULT_LIMIT_THRESHOLDS,
    now: GO_NOW, limits, billing: null
  });
}

function cards(...rows: ProviderLimits[]) {
  const onopen = vi.fn();
  instance = mount(LimitsCards, { target, props: { pairs: overview(...rows).main, orphans: [], onopen } });
  flushSync();
  return onopen;
}

function sheet(row: ProviderLimits) {
  const view = (item: ProviderLimits) => limitsSheet(overview(main, item), 'opencode@secondary');
  const props = $state({ ...view(row), onclose: vi.fn() });
  instance = mount(SubscriptionSheet, { target, props });
  flushSync();
  return (next: ProviderLimits) => {
    Object.assign(props, view(next));
    flushSync();
  };
}

beforeEach(() => {
  document.body.replaceChildren(target);
  page.state = { sheet: 'limits' };
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () { this.open = false; };
});

afterEach(async () => {
  await unmount(instance);
  page.state = {};
  target.remove();
});

describe('Go subscription cards', () => {
  it('opens the exact account and keeps typed readings separate from compatibility data', () => {
    const onopen = cards(retainedPi(), { ...main, weekly: { used_permille: 990, resets_at: null, observed_at: '2026-11-15T11:59:00Z' } });
    const buttons = target.querySelectorAll('button');
    expect(buttons).toHaveLength(2);
    expect(buttons[0]!.textContent).toContain('OpenCode');
    expect(buttons[1]!.textContent).toContain('Pi');
    expect([...buttons[0]!.querySelectorAll('b')].map(node => node.textContent)).toEqual(['87%', '53%', '31%']);
    buttons[1]!.click();
    expect(onopen).toHaveBeenCalledWith('opencode@secondary');
  });

  it('identifies percentages as remaining and distinguishes a missing source from a first reading', () => {
    const empty = { observed_at: null, age_seconds: null, five_hour: null, weekly: null, monthly: null };
    cards(main, goLimits('secondary', 'pi', { ...empty, source_available: false }), goLimits('other', 'pi', empty));
    expect(target.querySelector('[data-pair="opencode@main"]')!.textContent).toContain('Остаток');
    expect(target.querySelector('[data-pair="opencode@secondary"]')!.textContent).toContain('Источник лимитов недоступен');
    expect(target.querySelector('[data-pair="opencode@other"]')!.textContent).toContain('Замеров пока нет');
  });

  it('separates reported consumers from permission to start a model', () => {
    sheet(secondary);
    expect(target.textContent).toContain('Pi');
    expect(target.textContent).not.toContain('OpenCode');
    expect(target.querySelector('select, [data-go-picker]')).toBeNull();
    expect(target.textContent).toContain('Доступ к запуску проверяется отдельно');
  });

  it('labels retained percentages as earlier readings even before the deadline', () => {
    const row = goLimits('secondary', 'pi', {
      last_good_retained: true, last_failure: 'rate_limited', last_failure_at: '2026-11-15T11:59:45Z'
    });
    sheet(row);
    expect(target.textContent).toContain('слишком частые опросы');
    expect(target.textContent).toContain('Сохранён последний замер');
    expect(target.querySelector('[data-window="weekly"]')!.textContent).toContain('было 53%');
    expect(currentBlocks([row], GO_NOW, DEFAULT_LIMIT_THRESHOLDS)[0]!.windows[1]!.value).toBe('было 53%');
  });

  it('ends a pending refresh on a new failure without changing the last good measurement', async () => {
    const update = sheet(retainedPi());
    const refresh = target.querySelector<HTMLButtonElement>('[aria-label="Обновить лимиты"]')!;
    refresh.click();
    await tick();
    update(retainedPi());
    expect(refresh.getAttribute('aria-disabled')).toBe('true');
    const next = retainedPi();
    next.subscription!.last_failure_at = '2026-11-15T12:00:00Z';
    update(next);
    expect(target.textContent).toContain('некорректный ответ');
    expect(target.textContent).toContain('срок сброса истёк');
    expect(refresh.hasAttribute('aria-disabled')).toBe(false);
  });
});
