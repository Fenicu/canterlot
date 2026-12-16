import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { FakeClock, FakeHub, FakeHubApi, seedMachine } from '../../../testing/fake-hub';
import { MachinesStore, type MachineManagement, type MachineRecord } from '#lib/stores/machines.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

const ERROR = 'npm install: exit status: 1: npm error network request failed';

const state = vi.hoisted(() => ({
  machines: [] as unknown[],
  resync: vi.fn(),
  mergeManagement: vi.fn(),
  putMachineArchive: vi.fn()
}));

vi.mock('$app/navigation', () => ({ goto: vi.fn(async () => undefined) }));
vi.mock('$app/paths', () => ({ resolve: (path: string) => path }));
vi.mock('$app/state', () => ({ page: { url: new URL('https://chat.example.com/machines') } }));
vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  pendingMachines: vi.fn(async () => ({ data: { items: [] } })),
  listJobs: vi.fn(async () => ({ data: { items: [] } })),
  getCloudWindows: vi.fn(async () => ({ data: { items: [], enabled: false } })),
  putMachineArchive: state.putMachineArchive
}));
vi.mock('#lib/api/config.js', () => ({
  loadConfig: vi.fn(async () => ({ machines: { disk_warn_pct: 85, disk_warn_free_gb: 30, disk_critical_free_gb: 10, metrics_stale_after_secs: 90 } }))
}));
vi.mock('#lib/auth/api.js', () => ({ authApi: { methods: async () => ({ password: false, passkey: false }) } }));
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => {
    const items = new Map((state.machines as MachineRecord[]).map((machine) => [machine.id, machine]));
    state.mergeManagement.mockImplementation((id: string, management: MachineManagement) => {
      const item = items.get(id);
      if (!item || (item.management && item.management.revision >= management.revision)) return;
      items.set(id, { ...item, management });
    });
    return {
      machines: {
        items,
        jobs: new Map(),
        jobsEpoch: 0,
        status: 'live',
        mergeJobs() {},
        mergeManagement: state.mergeManagement,
        resync: state.resync
      },
      list: { items: new Map() }
    };
  }
}));

const { default: MachinesScreen } = await import('#lib/screens/machines/MachinesScreen.svelte');

function machine(patch: Partial<MachineRecord>): MachineRecord {
  return seedMachine(new FakeHubApi(new FakeHub()), { name: 'compose', containment: 'container', harnesses: [], ...patch });
}

describe('machines screen: CLI that the container image promises and the worker could not install', () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    Element.prototype.getAnimations = () => [];
    state.resync.mockClear();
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
    expect(state.resync).toHaveBeenCalledWith(true);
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

describe('machines screen: management action while pending', () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    Element.prototype.getAnimations = () => [];
    state.resync.mockClear();
    state.mergeManagement.mockClear();
    state.putMachineArchive.mockReset();
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it('disables duplicate actions with a reason until the archive request finishes', async () => {
    let resolveArchive!: (value: unknown) => void;
    const pending = new Promise((resolve) => { resolveArchive = resolve; });
    state.putMachineArchive.mockImplementationOnce(() => pending);
    const record = machine({
      management: { access: 'active', archived: false, revision: 1, revoke_supported: true },
      missing_harnesses: []
    });
    state.machines = [record];
    instance = mount(MachinesScreen, { target: document.body });
    flushSync();
    await vi.waitFor(() => expect(document.querySelector('.heading h2')?.textContent).toBe('compose'));
    const archive = () =>
      [...document.querySelectorAll('button')].find((node) => node.textContent?.trim() === 'Архивировать машину') as HTMLButtonElement | undefined;

    archive()!.click();
    flushSync();
    expect(state.putMachineArchive).toHaveBeenCalledTimes(1);
    const pendingArchive = archive()!;
    expect(pendingArchive.disabled).toBe(true);
    const reasonId = pendingArchive.getAttribute('aria-describedby');
    expect(reasonId).not.toBeNull();
    expect(document.getElementById(reasonId!)?.textContent).toBe('Выполняю действие…');
    pendingArchive.click();
    pendingArchive.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    flushSync();
    expect(state.putMachineArchive).toHaveBeenCalledTimes(1);

    resolveArchive({ data: { access: 'active', archived: true, revision: 2, revoke_supported: true } });
    await vi.waitFor(() => expect(document.body.textContent).toContain('машина в архиве'));
    expect(state.mergeManagement).toHaveBeenCalledWith(record.id, { access: 'active', archived: true, revision: 2, revoke_supported: true });
    expect(state.putMachineArchive).toHaveBeenCalledTimes(1);
  });
});
