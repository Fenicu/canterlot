import { describe, expect, it } from 'vitest';
import {
  goBlockerText,
  goEvidenceText,
  goPollFailureText,
  goPollSummary,
  goRefusalText,
  goStatusText,
} from '#lib/go/text.js';
import {
  goConversionCanConfirm,
  goConversionConfirmBody,
  goConversionKind,
  goConversionPreviewBody,
  goErrorText,
  goViewSignature,
} from '#lib/go/conversion.js';
import { ApiError, NetworkError } from '#lib/api/http.js';
import {
  M1,
  makeAccount,
  makeBlocker,
  makeConsumer,
  makePreview,
  makeView,
} from './fixtures.js';

describe('go account texts', () => {
  it('maps statuses, evidence and blockers to Russian without raw payloads', () => {
    expect(goStatusText('ready')).toBe('Готова');
    expect(goStatusText('conflicted')).toBe('Конфликт');
    expect(goStatusText('missing')).toBe('Нет данных');
    expect(goStatusText('stale')).toBe('Устарела');
    expect(goStatusText('weird')).toBe('Состояние неизвестно');

    expect(goEvidenceText('trial')).toContain('Пробный опрос');
    expect(goEvidenceText('published')).toBe('Опубликована');
    expect(goEvidenceText('none')).toBe('Нет подтверждения');

    for (const code of [
      'source_conflict',
      'source_not_ready',
      'source_missing',
      'polling_machine_conflict',
      'polling_machine_missing',
      'polling_machine_mismatch',
      'catalog_missing',
      'source_mismatch',
      'catalog_stale',
      'legacy_scope_conflict',
      'legacy_source_conflict',
      'pair_not_named',
      'snapshot_missing',
      'snapshot_stale',
      'legacy_scopes_mismatch',
      'legacy_scopes_missing',
      'already_named',
      'lifecycle_conflict',
      'owner_account_conversion_required',
      'poll_in_flight',
      'legacy_source_missing',
      'turn_in_flight',
      'command_in_flight',
      'input_in_flight',
      'schedule_in_flight',
    ]) {
      const text = goBlockerText(code);
      expect(text.length, code).toBeGreaterThan(8);
      expect(text, code).not.toContain(code);
      expect(text, code).not.toBe('RAW_SERVER_BLOCKER');
    }
    const unknown = goBlockerText('new_server_blocker');
    expect(unknown).not.toContain('new_server_blocker');
    expect(unknown).toContain('препятств');
  });

  it('maps refusal codes and keeps numeric details readable', () => {
    expect(goRefusalText('delegates_not_allowed')).toContain('делегат');
    expect(goRefusalText('not_auto_eligible')).toContain('Авто');
    expect(goRefusalText('parallel_busy:2/3')).toContain('2');
    expect(goRefusalText('parallel_busy:2/3')).toContain('3');
    expect(goRefusalText('window_status:weekly:rate_limited')).toContain('неделя');
    expect(goRefusalText('window_status:weekly:rate_limited')).toContain('огранич');
    expect(goRefusalText('over_threshold:five_hour')).toContain('5');
    expect(goRefusalText('forecast_blocked:monthly')).toContain('месяц');
    expect(goRefusalText('score_not_positive')).toContain('запас');
    expect(goRefusalText('unknown_future_refusal')).not.toContain('unknown_future_refusal');
    expect(goRefusalText(null)).toBe('');
  });

  it('describes trial, published, last-good, fresh and missing snapshots with time', () => {
    const start = new Date(2026, 11, 17, 9, 57, 0);
    const now = start.getTime() + 180_000;
    const consumerPi = makeConsumer({ harness: 'pi', machine_name: 'workstation' });
    const trial = makeAccount('owner', {
      evidence: 'trial',
      consumers: [makeConsumer({ harness: 'opencode' }), consumerPi],
      poll: {
        started_at: start.toISOString(),
        fetched_at: new Date(start.getTime() + 60_000).toISOString(),
        received_at: new Date(start.getTime() + 90_000).toISOString(),
        age_seconds: 180,
        last_failure_at: null,
        last_failure: null,
        retry_after_seconds: null,
        in_flight: false,
        last_good_retained: false,
      },
    });
    const fresh = goPollSummary(trial, now);
    expect(fresh.evidence).toContain('Пробный опрос');
    expect(fresh.freshness).toBe('fresh');
    expect(fresh.freshnessText).toContain('Свежий');
    expect(fresh.poller).toBe('workstation');
    expect(fresh.consumers).toEqual(['workstation · OpenCode', 'workstation · Pi']);
    expect(fresh.lastGood).toContain('09:57');
    expect(fresh.lastGood).toContain('3 мин');
    expect(fresh.times).toHaveLength(3);
    expect(fresh.times[0]).toContain('Начало опроса');

    const failedAt = new Date(start.getTime() + 120_000);
    const retained = makeAccount('go-primary', {
      poll: {
        started_at: start.toISOString(),
        fetched_at: new Date(start.getTime() + 60_000).toISOString(),
        received_at: new Date(start.getTime() + 90_000).toISOString(),
        age_seconds: 180,
        last_failure_at: failedAt.toISOString(),
        last_failure: 'unauthorized',
        retry_after_seconds: 600,
        in_flight: false,
        last_good_retained: true,
      },
    });
    const lastGood = goPollSummary(retained, now);
    expect(lastGood.evidence).toBe('Опубликована');
    expect(lastGood.freshness).toBe('stale');
    expect(lastGood.lastGood).toContain('сохранён');
    expect(lastGood.failure).toContain('ключ не принят');
    expect(lastGood.failure).toContain('09:59');
    expect(lastGood.failure).toContain('повтор не раньше');
    expect(lastGood.freshnessText).not.toContain('Свежий');

    const old = makeAccount('go-primary', {
      poll: {
        started_at: start.toISOString(),
        fetched_at: null,
        received_at: null,
        age_seconds: 600,
        last_failure_at: null,
        last_failure: null,
        retry_after_seconds: null,
        in_flight: false,
        last_good_retained: false,
      },
    });
    expect(goPollSummary(old, now).freshness).toBe('stale');

    const missing = makeAccount('go-primary');
    const none = goPollSummary(missing, now);
    expect(none.freshness).toBe('missing');
    expect(none.freshnessText).toContain('нет');
    expect(none.lastGood).toBeNull();
    expect(goPollFailureText('access_not_confirmed')).toContain('403');
  });

  it('does not call a snapshot fresh when server blockers say stale or missing', () => {
    const start = new Date(2026, 11, 17, 9, 57, 0);
    const now = start.getTime() + 180_000;
    const freshPoll = {
      started_at: start.toISOString(),
      fetched_at: new Date(start.getTime() + 60_000).toISOString(),
      received_at: new Date(start.getTime() + 90_000).toISOString(),
      age_seconds: 180,
      last_failure_at: null,
      last_failure: null,
      retry_after_seconds: null,
      in_flight: false,
      last_good_retained: false,
    };
    for (const code of ['snapshot_stale', 'snapshot_missing']) {
      const account = makeAccount('go-primary', {
        blockers: [makeBlocker(code)],
        poll: freshPoll,
      });
      const summary = goPollSummary(account, now);
      expect(summary.freshness, code).not.toBe('fresh');
      expect(summary.freshnessText, code).not.toContain('Свежий');
    }
  });

  it('never calls unknown or unhandled account status ready', () => {
    expect(goRefusalText('account_status:unknown')).not.toContain('готова');
    expect(goRefusalText('account_status:error')).not.toContain('готова');
    expect(goRefusalText('account_status:unexpected')).not.toContain('готова');
    expect(goRefusalText('account_status:ready')).toContain('готова');
  });
});

