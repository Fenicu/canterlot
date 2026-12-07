import { describe, expect, it, vi } from 'vitest';
import { loadLazy, UPDATE_CHECK_EVENT } from '#lib/pwa/lazy.js';

describe('pwa/lazy', () => {
  it('assigns a loaded chunk and asks for an update check only after a failure', async () => {
    const assign = vi.fn();
    let checks = 0;
    const check = () => {
      checks += 1;
    };
    window.addEventListener(UPDATE_CHECK_EVENT, check);

    await loadLazy(async () => ({ default: 'panel' }), assign);
    expect(assign).toHaveBeenCalledWith('panel');
    expect(checks).toBe(0);

    await loadLazy(async () => {
      throw new Error('old chunk is gone');
    }, assign);
    expect(assign).toHaveBeenCalledTimes(1);
    expect(checks).toBe(1);

    window.removeEventListener(UPDATE_CHECK_EVENT, check);
  });
});
