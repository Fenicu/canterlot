import { describe, expect, it } from 'vitest';
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits, type LimitWindow } from '#lib/stores/limits.js';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, type LimitDisplay } from '#lib/limits/api.js';
import { buildOverview, cardWindows } from '#lib/limits/subscriptions.js';
import type { ProviderBillingView } from '#lib/screens/settings/providerBilling.js';

const NOW = Date.parse('2026-12-03T10:00:00Z');
const HOUR = 3_600_000;
const iso = (offset: number) => new Date(NOW + offset).toISOString();

function win(used: number, resetIn: number, opts: { age?: number; exhaustsIn?: number } = {}): LimitWindow {
  return {
    used_permille: used,
    resets_at: iso(resetIn),
    observed_at: iso(-(opts.age ?? 60_000)),
    forecast: opts.exhaustsIn === undefined ? null : { rate_permille_per_hour: 10, exhausts_at: iso(opts.exhaustsIn), before_reset: true }
  };
}
const row = (provider: string, extra: Partial<ProviderLimits>): ProviderLimits => ({ provider, weekly_reserve_active: false, ...extra });
const billing = (days: Record<string, number>): ProviderBillingView => ({
  timezone: 'UTC',
  today: '2026-12-03',
  providers: Object.entries(days).map(([provider, left]) => ({ provider, label: provider, pay_day: 5, next_payment_on: '2026-12-05', days_left: left }))
});
function build(limits: ProviderLimits[], opts: { billing?: ProviderBillingView; display?: Partial<LimitDisplay> } = {}) {
  return buildOverview({
    registry: BUILTIN_SUBSCRIPTIONS,
    limits,
    billing: opts.billing ?? null,
    thresholds: DEFAULT_LIMIT_THRESHOLDS,
    display: { ...DEFAULT_DISPLAY, ...opts.display },
    now: NOW
  });
}
const OLD = 3 * HOUR;

describe('tight window and tone', () => {
  it('takes the smallest remaining, ties broken by the nearest reset', () => {
    const [pair] = build([row('opencode', { five_hour: win(300, 3 * HOUR), weekly: win(300, 80 * HOUR), monthly: win(100, 600 * HOUR) })]).pairs;
    expect(pair!.tight?.id).toBe('five_hour');
  });

  it('warns below the yellow threshold or by forecast, danger below the red one', () => {
    const tone = (window: LimitWindow) => build([row('claude', { weekly: window })]).pairs[0]!.tone;
    expect(tone(win(500, 50 * HOUR))).toBe('normal');
    expect(tone(win(850, 50 * HOUR))).toBe('warning');
    expect(tone(win(300, 50 * HOUR, { exhaustsIn: 31 * HOUR }))).toBe('warning');
    expect(tone(win(970, 50 * HOUR, { exhaustsIn: HOUR }))).toBe('danger');
  });

  it('keeps the reserve and estimated marks', () => {
    const [pair] = build([row('claude', { weekly: win(500, HOUR), weekly_reserve_active: true, data_confidence: 'estimated' })]).pairs;
    expect(pair).toMatchObject({ reserve: true, estimated: true });
  });
});

