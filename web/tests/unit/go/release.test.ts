import { describe, expect, it } from 'vitest';
import { GO_SUBSCRIPTIONS_ENABLED } from '#lib/release.js';
import { goControlsEnabled } from '#lib/go/release.js';

describe('go release gate', () => {
  it('enables named Go controls by default in the released PWA', () => {
    expect(GO_SUBSCRIPTIONS_ENABLED).toBe(true);
    expect(goControlsEnabled()).toBe(true);
    expect(goControlsEnabled(false)).toBe(false);
  });
});
