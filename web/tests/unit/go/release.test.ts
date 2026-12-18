import { describe, expect, it } from 'vitest';
import { GO_SUBSCRIPTIONS_ENABLED } from '#lib/release.js';
import { goControlsEnabled } from '#lib/go/release.js';

describe('go release gate', () => {
  it('keeps named Go controls off by default in the released PWA', () => {
    expect(GO_SUBSCRIPTIONS_ENABLED).toBe(false);
    expect(goControlsEnabled()).toBe(false);
    expect(goControlsEnabled(true)).toBe(true);
  });
});
