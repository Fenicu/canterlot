import { describe, expect, it, vi } from 'vitest';
import { FakeClock, FakeHub, FakeHubApi, seedMachine } from '../../../testing/fake-hub';
import { MachinesStore } from '#lib/stores/machines.svelte.js';
import type { ConnectionManager } from '#lib/sync/connection.js';

const OTHER = '01a1b3b9-0000-7000-8000-00000000cc02';

function report(machineId: string) {
  return {
    event: {
      kind: 'machine_report_updated',
      payload: {
        machine_id: machineId,
        worker_version: '2.0.0',
        capabilities: ['todo_v1'],
        limits_ok: true,
        missing_harnesses: [],
      },
    },
  } as never;
}

function setup() {
  const api = new FakeHubApi(new FakeHub());
  const machine = seedMachine(api, { name: 'machine-b' });
  const resync = vi.fn();
  const store = new MachinesStore({
    connection: {
      subscribe: () => ({ release() {}, resync, status: 'live', cursor: '0' }),
    } as unknown as ConnectionManager,
    clock: new FakeClock(1),
    api: {
      snapshot: () => api.machinesSnapshot(),
      events: async () => ({ events: [], head: '0' }) as never,
    },
  });
  store.applier.applySnapshot({ items: [machine] }, '1');
  store.open();
  return { store, resync, machine };
}

describe('machines store: machine_report_updated', () => {
  it('takes the few report fields and reloads the full snapshot for the catalog', () => {
    const { store, resync, machine } = setup();
    store.applier.applyEvents([report(machine.id)]);
    expect(store.items.get(machine.id)).toMatchObject({
      worker_version: '2.0.0',
      capabilities: ['todo_v1'],
    });
    expect(resync).toHaveBeenCalledTimes(1);
  });

  it('reloads the snapshot even for a machine this client has not seen', () => {
    const { store, resync } = setup();
    store.applier.applyEvents([report(OTHER)]);
    expect(resync).toHaveBeenCalledTimes(1);
    expect(store.unknownKinds).toBe(0);
  });

  it('keeps_the_opencode_go_missing_warning_from_the_machine_snapshot', () => {
    const api = new FakeHubApi(new FakeHub());
    const machine = seedMachine(api, { name: 'opencode-box', warnings: ['opencode_go_missing'] });
    const store = new MachinesStore({
      connection: {} as ConnectionManager,
      clock: new FakeClock(1),
      api: { snapshot: () => api.machinesSnapshot(), events: async () => ({ events: [], head: '0' }) as never },
    });
    store.applier.applySnapshot({ items: [machine] }, '1');
    expect(store.items.get(machine.id)?.warnings).toContain('opencode_go_missing');
    // Снимок после переподключения/перезагрузки приносит тот же признак с сервера.
    store.applier.applySnapshot({ items: [{ ...machine, warnings: ['opencode_go_missing'] }] }, '2');
    expect(store.items.get(machine.id)?.warnings).toContain('opencode_go_missing');
  });
});
