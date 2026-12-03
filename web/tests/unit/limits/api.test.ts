import { afterEach, describe, expect, it, vi } from 'vitest';
import { BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, fetchLimitDisplay, fetchSubscriptions } from '#lib/limits/api.js';
import { moveSubscription, orderedSubscriptions, setHidden } from '#lib/limits/display.js';
import { providerLabel } from '#lib/format/labels.js';
import { setRegistry } from '#lib/limits/registry.js';

function reply(status: number, body: unknown): void {
  vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })));
}
const missing = { error: { code: 'not_found', message: 'Not found', scope: 'hub_db', retry: 'never', correlation_id: 'c' } };

afterEach(() => { vi.unstubAllGlobals(); setRegistry(BUILTIN_SUBSCRIPTIONS); });

describe('older hub', () => {
  it('answers 404: the built-in registry and default display are used', async () => {
    reply(404, missing);
    expect(await fetchSubscriptions()).toEqual(BUILTIN_SUBSCRIPTIONS);
    expect(await fetchLimitDisplay()).toEqual(DEFAULT_DISPLAY);
  });

  it('other failures are not mistaken for it', async () => {
    reply(500, { error: { ...missing.error, code: 'internal' } });
    await expect(fetchLimitDisplay()).rejects.toThrow();
  });
});

describe('display settings', () => {
  it('orders by the setting and appends subscriptions it does not name', () => {
    const ids = orderedSubscriptions(BUILTIN_SUBSCRIPTIONS, { ...DEFAULT_DISPLAY, order: ['kimi', 'gone', 'claude'] }).map((s) => s.id);
    expect(ids).toEqual(['kimi', 'claude', 'codex', 'opencode']);
  });

  it('moves within bounds and writes the full order', () => {
    const moved = moveSubscription(BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, 'kimi', -1);
    expect(moved.order).toEqual(['claude', 'codex', 'kimi', 'opencode']);
    expect(moveSubscription(BUILTIN_SUBSCRIPTIONS, DEFAULT_DISPLAY, 'claude', -1).order).toEqual(DEFAULT_DISPLAY.order);
  });

  it('hides and shows a subscription', () => {
    const hidden = setHidden(DEFAULT_DISPLAY, 'codex', true);
    expect(hidden.hidden).toEqual(['codex']);
    expect(setHidden(hidden, 'codex', false).hidden).toEqual([]);
  });

  it('has icons and the agreed notes by default', () => {
    expect(DEFAULT_DISPLAY).toEqual({
      view: 'icons',
      order: ['claude', 'codex', 'opencode', 'kimi'],
      hidden: [],
      notes: { payment: { enabled: true, days: 3 }, login: { enabled: true, days: 7 }, credits: { enabled: false } },
      names: {}
    });
  });
});

describe('labels', () => {
  it('come from the registry', () => {
    setRegistry([{ ...BUILTIN_SUBSCRIPTIONS[0]!, short_label: 'Claude Pro' }]);
    expect(providerLabel('claude')).toBe('Claude Pro');
    expect(providerLabel('pi')).toBe('Pi');
  });
});
