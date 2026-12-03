import { beforeEach, describe, expect, it } from 'vitest';
import { FakeHub, FakeHubApi } from '../../../testing/fake-hub';
import { FakeLimitDisplayError } from '../../../testing/fake-hub/api';
import { DEFAULT_DISPLAY, type LimitDisplay } from '#lib/limits/registry.js';

let api: FakeHubApi;

function body(patch: Partial<LimitDisplay> = {}): LimitDisplay {
  return structuredClone({ ...DEFAULT_DISPLAY, ...patch });
}

/** Отказ FakeHub в форме хаба: статус, код и поле, если оно есть. */
function refusal(input: unknown, field?: string): void {
  let caught: unknown;
  try {
    api.putLimitDisplay(input, 'key');
  } catch (error) {
    caught = error;
  }
  expect(caught).toBeInstanceOf(FakeLimitDisplayError);
  const error = caught as FakeLimitDisplayError;
  expect(error.status).toBe(400);
  expect(error.code).toBe('invalid_request');
  if (field === undefined) expect(error.details).toBeUndefined();
  else expect(error.details).toEqual({ field });
}

beforeEach(() => {
  api = new FakeHubApi(new FakeHub());
});

describe('fake hub: PUT /limit-display', () => {
  it('saves the whole object and answers normalised', () => {
    const saved = api.putLimitDisplay(body({ order: ['kimi'] }), 'key');
    expect(saved.order).toEqual(['kimi', 'claude', 'codex', 'opencode']);
    expect(api.limitDisplayView()).toEqual(saved);
  });

  it('accepts the ends of both day ranges', () => {
    for (const [payment, login] of [[1, 1], [31, 30]]) {
      const saved = api.putLimitDisplay(
        body({ notes: { ...DEFAULT_DISPLAY.notes, payment: { enabled: true, days: payment! }, login: { enabled: true, days: login! } } }),
        'key'
      );
      expect(saved.notes.payment.days).toBe(payment);
      expect(saved.notes.login.days).toBe(login);
    }
  });

  it('needs an idempotency key', () => {
    let caught: unknown;
    try {
      api.putLimitDisplay(body(), null);
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(FakeLimitDisplayError);
    expect((caught as FakeLimitDisplayError).details).toBeUndefined();
  });

  it('refuses unknown and missing top-level properties without details', () => {
    refusal({ ...body(), extra: true });
    const missing = body() as Partial<LimitDisplay>;
    delete missing.hidden;
    refusal(missing);
    refusal({ ...body(), view: 'table' });
    refusal(null);
    refusal([]);
    refusal('icons');
  });

  it('refuses unknown and missing note properties without details', () => {
    refusal(body({ notes: { ...DEFAULT_DISPLAY.notes, extra: { enabled: true } } as never }));
    refusal(body({ notes: { ...DEFAULT_DISPLAY.notes, credits: { enabled: false, days: 1 } as never } }));
    refusal(body({ notes: { payment: DEFAULT_DISPLAY.notes.payment, login: DEFAULT_DISPLAY.notes.login } as never }));
  });

  it('keeps stored names without the field, replaces them with a map and clears them with {}', () => {
    expect(api.putLimitDisplay(body({ names: { claude: ' Claude Ultra ' } }), 'key').names).toEqual({ claude: 'Claude Ultra' });
    const old: Partial<LimitDisplay> = body({ view: 'cards' });
    delete old.names;
    expect(api.putLimitDisplay(old, 'key')).toMatchObject({ view: 'cards', names: { claude: 'Claude Ultra' } });
    expect(api.putLimitDisplay(body({ names: {} }), 'key').names).toEqual({});
  });

  it('refuses a name of an unknown subscription, an empty, a too long or a control one', () => {
    refusal(body({ names: { gone: 'Gone' } }), 'names');
    refusal(body({ names: { claude: '  ' } }), 'names');
    refusal(body({ names: { claude: 'x'.repeat(41) } }), 'names');
    refusal(body({ names: { claude: 'Claude\u0007Ultra' } }), 'names');
    refusal(body({ names: { claude: 1 } as never }));
  });

  it('names an unknown subscription in order or hidden', () => {
    refusal(body({ order: ['claude', 'gone'] }), 'order');
    refusal(body({ hidden: ['gone'] }), 'hidden');
  });

  it('names out-of-range days at both ends of both ranges', () => {
    const days = (payment: number, login: number) =>
      body({ notes: { ...DEFAULT_DISPLAY.notes, payment: { enabled: true, days: payment }, login: { enabled: true, days: login } } });
    refusal(days(0, 7), 'notes.payment.days');
    refusal(days(32, 7), 'notes.payment.days');
    refusal(days(3, 0), 'notes.login.days');
    refusal(days(3, 31), 'notes.login.days');
  });

  it('normalises on read: drops unknown ids, keeps order and appends missing ones', () => {
    api.limitDisplay = {
      ...DEFAULT_DISPLAY,
      order: ['kimi', 'gone', 'kimi', 'claude'],
      hidden: ['gone', 'codex', 'codex']
    };
    expect(api.limitDisplayView()).toMatchObject({
      order: ['kimi', 'claude', 'codex', 'opencode'],
      hidden: ['codex']
    });
  });
});
