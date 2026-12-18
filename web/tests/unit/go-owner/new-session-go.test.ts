import 'fake-indexeddb/auto';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { components } from '#lib/api/generated/openapi.js';
import { ApiError } from '#lib/api/http.js';
import { closeOpenJournals, OpJournal, type JournalEnv, type Op } from '#lib/ops/journal.js';
import { NewSessionModel } from '#lib/screens/sessions/newSessionModel.js';
import { openDb, purgeAllStores } from '#lib/storage/idb.js';
import type { MachineRecord, MachinesStore } from '#lib/stores/machines.svelte.js';
import { MODEL, M1 } from './fixtures.js';

vi.mock('#lib/api/client.js', () => ({
  recentWorkdirs: vi.fn(async () => ({ data: { workdirs: [] } }))
}));

const config = {
  defaults: { crunch_resume_text: 'продолжи с места остановки' }
} as components['schemas']['ConfigView'];

function machine(): MachineRecord {
  return {
    id: M1,
    name: 'workstation',
    availability: 'ready',
    os: 'linux',
    warnings: [],
    metrics: null,
    capabilities: ['pilot_v1'],
    allowed_roots: ['/srv'],
    harnesses: [
      {
        id: 'opencode',
        title: 'OpenCode',
        provider: 'opencode',
        models: [{ id: MODEL, title: 'DeepSeek V4.1 Flash', efforts: ['medium', 'high'] }],
        permission_modes: ['owner', 'bypass']
      }
    ]
  };
}

function store(): MachinesStore {
  return { items: new Map([[M1, machine()]]) } as unknown as MachinesStore;
}

function ready(model: NewSessionModel): void {
  model.machineId = M1;
  model.workdir = '/srv/demo';
  model.harness = 'opencode';
  model.model = MODEL;
  model.effort = 'high';
  model.permission = 'bypass';
}

function choice(model: NewSessionModel, value: unknown): void {
  (model as unknown as { goChoice: unknown }).goChoice = value;
}

function recordingOps() {
  const bodies: Record<string, unknown>[] = [];
  const keys: string[] = [];
  const journal = {
    begin: vi.fn(async (kind: string, body: Record<string, unknown>, opts: { key: string }) => {
      bodies.push(body);
      keys.push(opts.key);
      return { key: opts.key, kind, body, state: 'saving', attempts: 0, createdAt: 0 };
    }),
    run: vi.fn(async (op: { state: string; result?: unknown }) => {
      op.state = 'committed';
      op.result = { conversation_id: 'conv-1' };
    })
  } as unknown as OpJournal;
  return { journal, bodies, keys };
}

