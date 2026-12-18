import { afterEach, describe, expect, it, vi } from 'vitest';
import { createConversation } from '#lib/api/client.js';
import { withGoIntent } from '#lib/go/intent.js';
import { M1, MODEL } from './fixtures.js';

interface Call {
  url: string;
  init: RequestInit;
}

function stubFetch(): Call[] {
  const calls: Call[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      return new Response(JSON.stringify({ conversation_id: '00000000-0000-4000-8000-000000000901' }), {
        status: 201,
        headers: {
          'content-type': 'application/json',
          'X-Server-Time-Ms': String(Date.now())
        }
      });
    })
  );
  return calls;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('real createConversation client with Go intent', () => {
  const base = {
    machine_id: M1,
    workdir: '/srv/demo',
    harness: 'opencode',
    model: MODEL,
    effort: 'high',
    start: true
  } as const;

  it('serializes absent, explicit and auto exactly, with and without a route', async () => {
    const calls = stubFetch();
    await createConversation(withGoIntent({ ...base }, { kind: 'absent' }), 'key-absent');
    await createConversation(
      withGoIntent({ ...base }, { kind: 'explicit', account: 'go-primary' }),
      'key-explicit'
    );
    await createConversation(
      withGoIntent(
        {
          machine_id: M1,
          workdir: '/srv/demo',
          route: { task_type: 'bugfix', level: 'medium' },
          start: true
        },
        { kind: 'auto' }
      ),
      'key-route'
    );

    expect(calls).toHaveLength(3);
    for (const call of calls) {
      expect(call.url).toBe('/api/v1/conversations');
      expect(call.init.method).toBe('POST');
    }
    expect(new Headers(calls[0]!.init.headers).get('Idempotency-Key')).toBe('key-absent');
    const absent = JSON.parse(String(calls[0]!.init.body)) as Record<string, unknown>;
    expect('go_intent' in absent).toBe(false);
    expect(absent.start).toBe(true);

    expect(new Headers(calls[1]!.init.headers).get('Idempotency-Key')).toBe('key-explicit');
    expect(JSON.parse(String(calls[1]!.init.body))).toMatchObject({
      go_intent: { kind: 'explicit', account: 'go-primary' },
      start: true
    });

    const routed = JSON.parse(String(calls[2]!.init.body)) as Record<string, unknown>;
    expect(routed).toMatchObject({
      machine_id: M1,
      workdir: '/srv/demo',
      route: { task_type: 'bugfix', level: 'medium' },
      go_intent: { kind: 'auto' },
      start: true
    });
    expect(JSON.stringify(routed.go_intent)).not.toContain('account');
    expect(JSON.stringify(routed.go_intent)).not.toContain('null');
    for (const key of ['harness', 'model', 'effort']) expect(key in routed).toBe(false);
  });

  it('keeps the exact route body distinct from the direct body under different keys', async () => {
    const calls = stubFetch();
    await createConversation(
      withGoIntent({ ...base }, { kind: 'explicit', account: 'go-primary' }),
      'key-direct'
    );
    await createConversation(
      withGoIntent(
        { machine_id: M1, workdir: '/srv/demo', route: { task_type: 'bugfix' }, start: true },
        { kind: 'explicit', account: 'go-primary' }
      ),
      'key-route'
    );
    const bodies = calls.map((call) => JSON.parse(String(call.init.body)) as Record<string, unknown>);
    expect(bodies[0]).toHaveProperty('harness', 'opencode');
    expect(bodies[0]).not.toHaveProperty('route');
    expect(bodies[1]).toHaveProperty('route');
    expect(bodies[1]).not.toHaveProperty('harness');
    expect(bodies[0]!.go_intent).toEqual(bodies[1]!.go_intent);
  });
});
