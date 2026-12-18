import { afterEach, describe, expect, it, vi } from 'vitest';
import { previewRouting } from '#lib/api/client.js';
import { ApiError, NetworkError } from '#lib/api/http.js';
import {
  confirmGoConversion,
  getGoAccounts,
  goAccountsUnavailable,
  previewGoConversion,
  putGoPermissions,
  putGoSelectionSettings,
} from '#lib/go/api.js';
import { withGoIntent } from '#lib/go/intent.js';
import {
  BINDING,
  CONFIRM,
  M1,
  M2,
  PROFILE,
  makePreview,
  makeView,
} from './fixtures.js';

interface Call {
  url: string;
  init: RequestInit;
}

function stubFetch(responses: unknown[] = []): Call[] {
  const calls: Call[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      const body = responses.length > 0 ? responses.shift() : {};
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json', 'X-Server-Time-Ms': String(Date.now()) },
      });
    }),
  );
  return calls;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('go API client', () => {
  it('reads the inventory and writes permissions and turn cost with explicit keys', async () => {
    const calls = stubFetch([
      makeView(),
      { auto_enabled: true, delegates_allowed: false, revision: 3 },
      { turn_cost: 7, revision: 5 },
    ]);

    await getGoAccounts();
    await putGoPermissions(
      'go-primary',
      { auto_enabled: true, delegates_allowed: false, base_revision: 2 },
      'key-perm',
    );
    await putGoSelectionSettings({ turn_cost: 7, base_revision: 4 }, 'key-cost');

    expect(calls.map((call) => [call.init.method, call.url])).toEqual([
      ['GET', '/api/v1/go-accounts'],
      ['PUT', '/api/v1/go-accounts/go-primary/permissions'],
      ['PUT', '/api/v1/go-selection-settings'],
    ]);
    expect(new Headers(calls[0]!.init.headers).get('Idempotency-Key')).toBeNull();
    expect(new Headers(calls[1]!.init.headers).get('Idempotency-Key')).toBe('key-perm');
    expect(JSON.parse(String(calls[1]!.init.body))).toEqual({
      auto_enabled: true,
      delegates_allowed: false,
      base_revision: 2,
    });
    expect(new Headers(calls[2]!.init.headers).get('Idempotency-Key')).toBe('key-cost');
    expect(JSON.parse(String(calls[2]!.init.body))).toEqual({ turn_cost: 7, base_revision: 4 });
  });

  it('previews conversion read-only and confirms with the exact preview and key', async () => {
    const preview = makePreview('owner', 'conversion', {
      expected: {
        polling_machine_id: M1,
        legacy_scopes: [{ machine_id: M1, machine_name: 'workstation', harness: 'pi' }],
        lifecycle_updated_at: '2026-12-17T09:00:00.000Z',
        source_profile_id: PROFILE,
        source_binding_revision: BINDING,
        source_account_revision: 1,
        snapshot_attempt: 7,
        snapshot_hub_started_at: '2026-12-17T09:59:00.000Z',
        launches: [{ harness: 'pi', generation: 2 }],
        permission_revision: 1,
        turn_cost_revision: 4,
      },
    });
    const calls = stubFetch([preview, makeView()]);

    const previewBody = {
      kind: 'conversion' as const,
      account: 'owner',
      polling_machine_id: M1,
      legacy_scopes: [{ machine_id: M1, harness: 'pi' }],
    };
    await previewGoConversion(previewBody);
    const confirmBody = {
      preview_id: preview.preview_id,
      confirmation_id: preview.confirmation_id,
      kind: preview.kind,
      account: preview.account,
      expected: preview.expected,
    };
    await confirmGoConversion(confirmBody, 'key-confirm');

    expect(calls.map((call) => [call.init.method, call.url])).toEqual([
      ['POST', '/api/v1/go-accounts/conversion/preview'],
      ['POST', '/api/v1/go-accounts/conversion/confirm'],
    ]);
    expect(new Headers(calls[0]!.init.headers).get('Idempotency-Key')).toBeNull();
    expect(JSON.parse(String(calls[0]!.init.body))).toEqual(previewBody);
    expect(new Headers(calls[1]!.init.headers).get('Idempotency-Key')).toBe('key-confirm');
    expect(JSON.parse(String(calls[1]!.init.body))).toEqual(confirmBody);
    expect(CONFIRM).toBeTruthy();
    expect(M2).toBeTruthy();
  });

  it('sends route intents as explicit or auto without an account null', async () => {
    const calls = stubFetch([{}, {}, {}]);
    await previewRouting(
      withGoIntent({ task_type: 'bugfix', machine_id: M1 }, { kind: 'auto' }),
    );
    await previewRouting(
      withGoIntent(
        { task_type: 'bugfix', machine_id: M1 },
        { kind: 'explicit', account: 'go-primary' },
      ),
    );
    await previewRouting(
      withGoIntent({ task_type: 'bugfix', machine_id: M1 }, { kind: 'absent' }),
    );

    expect(JSON.parse(String(calls[0]!.init.body)).go_intent).toEqual({ kind: 'auto' });
    expect(JSON.parse(String(calls[0]!.init.body)).go_intent).not.toHaveProperty('account');
    expect(JSON.parse(String(calls[1]!.init.body)).go_intent).toEqual({
      kind: 'explicit',
      account: 'go-primary',
    });
    expect(JSON.parse(String(calls[2]!.init.body))).not.toHaveProperty('go_intent');
  });

  it('recognizes an old hub without go-accounts as unavailable', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify({
            error: {
              code: 'not_found',
              message: 'RAW',
              scope: 'browser',
              retry: 'never',
              correlation_id: 'c1',
            },
          }),
          { status: 404, headers: { 'content-type': 'application/json' } },
        ),
      ),
    );
    let saved: unknown;
    try {
      await getGoAccounts();
    } catch (error) {
      saved = error;
    }
    expect(saved).toBeInstanceOf(ApiError);
    expect(goAccountsUnavailable(saved)).toBe(true);
    expect(
      goAccountsUnavailable(
        new ApiError(405, 'method_not_allowed', 'x', 'browser', 'never', 'c'),
      ),
    ).toBe(true);
    expect(
      goAccountsUnavailable(
        new ApiError(409, 'go_accounts_conflict', 'x', 'browser', 'after_condition', 'c'),
      ),
    ).toBe(false);
    expect(goAccountsUnavailable(new NetworkError('x'))).toBe(false);
  });
});