describe('freshness and absence', () => {
  it('a stale window loses its percent, tone and forecast and is not tight', () => {
    const [pair] = build([row('claude', { five_hour: win(990, HOUR, { age: OLD, exhaustsIn: HOUR }), weekly: win(200, 50 * HOUR) })]).pairs;
    expect(pair!.tight?.id).toBe('weekly');
    expect(pair!.windows.find((w) => w.id === 'five_hour')).toMatchObject({ state: 'stale', meter: { text: 'устарело', tone: 'normal', forecast: null } });
    expect(pair!.notes).toEqual([]);
  });

  it('a pair with only stale windows stays in the list but leaves the main screen', () => {
    const view = build([row('claude', { weekly: win(200, HOUR, { age: OLD }) })]);
    expect(view.pairs[0]).toMatchObject({ hasData: false, stale: true, tight: null });
    expect(view.main).toEqual([]);
  });

  it('tells an absent window from an unknown one', () => {
    const state = (extra: Partial<ProviderLimits>) => build([row('codex', extra)]).pairs[0]!.windows.find((w) => w.id === 'five_hour')!.state;
    expect(state({ weekly: win(100, HOUR), five_hour_absent: true })).toBe('absent');
    expect(state({ weekly: win(100, HOUR) })).toBe('unknown');
  });

  it('shows the Fable window and counts it for the tight one', () => {
    const [pair] = build([row('claude', { weekly: win(100, 50 * HOUR), weekly_fable: win(600, 50 * HOUR) })]).pairs;
    expect(pair!.tight).toMatchObject({ id: 'weekly_fable', short: 'Fable' });
  });

  it('a fresh monthly window alone is data and sets the update time', () => {
    const view = build([row('kimi', { monthly: win(30, 600 * HOUR) })]);
    expect(view.main.map((p) => p.id)).toEqual(['kimi']);
    expect(view.updatedAt).toBe(NOW - 60_000);
  });
});

describe('pairs, order and visibility', () => {
  it('keeps two accounts of one subscription, owner first, and bills once', () => {
    const view = build(
      [row('opencode', { account: 'b-opencode', weekly: win(100, HOUR) }), row('opencode', { weekly: win(200, HOUR) })],
      { billing: billing({ opencode: 2 }) }
    );
    expect(view.pairs.map((p) => [p.key, p.name])).toEqual([['opencode', 'OpenCode Go · owner'], ['opencode@b-opencode', 'OpenCode Go · b-opencode']]);
    expect(view.pairs.map((p) => p.payment !== null)).toEqual([true, false]);
    expect(view.pairs.flatMap((p) => p.notes).filter((n) => n.kind === 'payment')).toHaveLength(1);
  });

  it('follows the order of the owner, not urgency, and drops hidden ones from the main screen', () => {
    const view = build(
      [row('claude', { weekly: win(990, HOUR) }), row('codex', { weekly: win(100, HOUR) }), row('kimi', { monthly: win(100, HOUR) })],
      { display: { order: ['kimi', 'codex', 'claude'], hidden: ['codex'] } }
    );
    expect(view.main.map((p) => p.id)).toEqual(['kimi', 'claude']);
    expect(view.pairs.map((p) => p.id)).toEqual(['kimi', 'codex', 'claude']);
  });

  it('never shows providers outside the registry', () => {
    const view = build([row('pi', { weekly: win(990, HOUR, { exhaustsIn: 1000 }) })]);
    expect(view.pairs).toEqual([]);
    expect(view.note).toBeNull();
  });
});

describe('notes', () => {
  const everything = row('codex', {
    weekly: win(300, 80 * HOUR, { exhaustsIn: 31 * HOUR }),
    credential_expires_at: iso(48 * HOUR),
    credits: { reset_count: 1, resets: [{ title: null, expires_at: iso(100 * HOUR) }], observed_at: iso(0) }
  });

  it('orders forecast, payment, login, credits', () => {
    const view = build([everything], { billing: billing({ codex: 2 }), display: { notes: { ...DEFAULT_DISPLAY.notes, credits: { enabled: true } } } });
    expect(view.pairs[0]!.notes.map((n) => n.kind)).toEqual(['forecast', 'payment', 'login', 'credits']);
    expect(view.note?.text).toBe('ChatGPT: кончится через 31 ч');
  });

  it('respects the day settings and switches', () => {
    const notes = { payment: { enabled: true, days: 1 }, login: { enabled: false, days: 7 }, credits: { enabled: false } };
    const view = build([everything], { billing: billing({ codex: 2 }), display: { notes } });
    expect(view.pairs[0]!.notes.map((n) => n.kind)).toEqual(['forecast']);
  });

  it('keeps disabled credits, logins and the payment for the sheet', () => {
    const [pair] = build([everything], { billing: billing({ codex: 20 }) }).pairs;
    expect(pair!.notes.map((n) => n.kind)).toEqual(['forecast', 'login']);
    expect(pair!.credits).toHaveLength(1);
    expect(pair!.credentials).toHaveLength(1);
    expect(pair!.payment?.text).toBe('через 20 дн., 5 декабря');
  });

  it('a due payment of a subscription without data is the note while it has no icon', () => {
    for (const limits of [[], [row('kimi', { monthly: win(1, HOUR, { age: OLD }) })]]) {
      const view = build(limits, { billing: billing({ kimi: 2 }) });
      expect(view.main).toEqual([]);
      expect(view.note?.text).toBe('Kimi: оплата через 2 дн.');
      expect(view.orphanNotes.map((n) => n.subscription)).toEqual(['kimi']);
    }
  });

  it('a hidden subscription gives no note', () => {
    expect(build([], { billing: billing({ kimi: 0 }), display: { hidden: ['kimi'] } }).note).toBeNull();
  });
});