describe('sessions/new Go intent payloads', () => {
  it('omits go_intent for the legacy choice and keeps start true in a direct create', async () => {
    const { journal, bodies } = recordingOps();
    const model = new NewSessionModel(store(), config, journal);
    ready(model);
    await model.submit();
    expect(bodies[0]).toMatchObject({
      machine_id: M1,
      workdir: '/srv/demo',
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
      start: true
    });
    expect('go_intent' in bodies[0]!).toBe(false);
  });

  it('sends explicit and auto exactly, never account null, in direct creation', async () => {
    const explicit = recordingOps();
    const direct = new NewSessionModel(store(), config, explicit.journal);
    ready(direct);
    choice(direct, { kind: 'explicit', account: 'go-primary' });
    await direct.submit();
    expect(explicit.bodies[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });
    expect(explicit.bodies[0]!.start).toBe(true);

    const auto = recordingOps();
    const automatic = new NewSessionModel(store(), config, auto.journal);
    ready(automatic);
    choice(automatic, { kind: 'auto' });
    await automatic.submit();
    expect(auto.bodies[0]!.go_intent).toEqual({ kind: 'auto' });
    expect(JSON.stringify(auto.bodies[0]!.go_intent)).not.toContain('account');
  });

  it('sends top-level go_intent for a routed create without harness, model or effort', async () => {
    const { journal, bodies } = recordingOps();
    const model = new NewSessionModel(store(), config, journal);
    ready(model);
    model.harness = 'auto';
    model.taskType = 'bugfix';
    model.level = 'medium';
    choice(model, { kind: 'explicit', account: 'go-primary' });
    await model.submit();
    expect(bodies[0]).toMatchObject({
      machine_id: M1,
      workdir: '/srv/demo',
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });
    for (const key of ['harness', 'model', 'effort', 'go_account']) {
      expect(key in bodies[0]!).toBe(false);
    }
  });

  it('gets a new key after a refusal when the Go choice changes, and keeps the old key for the refused request', async () => {
    const bodies: Record<string, unknown>[] = [];
    const keys: string[] = [];
    let attempts = 0;
    const journal = {
      begin: vi.fn(async (kind: string, body: Record<string, unknown>, opts: { key: string }) => {
        bodies.push(body);
        keys.push(opts.key);
        return { key: opts.key, kind, body, state: 'saving', attempts: 2, createdAt: 0 };
      }),
      run: vi.fn(async (op: Op) => {
        attempts += 1;
        if (attempts === 1) {
          op.state = 'refused';
          throw new ApiError(
            422,
            'no_executor_available',
            'Нет доступного исполнителя',
            'browser',
            'never',
            'c1',
            { candidates: [] }
          );
        }
        op.state = 'committed';
        op.result = { conversation_id: 'conv-2' };
      })
    } as unknown as OpJournal;
    const model = new NewSessionModel(store(), config, journal);
    ready(model);
    choice(model, { kind: 'explicit', account: 'go-primary' });
    await expect(model.submit()).rejects.toBeInstanceOf(ApiError);
    expect(keys).toHaveLength(1);

    // Владелец меняет выбор и повторяет: это новое намерение, а не конфликт ключа.
    choice(model, { kind: 'auto' });
    await model.submit();
    expect(keys).toHaveLength(2);
    expect(keys[1]).not.toBe(keys[0]);
    expect(bodies[0]!.go_intent).toEqual({ kind: 'explicit', account: 'go-primary' });
    expect(bodies[1]!.go_intent).toEqual({ kind: 'auto' });
  });

  it('keeps the exact Go intent in an uncertain retry until the hub commits', async () => {
    closeOpenJournals();
    await purgeAllStores();
    const db = await openDb('go-owner-uncertain');
    let online = false;
    const scheduled = new Set<() => void>();
    const env: JournalEnv = {
      now: () => 0,
      online: () => online,
      authExpired: () => false,
      schedule: (fn) => {
        scheduled.add(fn);
        return () => scheduled.delete(fn);
      }
    };
    const sent: { key: string; body: Record<string, unknown> }[] = [];
    const journal = new OpJournal(
      db,
      async (op) => {
        sent.push({ key: op.key, body: op.body as Record<string, unknown> });
        return { conversation_id: 'conv-retry' };
      },
      env
    );
    const model = new NewSessionModel(store(), config, journal);
    ready(model);
    choice(model, { kind: 'explicit', account: 'go-pi' });
    const pending = model.submit();
    await vi.waitFor(() => {
      const op = [...journal.ops.values()][0];
      expect(op?.state).toBe('unknown');
    });
    const op = [...journal.ops.values()][0]!;
    expect(op.body).toMatchObject({
      go_intent: { kind: 'explicit', account: 'go-pi' },
      start: true
    });
    expect(sent).toEqual([]);

    online = true;
    for (const fn of [...scheduled]) {
      scheduled.delete(fn);
      fn();
    }
    await expect(pending).resolves.toEqual({ conversationId: 'conv-retry' });
    expect(sent).toHaveLength(1);
    expect(sent[0]!.key).toBe(op.key);
    expect(sent[0]!.body.go_intent).toEqual({ kind: 'explicit', account: 'go-pi' });
  });

  afterEach(() => closeOpenJournals());
});