describe('go conversion helpers', () => {
  const legacy = makeAccount('owner', {
    status: 'conflicted',
    lifecycle: {
      mode: 'legacy',
      origin: 'legacy',
      polling_machine_id: M1,
      polling_machine_name: 'workstation',
      converted_at: null,
      updated_at: '2026-12-17T09:00:00.000Z',
    },
    legacy_scopes: [
      { machine_id: M1, machine_name: 'workstation', harness: 'opencode' },
      { machine_id: M1, machine_name: 'workstation', harness: 'pi' },
    ],
  });

  it('separates fresh registration, legacy conversion and an already named pair', () => {
    expect(goConversionKind(legacy)).toBe('conversion');
    expect(goConversionKind(makeAccount('go-new'))).toBeNull();
    expect(
      goConversionKind(
        makeAccount('go-new', {
          lifecycle: {
            mode: 'legacy',
            origin: null,
            polling_machine_id: M1,
            polling_machine_name: 'workstation',
            converted_at: null,
            updated_at: null,
          },
        }),
      ),
    ).toBe('fresh');
  });

  it('offers recovery only for the rolled back fresh pair without legacy scopes', () => {
    const pair = makeAccount('secondary', {
      lifecycle: { ...legacy.lifecycle, origin: 'fresh', polling_machine_id: null },
    });
    expect(goConversionPreviewBody(pair, M1)).toEqual({
      kind: 'recovery', account: 'secondary', polling_machine_id: M1,
    });
    expect(goConversionKind({ ...pair, legacy_scopes: legacy.legacy_scopes })).toBe('conversion');
  });

  it('sends exact scopes for conversion and omits them for fresh', () => {
    expect(goConversionPreviewBody(legacy, M1)).toEqual({
      kind: 'conversion',
      account: 'owner',
      polling_machine_id: M1,
      legacy_scopes: [
        { machine_id: M1, harness: 'opencode' },
        { machine_id: M1, harness: 'pi' },
      ],
    });
    const fresh = makeAccount('go-new', {
      lifecycle: {
        mode: 'legacy',
        origin: null,
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: null,
        updated_at: null,
      },
    });
    const freshBody = goConversionPreviewBody(fresh, M1);
    expect(freshBody).toEqual({
      kind: 'fresh',
      account: 'go-new',
      polling_machine_id: M1,
    });
    expect('legacy_scopes' in freshBody).toBe(false);
  });

  it('confirms exactly the expected preview and only without blockers', () => {
    const preview = makePreview('owner', 'conversion');
    const body = goConversionConfirmBody(preview);
    expect(body).toEqual({
      preview_id: preview.preview_id,
      confirmation_id: preview.confirmation_id,
      kind: preview.kind,
      account: preview.account,
      expected: preview.expected,
    });
    expect(body.expected).not.toBe(preview.expected);
    expect(goConversionCanConfirm(preview)).toBe(true);
    expect(
      goConversionCanConfirm(
        makePreview('owner', 'conversion', {
          status: 'conflicted',
          blockers: [makeBlocker('source_conflict')],
        }),
      ),
    ).toBe(false);
  });

  it('changes the view signature on any authoritative update', () => {
    const before = makeView([makeAccount('go-primary')]);
    const after = makeView([
      makeAccount('go-primary', {
        permissions: { auto_enabled: true, delegates_allowed: false, revision: 2 },
      }),
    ]);
    expect(goViewSignature(before)).toBe(goViewSignature(structuredClone(before)));
    expect(goViewSignature(after)).not.toBe(goViewSignature(before));
  });

  it('turns HTTP and network failures into Russian without raw payloads', () => {
    const conflict = new ApiError(
      409,
      'go_accounts_conflict',
      'RAW_MESSAGE',
      'browser',
      'after_condition',
      'c',
      { detail: 'secret-internal' },
    );
    expect(goErrorText(conflict, 'fallback')).toContain('изменились');
    expect(goErrorText(conflict, 'fallback')).not.toContain('RAW_MESSAGE');
    expect(goErrorText(conflict, 'fallback')).not.toContain('secret-internal');
    expect(goErrorText(new NetworkError('timeout'), 'fallback')).toContain('Связь');
    expect(goErrorText(new Error('RAW'), 'fallback')).toBe('fallback');
    expect(
      goErrorText(
        new ApiError(403, 'capability_missing', 'RAW', 'browser', 'never', 'c'),
        'fallback',
      ),
    ).toContain('недоступно');
  });
});
