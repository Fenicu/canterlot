import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import CurrentLimits from '#lib/screens/limits/CurrentLimits.svelte';
import LimitsWarnings from '#lib/limits/LimitsWarnings.svelte';
import type { WarningView } from '#lib/limits/subscriptions.js';
import { currentBlocks } from '#lib/screens/limits/model.js';
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from '#lib/stores/limits.js';

const NOW = Date.parse('2026-12-03T10:00:00Z');
const observed = new Date(NOW - 60_000).toISOString();
const row: ProviderLimits = {
  provider: 'opencode',
  weekly_reserve_active: false,
  weekly: { used_permille: 100, resets_at: new Date(NOW + 20 * 3_600_000).toISOString(), observed_at: observed },
  status: {
    level: 'ok',
    description: 'All services operational',
    components: [],
    incidents: [],
    url: 'https://opencode.ai/status',
    fetched_at: observed,
    changed_at: observed,
    stale: false,
    console: {
      level: 'major_outage',
      description: 'Elevated error rates',
      incidents: [{ name: 'Elevated error rates on Console API', url: null }],
    },
  },
};

let mounted: ReturnType<typeof mount>[] = [];

afterEach(async () => {
  for (const item of mounted) await unmount(item);
  mounted = [];
  document.body.textContent = '';
});

describe('limits warnings UI', () => {
  it('current_limits_show_console_incident_and_machine_specific_go_loss', () => {
    const blocks = currentBlocks([row], NOW, DEFAULT_LIMIT_THRESHOLDS, [
      { id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] },
    ]);
    mounted.push(mount(CurrentLimits, { target: document.body, props: { blocks } }));
    flushSync();
    const text = document.body.textContent ?? '';
    expect(text).toContain('Сбой Console API');
    expect(text).toContain('OpenCode Go пропал из каталога машины machine-a');
    expect(document.querySelector('[data-console-status]')).not.toBeNull();
    expect(document.querySelector('[data-catalog-warning]')).not.toBeNull();
  });

  it('compact_strip_indicator_names_the_warning_and_opens_details', () => {
    const warnings: WarningView[] = [
      {
        key: 'console:opencode',
        subscription: 'opencode',
        pairKey: 'opencode',
        kind: 'console',
        text: 'OpenCode Go: Сбой Console API',
        detail: 'Elevated error rates',
        tone: 'danger',
        url: 'https://opencode.ai/status',
        incidents: [{ name: 'Elevated error rates on Console API', url: null }],
      },
      {
        key: 'catalog:m1',
        subscription: 'opencode',
        kind: 'catalog',
        text: 'OpenCode Go пропал из каталога машины machine-a',
        detail: '',
        hint: 'Проверьте каталог моделей OpenCode и настройку провайдеров на машине.',
        tone: 'warning',
      },
    ];
    const onopen = vi.fn();
    mounted.push(mount(LimitsWarnings, { target: document.body, props: { warnings, onopen } }));
    flushSync();
    const button = document.querySelector<HTMLButtonElement>('[data-limits-warnings]')!;
    expect(button.textContent).toContain('Сбой Console API');
    expect(button.getAttribute('aria-label')).toContain('OpenCode Go пропал из каталога машины machine-a');
    button.click();
    expect(onopen).toHaveBeenCalledTimes(1);
  });
});
