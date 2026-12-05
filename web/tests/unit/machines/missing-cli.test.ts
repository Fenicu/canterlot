import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { FakeClock, FakeHub, FakeHubApi, seedMachine } from '../../../testing/fake-hub';
import { MachinesStore, type MachineRecord } from '#lib/stores/machines.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

const ERROR = 'npm install: exit status: 1: npm error network request failed';

const state = vi.hoisted(() => ({ machines: [] as unknown[] }));

vi.mock('$app/navigation', () => ({ goto: vi.fn(async () => undefined) }));
vi.mock('$app/paths', () => ({ resolve: (path: string) => path }));
vi.mock('$app/state', () => ({ page: { url: new URL('https://chat.example.com/machines') } }));
vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  pendingMachines: vi.fn(async () => ({ data: { items: [] } })),
  listJobs: vi.fn(async () => ({ data: { items: [] } })),
  getCloudWindows: vi.fn(async () => ({ data: { items: [], enabled: false } }))
}));
vi.mock('#lib/api/config.js', () => ({
  loadConfig: vi.fn(async () => ({ machines: { disk_warn_pct: 85, disk_warn_free_gb: 30, disk_critical_free_gb: 10, metrics_stale_after_secs: 90 } }))
}));
vi.mock('#lib/auth/api.js', () => ({ authApi: { methods: async () => ({ password: false, passkey: false }) } }));
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => ({
    machines: {
      items: new Map((state.machines as MachineRecord[]).map((machine) => [machine.id, machine])),
      jobs: new Map(),
      jobsEpoch: 0,
      status: 'live',
      mergeJobs() {}
    },
    list: { items: new Map() }
  })
}));

const { default: MachinesScreen } = await import('#lib/screens/machines/MachinesScreen.svelte');

function machine(patch: Partial<MachineRecord>): MachineRecord {
  return seedMachine(new FakeHubApi(new FakeHub()), { name: 'compose', containment: 'container', harnesses: [], ...patch });
}

describe('machines screen: CLI that the container image promises and the worker could not install', () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    Element.prototype.getAnimations = () => [];
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  async function show(record: MachineRecord): Promise<void> {
    state.machines = [record];
    instance = mount(MachinesScreen, { target: document.body });
    flushSync();
    await vi.waitFor(() => expect(document.querySelector('.heading h2')?.textContent).toBe('compose'));
  }

  const section = () => document.querySelector('[data-missing-harnesses]');

  it('names every one of them with its error and the way to retry', async () => {
    await show(machine({ missing_harnesses: [{ id: 'codex', title: 'Codex', error: ERROR }, { id: 'pi', title: 'Pi', error: null }] }));
    const rows = [...section()!.querySelectorAll('li')];
    expect(rows).toHaveLength(2);
    expect(rows[0]!.textContent).toContain('Codex');
    expect(rows[0]!.textContent).toContain('не установлен');
    expect(rows[0]!.textContent).toContain(ERROR);
    expect(rows[1]!.textContent).toContain('Pi');
    expect(rows[1]!.textContent).toContain('не установлен');
    expect(section()!.textContent).toContain('перезапустите воркер');
    expect(section()!.querySelector('code')?.textContent).toBe('docker compose restart worker');
  });

  it('says nothing when everything is installed or the hub is older', async () => {
    await show(machine({ missing_harnesses: [] }));
    expect(section()).toBeNull();
    await unmount(instance!);
    instance = undefined;
    document.body.textContent = '';
    await show(machine({}));
    expect(section()).toBeNull();
  });
});

describe('machines store: missing CLIs in a report event', () => {
  it('replaces the list and clears it after a retry succeeded', () => {
    const api = new FakeHubApi(new FakeHub());
    const record = seedMachine(api, { name: 'compose' });
    const store = new MachinesStore({
      connection: {} as ConnectionManager,
      clock: new FakeClock(1),
      api: { snapshot: () => api.machinesSnapshot(), events: async () => ({ events: [], head: '0' }) as never }
    });
    store.applier.applySnapshot({ items: [record] }, '1');
    const report = (missing: unknown) =>
      store.applier.applyEvents([{ event: { kind: 'machine_report_updated', payload: { machine_id: record.id, worker_version: '1', capabilities: [], limits_ok: true, ...(missing === undefined ? {} : { missing_harnesses: missing }) } } }] as never);
    report([{ id: 'codex', title: 'Codex', error: ERROR }]);
    expect(store.items.get(record.id)!.missing_harnesses).toEqual([{ id: 'codex', title: 'Codex', error: ERROR }]);
    report([]);
    expect(store.items.get(record.id)!.missing_harnesses).toEqual([]);
    // Событие старого хаба поля не несёт.
    report(undefined);
    expect(store.items.get(record.id)!.missing_harnesses).toEqual([]);
  });
});
