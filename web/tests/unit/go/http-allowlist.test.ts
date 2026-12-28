import { afterEach, describe, expect, it, vi } from 'vitest';
import { http } from '#lib/api/http.js';
import { confirmGoConversion } from '#lib/go/api.js';
import { makePreview } from './fixtures.js';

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
      return new Response('{}', {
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

describe('HTTP POST idempotency allowlist', () => {
  const allowed = [
    '/api/v1/limits/refresh',
    '/api/v1/search',
    '/api/v1/routing-policy/preview',
    '/api/v1/schedules/preview',
    '/api/v1/schedules/native-auto-preview',
    '/api/v1/conversations/go-native-auto/preview',
    '/api/v1/limit-sources/preview',
    '/api/v1/machines/m-1/opencode-catalog/preview',
    '/api/v1/go-accounts/conversion/preview',
  ];

  it('exempts exactly the known read-only POST routes without a key', async () => {
    const calls = stubFetch();
    for (const path of allowed) await http('POST', path, { probe: true });
    expect(calls.map((call) => call.url)).toEqual(allowed);
    for (const call of calls) {
      expect(new Headers(call.init.headers).get('Idempotency-Key')).toBeNull();
    }
  });

  it('does not exempt unknown lookalikes, nested paths or mutations without a key', async () => {
    const calls = stubFetch();
    const blocked = [
      '/api/v1/unknown/preview',
      '/api/v1/schedules/native-auto-preview/extra',
      '/api/v1/conversations/go-native-auto',
      '/api/v1/go-accounts/conversion/preview/extra',
      '/api/v1/go-accounts/conversion/preview/nested/preview',
      '/api/v1/routing-policy/preview-extra',
      '/api/v1/limits/refresh-extra',
      '/api/v1/machines/m-1/opencode-catalog/preview/extra',
      '/api/v1/go-accounts/conversion/confirm',
      '/api/v1/go-accounts/go-primary/permissions',
    ];
    for (const path of blocked) {
      await expect(http('POST', path, { probe: true }), path).rejects.toThrow(/idempotencyKey/);
    }
    expect(calls).toEqual([]);

    const preview = makePreview('owner', 'conversion');
    await confirmGoConversion(
      {
        preview_id: preview.preview_id,
        confirmation_id: preview.confirmation_id,
        kind: preview.kind,
        account: preview.account,
        expected: preview.expected,
      },
      'key-confirm',
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]!.url).toBe('/api/v1/go-accounts/conversion/confirm');
    expect(new Headers(calls[0]!.init.headers).get('Idempotency-Key')).toBe('key-confirm');
  });
});
