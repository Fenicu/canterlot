import { describe, expect, it } from 'vitest';
import { DEFAULT_LIMIT_THRESHOLDS, type LimitWindow, type ProviderLimits, type ProviderStatus } from '#lib/stores/limits.js';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY } from '#lib/limits/api.js';
import { buildOverview } from '#lib/limits/subscriptions.js';
import { GO_MISSING_HINT, goMissingMachines } from '#lib/limits/warnings.js';

const NOW = Date.parse('2026-12-03T10:00:00Z');
const HOUR = 3_600_000;
const iso = (offset: number) => new Date(NOW + offset).toISOString();

function win(used: number): LimitWindow {
  return { used_permille: used, resets_at: iso(20 * HOUR), observed_at: iso(-60_000) };
}

function status(extra: Partial<ProviderStatus> = {}): ProviderStatus {
  return {
    level: 'ok',
    description: 'All services operational',
    components: [],
    incidents: [],
    url: 'https://opencode.ai/status',
    fetched_at: iso(-60_000),
    changed_at: iso(-60_000),
    stale: false,
    ...extra,
  };
}

const consoleOutage = status({
  console: {
    level: 'major_outage',
    description: 'Elevated error rates',
    incidents: [{ name: 'Elevated error rates on Console API', url: null }],
  },
});

const row = (provider: string, extra: Partial<ProviderLimits> = {}): ProviderLimits => ({
  provider,
  weekly_reserve_active: false,
  weekly: win(100),
  ...extra,
});

function build(limits: ProviderLimits[], machines: Iterable<{ id: string; name: string; warnings?: string[] }> = []) {
  return buildOverview({
    registry: BUILTIN_SUBSCRIPTIONS,
    limits,
    billing: null,
    thresholds: DEFAULT_LIMIT_THRESHOLDS,
    display: DEFAULT_DISPLAY,
    now: NOW,
    machines,
  });
}

describe('limits warnings for Console API and missing OpenCode Go', () => {
  it('collects only machines whose accepted catalogue lost all opencode-go models', () => {
    const lost = goMissingMachines([
      { id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] },
      { id: 'm2', name: 'machine-b', warnings: ['metrics_stale'] },
      { id: 'm3', name: 'machine-c', warnings: ['opencode_go_missing'] },
      { id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] },
    ]);
    expect(lost.map((item) => [item.machine_id, item.machine_name])).toEqual([
      ['m1', 'machine-a'],
      ['m3', 'machine-c'],
    ]);
    expect(lost[0]!.text).toBe('OpenCode Go пропал из каталога машины machine-a');
    expect(GO_MISSING_HINT).not.toMatch(/вход|подписк|оплат|тариф/i);
  });

  it('surfaces console warning and machine-specific Go loss separately', () => {
    const view = build([row('opencode', { status: consoleOutage })], [
      { id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] },
      { id: 'm2', name: 'machine-b', warnings: [] },
    ]);
    expect(view.pairs[0]!.consoleStatus).toMatchObject({ text: 'Сбой Console API', tone: 'danger' });
    expect(view.pairs[0]!.catalogWarnings.map((item) => item.machine_name)).toEqual(['machine-a']);
    expect(view.warnings.map((item) => [item.kind, item.text, item.tone])).toEqual([
      ['console', 'OpenCode Go: Сбой Console API', 'danger'],
      ['catalog', 'OpenCode Go пропал из каталога машины machine-a', 'warning'],
    ]);
    expect(view.warnings[0]!.detail).toContain('Elevated error rates');
  });

  it('keeps the local warning discoverable even when the provider has no limit row', () => {
    const view = build([], [{ id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] }]);
    expect(view.pairs).toEqual([]);
    expect(view.warnings).toMatchObject([
      {
        kind: 'catalog',
        subscription: 'opencode',
        text: 'OpenCode Go пропал из каталога машины machine-a',
        hint: GO_MISSING_HINT,
      },
    ]);
  });

  it('does not turn a console outage into a generation outage or invent warnings', () => {
    const view = build([row('opencode', { status: consoleOutage })]);
    expect(view.pairs[0]!.status).toBeNull();
    expect(view.pairs[0]!.consoleStatus?.text).toBe('Сбой Console API');
    expect(build([row('opencode', { status: status() })]).warnings).toEqual([]);
    expect(build([row('claude', { status: consoleOutage })]).warnings).toEqual([]);
  });

  it('deduplicates provider-wide warnings across accounts and consumes one-shot machine iterables', () => {
    const machines = (function* () {
      yield { id: 'm1', name: 'machine-a', warnings: ['opencode_go_missing'] };
    })();
    const view = build(
      [
        row('opencode', { status: consoleOutage }),
        row('opencode', { account: 'b-opencode', status: consoleOutage }),
      ],
      machines,
    );
    expect(view.pairs).toHaveLength(2);
    expect(view.pairs.map((pair) => pair.catalogWarnings.length)).toEqual([1, 0]);
    expect(view.warnings.map((item) => item.kind)).toEqual(['console', 'catalog']);
  });
});
