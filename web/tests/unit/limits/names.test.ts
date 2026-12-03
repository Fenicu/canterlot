import { afterEach, describe, expect, it, vi } from 'vitest';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, putLimitDisplay, type LimitDisplay } from '#lib/limits/api.js';
import { setName } from '#lib/limits/display.js';
import { detectedName, displayName, subscriptionPlan } from '#lib/limits/names.js';
import type { ProviderLimits } from '#lib/stores/limits.js';

const claude = BUILTIN_SUBSCRIPTIONS[0]!;
const row = (provider: string, plan: string | null, account?: string): ProviderLimits =>
  ({ provider, plan, ...(account ? { account } : {}), weekly_reserve_active: false });

afterEach(() => { vi.unstubAllGlobals(); });

describe('display name of a subscription', () => {
  it('prefers the owner name, then the plan, then the registry label', () => {
    expect(displayName(claude, { claude: 'Claude Ultra' }, 'Claude Max 20x')).toBe('Claude Ultra');
    expect(displayName(claude, {}, 'Claude Max 20x')).toBe('Claude Max 20x');
    expect(displayName(claude, {}, null)).toBe('Claude Max');
    expect(displayName(claude, undefined)).toBe('Claude Max');
  });

  it('ignores a blank owner name and trims a padded one', () => {
    expect(displayName(claude, { claude: '   ' }, 'Claude Max 20x')).toBe('Claude Max 20x');
    expect(displayName(claude, { claude: '  Claude Ultra ' }, null)).toBe('Claude Ultra');
  });

  it('names what was detected without the owner name', () => {
    expect(detectedName(claude, 'Claude Max 20x')).toBe('Claude Max 20x');
    expect(detectedName(claude, null)).toBe('Claude Max');
  });

  it('takes the plan of the default account for the subscription as a whole', () => {
    const rows = [row('codex', 'ChatGPT Pro', 'b-codex'), row('codex', 'ChatGPT Plus'), row('claude', 'Claude Max 20x')];
    expect(subscriptionPlan(rows, 'codex')).toBe('ChatGPT Plus');
    expect(subscriptionPlan(rows, 'kimi')).toBeNull();
  });
});

describe('owner name in the settings', () => {
  const named: LimitDisplay = { ...DEFAULT_DISPLAY, names: { codex: 'Work' } };

  it('stores a trimmed name and keeps the others', () => {
    expect(setName(named, 'claude', '  Claude Ultra ').names).toEqual({ codex: 'Work', claude: 'Claude Ultra' });
  });

  it('omits the key when the field is saved empty', () => {
    expect(setName(named, 'codex', '  ').names).toEqual({});
    expect(setName(named, 'codex', '').names).not.toHaveProperty('codex');
  });

  it('always sends names in the PUT body', async () => {
    const sent: unknown[] = [];
    vi.stubGlobal('fetch', vi.fn(async (_url: unknown, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return new Response(JSON.stringify(DEFAULT_DISPLAY), { status: 200, headers: { 'Content-Type': 'application/json' } });
    }));
    const bare: Partial<LimitDisplay> = { ...DEFAULT_DISPLAY };
    delete bare.names;
    await putLimitDisplay(bare as LimitDisplay, 'a');
    await putLimitDisplay(named, 'b');
    expect(sent).toEqual([{ ...bare, names: {} }, named]);
  });
});