describe('display names', () => {
  const due = { billing: billing({ claude: 2 }) };
  const claude = (extra: Partial<ProviderLimits> = {}) => row('claude', { plan: 'Claude Max 20x', weekly: win(990, 2 * HOUR), ...extra });

  it('names the pair, the line and the notes after the plan, then after the owner', () => {
    const detected = build([claude()], due);
    expect(detected.pairs[0]!.name).toBe('Claude Max 20x');
    expect(detected.note?.text).toBe('Claude Max 20x: оплата через 2 дн.');

    const owned = build([claude()], { ...due, display: { names: { claude: 'Claude Ultra' } } });
    expect(owned.pairs[0]!.name).toBe('Claude Ultra');
    expect(owned.note?.text).toBe('Claude Ultra: оплата через 2 дн.');
    expect(build([claude()], { display: { names: { claude: 'Claude Ultra' } } }).summary?.text).toBe('Claude Ultra: осталось 1% · сброс через 2ч');
  });

  it('takes the plan of each account row and keeps the account suffix', () => {
    const view = build(
      [row('codex', { plan: 'ChatGPT Plus', weekly: win(100, HOUR) }), row('codex', { account: 'b-codex', plan: 'ChatGPT Pro', weekly: win(100, HOUR), credential_expires_at: iso(48 * HOUR) })],
      {}
    );
    expect(view.pairs.map((p) => p.name)).toEqual(['ChatGPT Plus · owner', 'ChatGPT Pro · b-codex']);
    expect(view.pairs[1]!.credentials[0]!.text).toContain('Вход ChatGPT Pro · b-codex ');
    expect(view.note?.text).toContain('ChatGPT Pro · b-codex: вход заканчивается');
  });

  it('keeps the credits note whole when the owner name has a colon', () => {
    const credits = { reset_count: 1, resets: [], observed_at: iso(0) };
    const [pair] = build([row('codex', { weekly: win(100, HOUR), credits })], {
      display: { names: { codex: 'Работа: Codex' }, notes: { ...DEFAULT_DISPLAY.notes, credits: { enabled: true } } }
    }).pairs;
    expect(pair!.notes[0]).toMatchObject({ text: 'Работа: Codex: сбросы лимитов 1', brief: 'сбросы лимитов 1' });
  });
});

describe('line and cards', () => {
  it('says all is well and names the subscription closest to its end', () => {
    const view = build([row('claude', { weekly: win(100, 90 * HOUR) }), row('kimi', { five_hour: win(280, HOUR + 40 * 60_000) })]);
    expect(view.summary).toEqual({ text: 'Лимиты в норме · ближе всех Kimi, сброс через 1ч40м', tone: 'normal' });
  });

  it('does not claim all is well while a window is low', () => {
    const view = build([row('claude', { weekly: win(990, 2 * HOUR) })]);
    expect(view.summary).toEqual({ text: 'Claude Max: осталось 1% · сброс через 2ч', tone: 'danger' });
  });

  it('a card takes two windows and always includes the tight one', () => {
    const [pair] = build([row('opencode', { five_hour: win(0, HOUR), weekly: win(100, HOUR), monthly: win(900, HOUR) })]).pairs;
    expect(cardWindows(pair!).map((w) => w.id)).toEqual(['five_hour', 'monthly']);
  });
});
