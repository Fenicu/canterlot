import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import ComposeUpdate from '#lib/screens/settings/ComposeUpdate.svelte';

describe('settings/compose update notice', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  function show(deployment: 'compose' | 'installer' | 'manual'): void {
    instance = mount(ComposeUpdate, { target: document.body, props: { deployment, current: '1.2.2' } });
    flushSync();
  }

  function want(version: string): void {
    const input = document.querySelector<HTMLInputElement>('input')!;
    input.value = version;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
  }

  const command = () => document.querySelector('[data-update-command]')?.textContent ?? '';
  const copy = () => [...document.querySelectorAll('button')].find((button) => button.textContent?.includes('Копировать'))!;

  it('update_notice_compose_shows_commands', () => {
    show('compose');
    want('v1.3.0');
    const text = command();
    expect(text).toContain('V=1.3.0\n');
    expect(text).toContain('https://github.com/Fenicu/canterlot/releases/download/v$V');
    // Прежние файлы сохраняются под действующей версией и не перезаписываются повтором.
    expect(text).toContain('[ -f "$f.1.2.2.prev" ] ||');
    const order = ['.prev', 'curl ', 'sha256sum ', 'docker compose pull', 'docker compose stop hub worker', 'docker compose up -d'].map((step) => text.indexOf(step));
    expect(order.every((at, index) => at >= 0 && (index === 0 || at > order[index - 1]!))).toBe(true);
    expect(text).not.toContain('.env');
    expect(copy().disabled).toBe(false);
  });

  it('puts nothing but a release number into the commands', () => {
    show('compose');
    expect(command()).toContain('V=X.Y.Z\n');
    expect(copy().disabled).toBe(true);
    want('1.3.0; rm -rf ~');
    expect(command()).not.toContain('rm -rf');
    expect(command()).toContain('V=X.Y.Z\n');
    expect(copy().disabled).toBe(true);
  });

  it('keeps the active installation visible when the new hub no longer advertises a release', () => {
    instance = mount(ComposeUpdate, { target: document.body, props: {
      deployment: 'compose', current: '1.3.0', updates: {
        current: '1.3.0', check: 'on', running_sessions: 0, latest: null,
        updater: { available: true, current: {
          schema: 1, id: 'existing', from: '1.2.2', target: '1.3.0', state: 'verifying',
          sticky_no_restore: false, started_at: '2026-12-01T00:00:00Z', steps: []
        } }
      }
    } });
    flushSync();
    expect(document.querySelector('[data-run]')?.textContent).toContain('контрольные суммы');
    expect(document.querySelector('[data-update-command]')).toBeNull();
  });

  it('stays away from other deployments', () => {
    for (const deployment of ['installer', 'manual'] as const) {
      show(deployment);
      expect(document.body.textContent?.trim()).toBe('');
      void unmount(instance!);
      instance = undefined;
    }
  });
});
