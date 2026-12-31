import type { Page, Route } from '@playwright/test';
import type { FakeHub } from './hub';
import { FakeDraftConflict, FakeInlineSuggestionError, FakeLimitDisplayError, FakeMemoryError, FakeReserveError, NUDGE_BUILTIN_TEXT, type FakeHubApi } from './api';
import { FakeLimitSourceError } from './limit-sources';
import { FakeGoAccountsError } from './go-accounts';
import { APP_VERSION } from '../version';
import { answerRange } from './range';
import { installAuthRoutes } from './auth';
import { installJobRoutes } from './jobs';
import { installCloudRoutes } from './cloud';

const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
  'base64'
);

export async function installChatRoutes(page: Page, hub: FakeHub, api: FakeHubApi, ownerId: string): Promise<void> {
  await hub.wire.playwright(page);
  await installAuthRoutes(page, hub.auth);
  hub.routes.set('GET /api/v1/me', async (route) => {
    if (hub.auth.meFailure === 'network') return route.abort('failed');
    if (hub.auth.meFailure === 503) {
      return route.fulfill({ status: 503, json: { error: { code: 'db_unavailable', message: 'db_unavailable', scope: 'hub_db', retry: 'safe_same_key', correlation_id: '00000000-0000-4000-8000-0000000000a2' } } });
    }
    if (!hub.auth.signedIn) return hub.auth.refuse(route);
    await route.fulfill({
      json: { login: 'owner', owner_id: ownerId, session_id: hub.auth.current.id },
      headers: { 'X-Server-Time-Ms': String(Date.now()) }
    });
  });
  await page.route('**/api/v1/maintenance', async (route) => {
    const headers = { 'Cache-Control': 'no-store', 'X-Server-Time-Ms': String(Date.now()) };
    if (api.maintenanceFailure === 'network') return route.abort('failed');
    if (api.maintenanceFailure === 'missing') {
      return route.fulfill({
        status: 404,
        headers,
        json: {
          error: {
            code: 'not_found',
            message: 'Маршрут не задан',
            scope: 'browser',
            retry: 'never',
            correlation_id: '00000000-0000-4000-8000-0000000000e4'
          }
        }
      });
    }
    await route.fulfill({ headers, json: api.maintenance });
  });
  await page.route('**/api/v1/conversations/**', async (route) => {
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    const id = parts[4] ?? '';
    const kind = parts[5] ?? '';
    const headers = { 'X-Server-Time-Ms': String(Date.now()) };
    if (kind === 'bookmarks') {
      const method = route.request().method();
      const fail = async (err: unknown) => {
        const failure = err as { status?: number; code?: string; message?: string };
        await route.fulfill({
          status: failure.status ?? 500,
          headers,
          json: {
            error: {
              code: failure.code ?? 'internal',
              message: failure.message ?? 'Ошибка закладки',
              scope: 'hub_db',
              retry: 'never',
              correlation_id: '00000000-0000-4000-8000-0000000000e6'
            }
          }
        });
      };
      if (parts.length === 6 && method === 'GET') {
        await route.fulfill({ json: api.conversationBookmarks(id), headers });
        return;
      }
      const targetKind = parts[6] as 'input' | 'block';
      const targetId = parts[7] ?? '';
      if (method === 'PUT' && (targetKind === 'input' || targetKind === 'block') && targetId) {
        try {
          const { entry, created } = api.putBookmark(id, targetKind, targetId, { record: true });
          await route.fulfill({ status: created ? 201 : 200, json: entry, headers });
        } catch (err) {
          await fail(err);
        }
        return;
      }
      if (method === 'DELETE' && (targetKind === 'input' || targetKind === 'block') && targetId) {
        try {
          api.deleteBookmark(id, targetKind, targetId, { record: true });
          await route.fulfill({ status: 204, headers });
        } catch (err) {
          await fail(err);
        }
        return;
      }
    }
    if (kind === 'session-catalog' && parts.length === 6 && route.request().method() === 'GET') {
      await route.fulfill({ json: api.sessionCatalog(id), headers });
      return;
    }
    if (kind === 'side' && parts.length === 6) {
      if (route.request().method() === 'POST') {
        const view = api.createSideChat(id);
        await route.fulfill({ status: view.created ? 201 : 200, headers, json: view });
        return;
      }
      if (route.request().method() === 'DELETE') {
        api.deleteSideChat(id);
        await route.fulfill({ status: 204, headers });
        return;
      }
    }
    if (kind === 'inline-suggestion') {
      const method = route.request().method();
      if (!api.details.has(id)) {
        await route.fulfill({ status: 404, headers, json: { error: { code: 'not_found', message: 'Не найдено', scope: 'browser', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e7' } } });
        return;
      }
      if (method === 'GET') {
        const block = url.searchParams.get('block_id') ?? '';
        const raw = url.searchParams.get('revision') ?? '';
        const revision = /^\d+$/.test(raw) ? Number(raw) : Number.NaN;
        if (!block || !Number.isSafeInteger(revision) || revision < 0) {
          await route.fulfill({ status: 400, headers, json: { error: { code: 'invalid_request', message: 'Негодная привязка', scope: 'browser', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e7' } } });
          return;
        }
        await route.fulfill({
          headers: { ...headers, 'cache-control': 'no-store' },
          json: api.inlineSuggestion(id, block, revision)
        });
        return;
      }
      if (method === 'POST') {
        const key = route.request().headers()['idempotency-key'] ?? '';
        if (!key) {
          await route.fulfill({ status: 400, headers, json: { error: { code: 'invalid_request', message: 'Нужен Idempotency-Key', scope: 'browser', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e7' } } });
          return;
        }
        try {
          const body = route.request().postDataJSON() as Parameters<FakeHubApi['insertSuggestion']>[1];
          await route.fulfill({ headers: { ...headers, 'cache-control': 'no-store' }, json: api.insertSuggestion(id, body, key) });
        } catch (err) {
          if (!(err instanceof FakeInlineSuggestionError)) throw err;
          await route.fulfill({
            status: err.status,
            headers,
            json: {
              error: {
                code: err.code,
                message: err.code,
                scope: 'browser',
                retry: 'never',
                correlation_id: '00000000-0000-4000-8000-0000000000e7'
              }
            }
          });
        }
        return;
      }
    }
    if (kind === 'draft') {
      if (route.request().method() === 'GET') {
        await route.fulfill({ headers, json: api.draft(id) });
        return;
      }
      if (route.request().method() === 'PUT') {
        const body = route.request().postDataJSON() as {
          text?: string;
          attachment_ids?: string[];
          base_revision?: number;
          device_id?: string | null;
        };
        try {
          await route.fulfill({
            headers,
            json: api.putDraft(id, {
              text: body.text ?? '',
              attachment_ids: body.attachment_ids ?? [],
              base_revision: body.base_revision ?? 0,
              device_id: body.device_id ?? null
            })
          });
        } catch (err) {
          if (!(err instanceof FakeDraftConflict)) throw err;
          await route.fulfill({
            status: 409,
            headers,
            json: {
              error: {
                code: 'draft_revision_conflict',
                message: 'Черновик уже изменён с другого устройства',
                scope: 'browser',
                retry: 'after_condition',
                correlation_id: '00000000-0000-4000-8000-0000000000d3',
                details: { draft: err.record }
              }
            }
          });
        }
        return;
      }
    }
    if (kind === 'secret-requests') {
      if (route.request().method() !== 'GET') return route.fallback();
      await route.fulfill({ headers, json: { items: api.secretRequestList(id) } });
      return;
    }
    if (route.request().method() === 'GET' && kind === 'snapshot') {
      if (api.deleted.has(id)) {
        await route.fulfill({
          status: 404,
          headers,
          json: { error: { code: 'conversation_deleted', message: 'Сессия удалена', scope: 'browser', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e5' } }
        });
        return;
      }
      await route.fulfill({ json: hub.snapshot(`conversation:${id}`), headers });
      return;
    }
    if (route.request().method() === 'GET' && kind === 'usage') {
      await route.fulfill({ json: await api.sessionUsage(id), headers });
      return;
    }
    if (route.request().method() === 'GET' && kind === 'history') {
      const limit = url.searchParams.get('limit');
      await route.fulfill({
        json: await api.history(id, {
          before: url.searchParams.get('before') ?? undefined,
          after: url.searchParams.get('after') ?? undefined,
          around: url.searchParams.get('around') ?? undefined,
          limit: limit ? Number(limit) : undefined
        }),
        headers
      });
      return;
    }
    if (route.request().method() === 'GET' && kind === 'branch') {
      try {
        await route.fulfill({
          json: api.branchPreview(
            id,
            url.searchParams.get('at') ?? '',
            url.searchParams.get('harness'),
            url.searchParams.get('model')
          ),
          headers
        });
      } catch (err) {
        const failure = err as { status?: number; code?: string; reason?: string };
        await route.fulfill({
          status: failure.status ?? 500,
          headers,
          json: { error: { code: failure.code ?? 'internal', message: 'Ветку создать нельзя', details: { reason: failure.reason } } }
        });
      }
      return;
    }
    if (kind === 'rewind' || kind === 'rewinds') {
      const method = route.request().method();
      const rewindId = parts[6] ?? '';
      try {
        if (kind === 'rewind' && method === 'GET') {
          await route.fulfill({ json: api.rewindPreview(id, url.searchParams.get('at') ?? ''), headers });
        } else if (parts.length === 6 && method === 'POST') {
          const body = route.request().postDataJSON() as { input_id: string; expected_head_seq: string };
          await route.fulfill({ status: 201, json: api.createRewind(id, body), headers });
        } else if (parts.length === 7 && method === 'GET') {
          await route.fulfill({ json: api.rewindDetail(id, rewindId), headers });
        } else if (parts[7] === 'undo' && method === 'POST') {
          await route.fulfill({ json: api.undoRewind(id, rewindId), headers });
        } else {
          await route.fallback();
        }
      } catch (err) {
        const failure = err as { status?: number; code?: string; reason?: string };
        await route.fulfill({
          status: failure.status ?? 500,
          headers,
          json: { error: { code: failure.code ?? 'internal', message: 'Откатить нельзя', details: { reason: failure.reason } } }
        });
      }
      return;
    }
    if (route.request().method() === 'GET' && kind === 'images') {
      const limit = url.searchParams.get('limit');
      try {
        await route.fulfill({
          json: await api.images(id, {
            before: url.searchParams.get('before') ?? undefined,
            after: url.searchParams.get('after') ?? undefined,
            around: url.searchParams.get('around') ?? undefined,
            limit: limit ? Number(limit) : undefined
          }),
          headers
        });
      } catch {
        await route.fulfill({ status: 404, headers, json: { error: { code: 'not_found', message: 'Картинка не найдена' } } });
      }
      return;
    }
    if (route.request().method() === 'GET' && kind === 'inputs') {
      const limit = url.searchParams.get('limit');
      await route.fulfill({
        json: await api.inputs(id, {
          before: url.searchParams.get('before') ?? undefined,
          limit: limit ? Number(limit) : undefined
        }),
        headers
      });
      return;
    }
    if (route.request().method() === 'GET' && kind === 'lanes') {
      const limit = url.searchParams.get('limit');
      try {
        await route.fulfill({
          json: await api.lane(id, parts[6] ?? '', {
            before: url.searchParams.get('before') ?? undefined,
            limit: limit ? Number(limit) : undefined
          }),
          headers
        });
      } catch {
        await route.fulfill({ status: 404, headers, json: { error: { code: 'not_found', message: 'Block not found' } } });
      }
      return;
    }
    if (route.request().method() === 'GET' && kind === 'blocks') {
      const blockId = parts[6] ?? '';
      const offset = Number(url.searchParams.get('offset') ?? 0);
      await route.fulfill({ json: await api.block(id, blockId, offset), headers });
      return;
    }
    if (route.request().method() === 'POST' && kind === 'read') {
      await route.fulfill({ status: 204, headers });
      return;
    }
    await route.fallback();
  });
  await page.route('**/api/v1/bookmarks**', async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const url = new URL(route.request().url());
    const limit = url.searchParams.get('limit');
    await route.fulfill({
      json: api.bookmarksPage({
        limit: limit ? Number(limit) : undefined,
        cursor: url.searchParams.get('cursor') ?? undefined
      }),
      headers: { 'X-Server-Time-Ms': String(Date.now()) }
    });
  });

  await page.route('**/api/v1/media/**', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'image/png',
      headers: {
        'Cache-Control': 'private, max-age=86400, immutable',
        ETag: `"${new URL(route.request().url()).pathname.split('/').at(-1) ?? 'media'}"`
      },
      body: PNG
    });
  });

  const inputs = new Map<string, string>();
  const scheduled = new Map<string, string>();
  const attachments = api.attachments;
  const headers = () => ({ 'X-Server-Time-Ms': String(Date.now()), 'cache-control': 'no-store' });
  const failure = (status: number, code: string, message: string, extra?: Record<string, string>) => ({
    status,
    headers: { ...headers(), ...extra },
    json: {
      error: {
        code,
        message,
        scope: 'delivery',
        retry: 'never',
        correlation_id: '00000000-0000-4000-8000-0000000000e1'
      }
    }
  });

  await page.route('**/api/v1/config', async (route) => {
    await route.fulfill({
      headers: headers(),
      json: {
        version: APP_VERSION,
        schema_version: 1,
        auth: {},
        machines: { disk_warn_pct: 85, disk_warn_free_gb: 30, disk_critical_free_gb: 10, metrics_stale_after_secs: 90 },
        limits: {
          max_attachment_bytes: 104_857_600,
          max_attachments_per_input: 10,
          max_input_meta_bytes: 65_536,
          max_input_text_bytes: 262_144,
          queue_limit: 100,
          upload_chunk_bytes: 8_388_608
        },
        defaults: { crunch_resume_text: 'продолжи с места остановки' },
        sessions: { trash_retention_secs: 86_400 },
        deployment: api.deployment,
        limit_thresholds: api.limitThresholds()
      }
    });
  });

  await page.route('**/api/v1/conversations/*/inputs', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const key = route.request().headers()['idempotency-key'] ?? '';
    const prior = key ? inputs.get(key) : undefined;
    const id = prior ?? crypto.randomUUID();
    if (key && !prior) inputs.set(key, id);
    const conversation = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    const body = route.request().postDataJSON() as { device_id?: string | null };
    api.setPromptSuggestion(conversation, null);
    api.putDraft(conversation, {
      text: '',
      attachment_ids: [],
      device_id: body.device_id ?? null
    });
    await route.fulfill({ headers: headers(), json: { id, idempotency_key: key } });
  });

  await page.route('**/api/v1/conversations/*/scheduled', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const key = route.request().headers()['idempotency-key'] ?? '';
    const prior = key ? scheduled.get(key) : undefined;
    const id = prior ?? crypto.randomUUID();
    if (key && !prior) scheduled.set(key, id);
    const body = route.request().postDataJSON() as {
      run_at?: string;
      content?: unknown;
      device_id?: string | null;
    };
    const conversation = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    api.putDraft(conversation, {
      text: '',
      attachment_ids: [],
      device_id: body.device_id ?? null
    });
    await route.fulfill({
      headers: headers(),
      json: {
        id,
        conversation_id: new URL(route.request().url()).pathname.split('/')[4] ?? '',
        run_at: body.run_at ?? new Date().toISOString(),
        content: body.content ?? [],
        attachment_ids: [],
        state: 'pending',
        input_id: null,
        attempts: 0
      }
    });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/routine-reports\/[^/]+\/dismiss$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const parts = new URL(route.request().url()).pathname.split('/');
    const conversation = parts[4] ?? '';
    const report = parts[6] ?? '';
    api.routineDismissals.push({ conversation, report });
    api.dismissRoutineReport(conversation, report);
    await route.fulfill({ status: 204, headers: headers(), body: '' });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/alarms\/[^/]+$/, async (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback();
    const parts = new URL(route.request().url()).pathname.split('/');
    const conversation = parts[4] ?? '';
    const alarmId = parts.at(-1) ?? '';
    const alarm = {
      alarm_id: alarmId,
      conversation_id: conversation,
      key: null,
      kind: 'at',
      condition: '',
      session_ids: [],
      states: [],
      fires_at: null,
      deadline_at: null,
      only_on_timeout: false,
      batch: false,
      state: 'cancelled',
      fired_reason: 'cancelled',
      failure_reason: null,
      fired_at: null,
      note: null,
      note_bytes: 0,
      created_at: new Date().toISOString()
    };
    hub.append(`conversation:${conversation}`, {
      kind: 'alarm_changed',
      conversation_id: conversation,
      payload: alarm
    });
    await route.fulfill({ headers: headers(), json: alarm });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/nudge(?:\/events)?$/, async (route) => {
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    const conversation = parts[4] ?? '';
    const method = route.request().method();
    if (method === 'GET' && parts.at(-1) === 'events') {
      const { events } = api.nudgeState(conversation);
      await route.fulfill({ headers: headers(), json: { events } });
      return;
    }
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.nudgeState(conversation) });
      return;
    }
    if (method === 'PUT') {
      if (!route.request().headers()['idempotency-key']) {
        await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
        return;
      }
      const body = route.request().postDataJSON() as Record<string, unknown>;
      const rule = api.putNudge(conversation, body);
      hub.flush();
      await route.fulfill({ headers: headers(), json: rule });
      return;
    }
    if (method === 'DELETE') {
      api.clearNudge(conversation);
      hub.flush();
      await route.fulfill({ status: 204, headers: headers() });
      return;
    }
    await route.fallback();
  });

  await page.route('**/api/v1/conversations/*/interrupt', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    // Как у хаба: команда прерывания создана для живого исполнения.
    await route.fulfill({ headers: headers(), json: { requested: { interrupt_command_id: crypto.randomUUID(), withdraw_command_id: null } } });
  });

  await page.route('**/api/v1/inputs/*/cancel', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    await route.fulfill({ headers: headers(), json: 'cancelled' });
  });

  await page.route('**/api/v1/scheduled/**', async (route) => {
    const method = route.request().method();
    if (method !== 'PATCH' && method !== 'DELETE') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
    await route.fulfill({
      headers: headers(),
      json: {
        id,
        conversation_id: id,
        run_at: new Date().toISOString(),
        content: [],
        attachment_ids: [],
        state: method === 'DELETE' ? 'cancelled' : 'pending',
        input_id: null,
        attempts: 0
      }
    });
  });

  await page.route(/\/api\/v1\/attachments(?:\/|$)/, async (route) => {
    const url = new URL(route.request().url());
    const method = route.request().method();
    const parts = url.pathname.split('/');
    if (method === 'POST' && parts.length === 4) {
      const key = route.request().headers()['idempotency-key'] ?? crypto.randomUUID();
      const existing = [...attachments.entries()].find(([, item]) => item.key === key);
      if (existing) {
        await route.fulfill({
          headers: headers(),
          json: { id: existing[0], state: 'uploading', upload: { upload_chunk_bytes: 8_388_608 } }
        });
        return;
      }
      const body = route.request().postDataJSON() as {
        size?: number;
        name?: string;
        mime?: string;
        conversation_id?: string;
      };
      const id = crypto.randomUUID();
      attachments.set(id, {
        size: body.size ?? 0,
        offset: 0,
        key,
        name: body.name ?? 'файл',
        mime: body.mime ?? 'application/octet-stream',
        conversation_id: body.conversation_id ?? ''
      });
      await route.fulfill({
        headers: headers(),
        json: { id, state: 'uploading', upload: { upload_chunk_bytes: 8_388_608 } }
      });
      return;
    }
    const id = parts[4] ?? '';
    const tail = parts[5] ?? '';
    const record = attachments.get(id);
    const blob = api.blobs.get(id);
    if (method === 'GET' && tail === 'content' && blob) {
      // Как настоящий хаб: один диапазон отвечает 206, недостижимый 416, остальное целиком.
      const size = blob.bytes.length;
      const range = route.request().headers()['range'];
      const answer = answerRange(range, size);
      const common = { 'Content-Type': blob.mime, 'Accept-Ranges': 'bytes', ETag: `"${id}"`, 'Cache-Control': 'private, max-age=86400, immutable' };
      api.blobRequests.push({ id, range: range ?? null, status: answer.kind === 'partial' ? 206 : answer.kind === 'unsatisfiable' ? 416 : 200 });
      if (answer.kind === 'unsatisfiable') {
        await route.fulfill({ status: 416, headers: { 'Accept-Ranges': 'bytes', 'Content-Range': `bytes */${size}` } });
      } else if (answer.kind === 'partial') {
        await route.fulfill({
          status: 206,
          headers: { ...common, 'Content-Range': `bytes ${answer.start}-${answer.end}/${size}` },
          body: Buffer.from(blob.bytes.subarray(answer.start, answer.end + 1))
        });
      } else {
        await route.fulfill({ status: 200, headers: common, body: Buffer.from(blob.bytes) });
      }
      return;
    }
    if (method === 'GET' && !tail) {
      await route.fulfill({
        headers: headers(),
        json: {
          id,
          conversation_id: record?.conversation_id ?? '',
          name: record?.name ?? 'файл',
          mime: record?.mime ?? 'application/octet-stream',
          size: record?.size ?? 0,
          sha256: 'a'.repeat(64),
          state: 'ready',
          fail_reason: null,
          uploaded_bytes: record?.size ?? 0
        }
      });
      return;
    }
    if (method === 'HEAD' && tail === 'content') {
      await route.fulfill({
        status: 200,
        headers: { ...headers(), 'Upload-Offset': String(record?.offset ?? 0), 'Upload-Length': String(record?.size ?? 0) },
        body: ''
      });
      return;
    }
    if (method === 'PATCH' && tail === 'content') {
      const offset = Number(route.request().headers()['upload-offset'] ?? '0');
      const current = record?.offset ?? 0;
      if (!record || offset !== current) {
        await route.fulfill(failure(409, 'offset_mismatch', 'Смещение не совпадает', { 'Upload-Offset': String(current) }));
        return;
      }
      record.offset += route.request().postDataBuffer()?.length ?? 0;
      await route.fulfill({
        status: 200,
        headers: { ...headers(), 'Upload-Offset': String(record.offset) },
        body: ''
      });
      return;
    }
    if (method === 'POST' && tail === 'complete') {
      await route.fulfill({ headers: headers(), json: { id, state: 'ready' } });
      return;
    }
    if (method === 'DELETE') {
      attachments.delete(id);
      await route.fulfill({ status: 204, headers: headers() });
      return;
    }
    if (method === 'GET' && tail === 'preview') {
      // Уменьшенный показ вложения: однопиксельная картинка, вид плитки проверять хватает.
      await route.fulfill({
        status: 200,
        contentType: 'image/png',
        headers: { ...headers(), 'Cache-Control': 'private, max-age=86400, immutable', ETag: `"${id}-preview1"` },
        body: Buffer.from(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
          'base64'
        )
      });
      return;
    }
    await route.fallback();
  });

  const keys = new Map<string, unknown>();

  await page.route(/\/api\/v1\/conversations(?:\?|#|$)/, async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname !== '/api/v1/conversations') return route.fallback();
    if (route.request().method() === 'GET') {
      const q = url.searchParams.get('q') ?? '';
      const filter = url.searchParams.get('filter') ?? 'all';
      const limit = Math.max(1, Math.min(200, Number(url.searchParams.get('limit') ?? 50) || 50));
      const rows = [...api.list.values()].filter((item) => item.title.includes(q));
      const items = (filter === 'trashed'
        ? rows
            .filter((item) => item.trashed_at)
            .sort((a, b) => (b.trashed_at ?? '').localeCompare(a.trashed_at ?? '') || a.id.localeCompare(b.id))
        : rows.filter((item) => !item.trashed_at)
      ).slice(0, limit);
      await route.fulfill({ headers: headers(), json: { counts: api.counts, items, next_cursor: null } });
      return;
    }
    if (route.request().method() === 'POST') {
      const key = route.request().headers()['idempotency-key'] ?? '';
      const prior = key ? keys.get(key) : undefined;
      if (prior) {
        await route.fulfill({ status: 201, headers: headers(), json: prior });
        return;
      }
      const body = route.request().postDataJSON() as { machine_id?: string; workdir?: string; harness?: string; model?: string; effort?: string; permission_mode?: string; resume_native_id?: string; branch_from?: { conversation_id: string; input_id: string; text: string; attachment_ids?: string[] } };
      const id = api.id();
      if (body.branch_from) {
        try {
          api.createBranch(id, body.branch_from);
        } catch (err) {
          const failure = err as { status?: number; code?: string; reason?: string };
          await route.fulfill({
            status: failure.status ?? 500,
            headers: headers(),
            json: { error: { code: failure.code ?? 'internal', message: 'Ветку создать нельзя', details: { reason: failure.reason } } }
          });
          return;
        }
      }
      const created = { conversation_id: id };
      if (key) keys.set(key, created);
      const row = {
        id,
        // Как хаб: название ветки берётся из сообщения, а не из предисловия.
        title: body.branch_from?.text.trim().slice(0, 80) || 'Новая сессия',
        title_source: 'auto',
        color: null,
        pinned: false,
        archived: false,
        groups: [],
        group_pins: [],
        parent_id: null,
        spawn_depth: 0,
        machine: { id: body.machine_id ?? api.id(), name: 'workstation' },
        harness: { id: body.harness ?? 'claude', title: 'Claude Code', provider: 'claude' },
        workdir: body.workdir ?? '/',
        created_at: new Date().toISOString(),
        model: body.model ?? '',
        effort: body.effort ?? '',
        permission_mode: body.permission_mode ?? 'bypass',
        activity: { state: 'idle' as const, evidence: {}, since: new Date().toISOString() },
        unread_count: 0,
        queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
        crunch: { enabled: false },
        last_activity_at: null
      };
      api.list.set(id, row);
      api.details.set(id, {
        ...row,
        ...(body.resume_native_id ? { continued_from_at: new Date().toISOString() } : {}),
        // Ветка git-источника получает свою рабочую копию: её убирают приёмом.
        // Каталог вне git работает в исходном каталоге, копии нет.
        ...(body.branch_from && !api.noGit.has(body.branch_from.conversation_id)
          ? { worktree: { branch: `canterlot/${id.slice(-8)}`, state: 'active', path: `/srv/worktrees/${id}` } }
          : {})
      });
      api.bindConversation(id);
      await route.fulfill({ status: 201, headers: headers(), json: created });
      return;
    }
    await route.fallback();
  });

  await page.route('**/api/v1/conversations/*/restore', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    if (!api.list.has(id)) return route.fulfill(refuse(404, 'not_found', 'Не найдено'));
    api.restoreConversation(id);
    await route.fulfill({ headers: headers(), json: api.list.get(id) ?? {} });
  });
  await page.route('**/api/v1/conversations/*/trash', async (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    if (!api.list.has(id)) return route.fulfill(refuse(404, 'not_found', 'Не найдено'));
    const row = api.list.get(id)!;
    if (!row.trashed_at) {
      return route.fulfill({
        status: 409,
        headers: headers(),
        json: { error: { code: 'invalid_state', message: 'Сессия не в корзине', scope: 'delivery', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e6' } }
      });
    }
    api.purgeConversation(id);
    await route.fulfill({ status: 204, headers: headers() });
  });

  const deletions = new Map<string, string>();
  const refuse = (status: number, code: string, message: string) => ({
    status,
    headers: headers(),
    json: { error: { code, message, scope: 'browser', retry: 'never', correlation_id: '00000000-0000-4000-8000-0000000000e4' } }
  });
  await page.route('**/api/v1/conversations/*', async (route) => {
    if (route.request().method() === 'DELETE') {
      const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
      const key = route.request().headers()['idempotency-key'] ?? '';
      if (deletions.get(key) === id) return route.fulfill({ status: 204, headers: headers() });
      if (api.deleted.has(id)) return route.fulfill(refuse(404, 'conversation_deleted', 'Сессия удалена'));
      if (!api.list.has(id)) return route.fulfill(refuse(404, 'not_found', 'Не найдено'));
      const execution = api.details.get(id)?.execution as { state?: string } | null | undefined;
      if (execution && !['stopped', 'failed'].includes(execution.state ?? '')) {
        return route.fulfill({ ...refuse(409, 'conversation_live', 'Сначала остановите сессию'), status: 409 });
      }
      deletions.set(key, id);
      api.trashConversation(id);
      await route.fulfill({ status: 204, headers: headers() });
      return;
    }
    if (route.request().method() === 'GET') {
      const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
      const detail = api.details.get(id);
      if (!detail) return route.fulfill(refuse(404, 'not_found', 'Не найдено'));
      const execution = detail.execution as { state?: string } | null | undefined;
      const live = execution && !['stopped', 'failed'].includes(execution.state ?? '') ? execution : null;
      await route.fulfill({ headers: headers(), json: { ...detail, execution: live, activity: detail.activity ?? { state: 'idle' } } });
      return;
    }
    if (route.request().method() !== 'PATCH') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
    const body = route.request().postDataJSON() as { title?: string; color?: string; pinned?: boolean; archived?: boolean; force?: boolean };
    const row = api.list.get(id);
    if (!row) return route.fallback();
    const turn = ['working', 'waiting_for_user', 'stalled'].includes((row.activity as { state?: string } | undefined)?.state ?? '') && Boolean(api.details.get(id)?.execution);
    if (body.archived && !body.force && (row.crunch.enabled || turn)) {
      await route.fulfill({
        status: 409,
        headers: headers(),
        json: {
          error: {
            code: 'archive_active',
            message: 'Сессия ещё работает',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000e3',
            details: { reasons: [...(row.crunch.enabled ? ['crunch'] : []), ...(turn ? ['live_execution'] : [])] }
          }
        }
      });
      return;
    }
    if (body.title !== undefined && body.title !== null) {
      row.title = body.title;
      row.title_source = 'user';
      const detail = api.details.get(id);
      if (detail) detail.title = row.title;
    }
    if (body.color !== undefined) row.color = body.color;
    if (body.pinned !== undefined && body.pinned !== null) row.pinned = body.pinned;
    if (body.archived !== undefined && body.archived !== null) row.archived = body.archived;
    api.counts = recount(api);
    const payload = {
      id: row.id,
      title: row.title,
      title_source: row.title_source === 'auto' ? 'auto' : 'user',
      color: row.color,
      pinned: row.pinned,
      archived: row.archived,
      groups: row.groups,
      group_pins: row.group_pins,
      machine: row.machine,
      harness: row.harness,
      workdir: row.workdir,
      created_at: row.created_at,
      counts: api.counts
    };
    hub.append('conversations', { kind: 'conversation_updated', conversation_id: id, payload });
    // Настоящий хаб шлёт атрибуты и в область самой сессии: открытый чат переименовывается на месте.
    hub.append(`conversation:${id}`, { kind: 'conversation_updated', conversation_id: id, payload });
    hub.flush();
    await route.fulfill({ headers: headers(), json: row });
  });

  await page.route('**/api/v1/conversations/*/settings', async (route) => {
    if (route.request().method() !== 'PATCH') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { model?: string; effort?: string; permission_mode?: string; instruction_profile?: string };
    const row = api.list.get(id);
    const detail = api.details.get(id) as (Record<string, unknown> & { settings_midsession?: boolean }) | undefined;

    if (body.model === 'unknown-model' || body.model === 'invalid') {
      await route.fulfill({
        status: 422,
        headers: headers(),
        json: {
          error: {
            code: 'model_unknown',
            message: 'Модель неизвестна или недоступна на этой машине',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000e4'
          }
        }
      });
      return;
    }
    if (body.effort === 'forbidden-effort' || (body.model === 'haiku' && body.effort === 'high')) {
      await route.fulfill({
        status: 422,
        headers: headers(),
        json: {
          error: {
            code: 'effort_not_allowed',
            message: 'Усилие не поддерживается для этой модели',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000e5'
          }
        }
      });
      return;
    }
    if (body.permission_mode === 'invalid-permission') {
      await route.fulfill({
        status: 422,
        headers: headers(),
        json: {
          error: {
            code: 'permission_mode_unknown',
            message: 'Режим разрешений не поддерживается',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000e6'
          }
        }
      });
      return;
    }
    if (detail?.settings_midsession === false) {
      await route.fulfill({
        status: 422,
        headers: headers(),
        json: {
          error: {
            code: 'settings_midsession_unsupported',
            message: 'Настройка посреди сессии не поддерживается',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000e7'
          }
        }
      });
      return;
    }
    if (body.instruction_profile !== undefined) {
      const known = body.instruction_profile === 'clean' || body.instruction_profile === 'owner' || api.presets.has(body.instruction_profile);
      if (!known) {
        await route.fulfill({
          status: 422,
          headers: headers(),
          json: {
            error: {
              code: 'profile_unknown',
              message: 'Пресет не найден',
              scope: 'delivery',
              retry: 'explicit_new_operation',
              correlation_id: '00000000-0000-4000-8000-0000000000e9'
            }
          }
        });
        return;
      }
    }

    if (row) {
      if (body.model) row.model = body.model;
      if (body.effort) row.effort = body.effort;
      if (body.permission_mode) row.permission_mode = body.permission_mode;
    }
    if (detail) {
      if (body.model) detail.model = body.model;
      if (body.effort) detail.effort = body.effort;
      if (body.permission_mode) detail.permission_mode = body.permission_mode;
    }
    const appliedPreset = (ref: string | undefined): Record<string, unknown> | undefined => {
      if (ref === undefined) return undefined;
      if (ref === 'clean') return { id: 'clean', kind: 'clean', title: 'Без инструкций', revision: null, current_revision: null, deleted: false };
      if (ref === 'owner') return { id: 'owner', kind: 'owner', title: 'Как у владельца', revision: null, current_revision: null, deleted: false };
      const preset = api.presets.get(ref);
      if (!preset) return { id: ref, kind: 'custom', title: ref, revision: null, current_revision: null, deleted: true };
      return { id: preset.id, kind: 'custom', title: preset.title, revision: preset.revision, current_revision: preset.revision, deleted: false };
    };
    const previous = detail?.settings as { effective?: { instruction_profile?: string; instruction_preset?: unknown }; pending?: { instruction_profile?: string | null } } | undefined;
    const effectiveRef = previous?.effective?.instruction_profile ?? 'clean';
    const pendingRef = body.instruction_profile !== undefined ? body.instruction_profile : (previous?.pending?.instruction_profile ?? null);
    const effective = {
      model: row?.model ?? body.model ?? 'opus-5.5',
      effort: row?.effort ?? body.effort ?? 'medium',
      permission_mode: row?.permission_mode ?? body.permission_mode ?? 'owner',
      instruction_profile: effectiveRef,
      instruction_preset: appliedPreset(effectiveRef)
    };
    const pending = {
      model: body.model ?? null,
      effort: body.effort ?? null,
      permission_mode: body.permission_mode ?? null,
      instruction_profile: pendingRef
    };
    if (detail) {
      detail.settings = { effective, pending, rev: 1 };
    }

    hub.append(`conversation:${id}`, {
      kind: 'conversation_settings_changed',
      conversation_id: id,
      payload: { effective, pending, rev: 1 }
    });
    hub.flush();

    await route.fulfill({
      status: 200,
      headers: headers(),
      json: { effective, pending, rev: 1 }
    });
  });

  await page.route('**/api/v1/conversations/*/crunch', async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { enabled: boolean; resume_text?: string | null };
    const row = api.list.get(id);
    const detail = api.details.get(id) as (Record<string, unknown> & { settings_midsession?: boolean }) | undefined;
    if (row) row.crunch = { enabled: body.enabled };
    if (detail) detail.crunch = { enabled: body.enabled, resume_pending: false, resume_text: body.resume_text };

    hub.append(`conversation:${id}`, {
      kind: 'crunch_changed',
      conversation_id: id,
      payload: {
        enabled: body.enabled,
        resume_text: body.resume_text ?? null,
        resume_pending: false,
        reserve_override_until: null
      }
    });
    hub.flush();
    await route.fulfill({ status: 200, headers: headers(), json: { enabled: body.enabled, resume_text: body.resume_text } });
  });

  await page.route('**/api/v1/conversations/*/auto-resume', async (route) => {
    const method = route.request().method();
    if (method !== 'POST' && method !== 'DELETE') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const detail = api.details.get(id) as
      | (Record<string, unknown> & {
          crunch?: { enabled?: boolean; resume_pending?: boolean };
          queue?: {
            pause_reasons?: { reason?: string; provider?: string; window?: string; resets_at?: string | null }[];
            hold_reasons?: { reason?: string; provider?: string; window?: string; wake_at?: string }[];
            queued?: number;
            run_slot?: string;
          };
        })
      | undefined;
    if (!detail?.queue) {
      await route.fulfill({
        status: 409,
        headers: headers(),
        json: { error: { code: 'invalid_state' } }
      });
      return;
    }
    const queue = detail.queue;
    queue.pause_reasons ??= [];
    queue.hold_reasons ??= [];
    if (method === 'POST') {
      const index = queue.pause_reasons.findIndex((reason) => reason.reason === 'limit_reached');
      const pause = index >= 0 ? queue.pause_reasons.splice(index, 1)[0] : null;
      if (!pause) {
        await route.fulfill({
          status: 409,
          headers: headers(),
          json: { error: { code: 'invalid_state' } }
        });
        return;
      }
      const wakeAt = pause.resets_at ?? new Date(Date.now() + 60 * 60_000).toISOString();
      queue.hold_reasons.push({
        reason: 'quota_exhausted',
        provider: pause.provider ?? 'claude',
        window: pause.window ?? 'five_hour',
        wake_at: wakeAt
      });
      if (detail.crunch) detail.crunch.resume_pending = true;
      hub.append(`conversation:${id}`, {
        kind: 'queue_state_changed',
        conversation_id: id,
        payload: {
          pause_reasons: queue.pause_reasons,
          hold_reasons: queue.hold_reasons,
          run_slot: queue.run_slot ?? 'free'
        }
      });
      hub.flush();
      await route.fulfill({ status: 200, headers: headers(), json: 'armed' });
      return;
    }
    const index = queue.hold_reasons.findIndex(
      (hold) => hold.reason === 'quota_exhausted'
    );
    if (index < 0) {
      await route.fulfill({ status: 200, headers: headers(), json: 'not_pending' });
      return;
    }
    const hold = queue.hold_reasons.splice(index, 1)[0]!;
    queue.pause_reasons.push({
      reason: 'limit_reached',
      provider: hold.provider ?? 'claude',
      window: hold.window ?? 'five_hour',
      resets_at: hold.wake_at ?? null
    });
    if (detail.crunch) detail.crunch.resume_pending = false;
    hub.append(`conversation:${id}`, {
      kind: 'queue_state_changed',
      conversation_id: id,
      payload: {
        pause_reasons: queue.pause_reasons,
        hold_reasons: queue.hold_reasons,
        run_slot: queue.run_slot ?? 'free'
      }
    });
    hub.flush();
    await route.fulfill({ status: 200, headers: headers(), json: 'cancelled' });
  });

  await page.route('**/api/v1/conversations/*/snooze', async (route) => {
    const method = route.request().method();
    if (method !== 'PUT' && method !== 'DELETE') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const row = api.list.get(id);
    const detail = api.details.get(id) as Record<string, unknown> | undefined;
    if (!row || !detail) {
      await route.fulfill({
        status: 404,
        headers: headers(),
        json: { error: { code: 'not_found' } }
      });
      return;
    }
    if (method === 'PUT') {
      const body = route.request().postDataJSON() as { until?: string };
      const until = body.until ?? new Date(Date.now() + 60 * 60_000).toISOString();
      row.snoozed_until = until;
      detail.snoozed_until = until;
    } else {
      row.snoozed_until = null;
      detail.snoozed_until = null;
    }
    // Настоящий хаб пересчитывает производную строку: список и шапка чата живут её событием.
    const payload = {
      conversation_id: id,
      activity: row.activity,
      unread_count: row.unread_count,
      queue: row.queue,
      last_activity_at: row.last_activity_at,
      snoozed_until: row.snoozed_until ?? null,
      settings: {
        model: row.model,
        effort: row.effort,
        permission_mode: row.permission_mode
      },
      crunch: { enabled: row.crunch.enabled },
      working_ms: 0
    };
    for (const scope of [`conversation:${id}`, 'conversations']) {
      hub.append(scope, {
        kind: 'derived_changed',
        conversation_id: id,
        payload
      });
    }
    hub.flush();
    if (method === 'DELETE') {
      await route.fulfill({ status: 204, headers: headers() });
      return;
    }
    await route.fulfill({ status: 200, headers: headers(), json: detail });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/spend-reserve(?:\/prepare)?$/, async (route) => {
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    const id = parts[4] ?? '';
    const prepare = parts[6] === 'prepare';
    const method = route.request().method();
    const fail = async (error: unknown) => {
      if (!(error instanceof FakeReserveError)) throw error;
      await route.fulfill({
        status: error.status,
        headers: headers(),
        json: errorBody(error.code, error.message)
      });
    };
    if (!prepare && method === 'GET') {
      try {
        await route.fulfill({ headers: headers(), json: api.reserveHoldView(id) });
      } catch (error) {
        await fail(error);
      }
      return;
    }
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    if (prepare) {
      if (method !== 'POST') return route.fallback();
      try {
        await route.fulfill({ headers: headers(), json: api.prepareReserve(id, key) });
      } catch (error) {
        await fail(error);
      }
      return;
    }
    if (method !== 'POST') return route.fallback();
    let body: unknown;
    try {
      body = route.request().postDataJSON();
    } catch {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    const proofKeys = ['conversation_id', 'subscription', 'account', 'episode_id', 'conversation_generation', 'hold_generation', 'effective_model', 'pending'];
    if (
      typeof body !== 'object' || body === null || Array.isArray(body) ||
      Object.keys(body).length !== proofKeys.length ||
      !proofKeys.every((name) => Object.hasOwn(body as object, name)) ||
      typeof (body as Record<string, unknown>).conversation_id !== 'string' ||
      typeof (body as Record<string, unknown>).subscription !== 'string' ||
      typeof (body as Record<string, unknown>).account !== 'string' ||
      typeof (body as Record<string, unknown>).episode_id !== 'string' ||
      typeof (body as Record<string, unknown>).conversation_generation !== 'number' ||
      typeof (body as Record<string, unknown>).hold_generation !== 'number' ||
      typeof (body as Record<string, unknown>).effective_model !== 'string' ||
      typeof (body as Record<string, unknown>).pending !== 'boolean'
    ) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    try {
      const result = api.spendReserve(id, body as Parameters<FakeHubApi['spendReserve']>[1], key);
      if (result.dropResponse) {
        await route.abort('failed');
        return;
      }
      await route.fulfill({ headers: headers(), json: result.outcome });
    } catch (error) {
      await fail(error);
    }
  });

  await page.route('**/api/v1/conversations/*/stop', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { force?: boolean } | null;
    const force = Boolean(body?.force);

    hub.append(`conversation:${id}`, {
      kind: 'execution_state_changed',
      conversation_id: id,
      payload: { generation: 1, outcome: null, state: 'stopping' }
    });
    hub.append(`conversation:${id}`, {
      kind: 'queue_state_changed',
      conversation_id: id,
      payload: {
        pause_reasons: [{ reason: 'user_stop' }],
        hold_reasons: force ? [{ reason: 'no_live_execution' }] : [],
        run_slot: 'free'
      }
    });
    if (force) {
      hub.append(`conversation:${id}`, {
        kind: 'execution_state_changed',
        conversation_id: id,
        payload: { generation: 1, state: 'stopped', outcome: 'force_stopped' }
      });
    }
    hub.flush();
    const live = api.details.get(id);
    if (live) live.execution = { state: 'stopped', generation: 1 };
    await route.fulfill({ status: 200, headers: headers(), json: { status: 'stopping' } });
  });

  await page.route('**/api/v1/conversations/*/accept', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = (route.request().postDataJSON() ?? {}) as { force?: boolean };
    const force = Boolean(body.force);
    api.acceptCalls.push({ id, force, key });
    const detail = api.details.get(id);
    const worktree = detail?.worktree as { branch: string; state: string; path: string } | null | undefined;
    if (!detail?.parent_id) {
      await route.fulfill({ status: 409, headers: headers(), json: errorBody('not_delegated', 'Сессия не запущена агентом') });
      return;
    }
    if (worktree?.state === 'removed') {
      await route.fulfill({ status: 409, headers: headers(), json: errorBody('worktree_removed', 'Рабочая копия уже убрана') });
      return;
    }
    const dirty = worktree !== null && worktree !== undefined && !force && api.acceptFindsDirtyCopy;
    const next = dirty ? { ...worktree, state: 'dirty' } : worktree ? { ...worktree, state: 'removed' } : null;
    detail.worktree = next;
    const row = api.list.get(id);
    if (!dirty) {
      detail.archived = true;
      if (row) row.archived = true;
    }
    hub.append(`conversation:${id}`, {
      kind: 'conversation_updated',
      conversation_id: id,
      payload: {
        id,
        title: String(detail.title ?? ''),
        title_source: 'user',
        color: (detail.color as string | null | undefined) ?? null,
        pinned: Boolean(detail.pinned),
        archived: Boolean(detail.archived),
        groups: (detail.groups as string[] | undefined) ?? [],
        machine: detail.machine as { id: string; name: string },
        harness: detail.harness as { id: string; title: string; provider: string },
        workdir: String(detail.workdir ?? ''),
        created_at: String(detail.created_at ?? ''),
        counts: recount(api),
        parent_id: detail.parent_id as string,
        spawn_depth: Number(detail.spawn_depth ?? 0),
        worktree: next
      }
    });
    hub.flush();
    await route.fulfill({ status: 200, headers: headers(), json: { state: dirty ? 'removing' : 'done' } });
  });

  await page.route('**/api/v1/conversations/*/resume', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { continue_queue?: boolean } | null;
    const held = hub.log(`conversation:${id}`).findLast((event) => event.kind === 'queue_state_changed')?.payload as { pause_reasons?: unknown[] } | undefined;

    hub.append(`conversation:${id}`, {
      kind: 'execution_state_changed',
      conversation_id: id,
      payload: { generation: 1, outcome: null, state: 'running' }
    });
    hub.append(`conversation:${id}`, {
      kind: 'queue_state_changed',
      conversation_id: id,
      payload: {
        pause_reasons: body?.continue_queue ? [] : (held?.pause_reasons ?? []),
        hold_reasons: [],
        run_slot: 'free'
      }
    });
    hub.flush();
    await route.fulfill({ status: 200, headers: headers(), json: {} });
  });

  await page.route('**/api/v1/conversations/*/compact', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    // Как хаб: прогресс сжатия помечается только в застрявшей паузе, остальное в очереди не меняется.
    const scope = `conversation:${id}`;
    const last = hub.log(scope).findLast((event) => event.kind === 'queue_state_changed');
    const queue = (last?.payload ?? {}) as { pause_reasons?: { reason?: string }[]; hold_reasons?: unknown[]; run_slot?: unknown };
    const pauses = queue.pause_reasons ?? [];
    if (pauses.some((pause) => pause.reason === 'session_stuck')) {
      hub.append(scope, {
        kind: 'queue_state_changed',
        conversation_id: id,
        payload: {
          pause_reasons: pauses.map((pause) => (pause.reason === 'session_stuck' ? { ...pause, compaction: 'requested' } : pause)),
          hold_reasons: queue.hold_reasons ?? [],
          run_slot: queue.run_slot ?? 'free'
        }
      });
      hub.flush();
    }
    await route.fulfill({
      status: 200,
      headers: headers(),
      json: { requested: { command_id: crypto.randomUUID() } }
    });
  });

  await page.route('**/api/v1/conversations/*/queue/continue', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-3) ?? '';

    hub.append(`conversation:${id}`, {
      kind: 'queue_state_changed',
      conversation_id: id,
      payload: {
        pause_reasons: [],
        hold_reasons: [],
        run_slot: 'free'
      }
    });
    hub.flush();
    await route.fulfill({ status: 200, headers: headers(), json: { remaining: [], removed: [{ reason: 'user_stop' }] } });
  });

  await page.route('**/api/v1/conversations/*/executions', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';

    hub.append(`conversation:${id}`, {
      kind: 'execution_state_changed',
      conversation_id: id,
      payload: { generation: 1, outcome: null, state: 'running' }
    });
    hub.append(`conversation:${id}`, {
      kind: 'queue_state_changed',
      conversation_id: id,
      payload: {
        pause_reasons: [],
        hold_reasons: [],
        run_slot: 'free'
      }
    });
    hub.flush();
    await route.fulfill({
      status: 201,
      headers: headers(),
      json: {
        command_id: api.id(),
        execution_id: api.id(),
        generation: 1
      }
    });
  });

  await page.route('**/api/v1/conversations/*/groups', async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const body = route.request().postDataJSON() as { group_ids?: string[] };
    const row = api.list.get(id);
    if (!row) return route.fallback();
    row.groups = body.group_ids ?? [];
    row.group_pins = row.group_pins.filter((pin) => row.groups.includes(pin.group_id));
    api.counts = recount(api);
    hub.append('conversations', {
      kind: 'conversation_updated',
      conversation_id: id,
      payload: {
        id: row.id,
        title: row.title,
        title_source: 'user',
        color: row.color,
        pinned: row.pinned,
        archived: row.archived,
        groups: row.groups,
        group_pins: row.group_pins,
        machine: row.machine,
        harness: row.harness,
        workdir: row.workdir,
        created_at: row.created_at,
        counts: api.counts
      }
    });
    hub.flush();
    await route.fulfill({ headers: headers(), json: { group_ids: row.groups } });
  });

  await page.route('**/api/v1/conversations/*/groups/*/pin', async (route) => {
    const method = route.request().method();
    if (method !== 'PUT' && method !== 'DELETE') return route.fallback();
    const parts = new URL(route.request().url()).pathname.split('/');
    const id = parts[4] ?? '';
    const groupId = parts[6] ?? '';
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const row = api.list.get(id);
    if (!row) return route.fulfill(refuse(404, 'not_found', 'Не найдено'));
    if (!row.groups.includes(groupId)) {
      return route.fulfill(refuse(404, 'group_not_found', 'Группа не найдена'));
    }
    if (method === 'PUT') {
      if (!row.group_pins.some((pin) => pin.group_id === groupId)) {
        row.group_pins = [...row.group_pins, { group_id: groupId, pinned_at: new Date().toISOString() }];
      }
    } else {
      row.group_pins = row.group_pins.filter((pin) => pin.group_id !== groupId);
    }
    hub.append('conversations', {
      kind: 'conversation_updated',
      conversation_id: id,
      payload: {
        id: row.id,
        title: row.title,
        title_source: row.title_source,
        color: row.color,
        pinned: row.pinned,
        archived: row.archived,
        groups: row.groups,
        group_pins: row.group_pins,
        machine: row.machine,
        harness: row.harness,
        workdir: row.workdir,
        created_at: row.created_at,
        counts: api.counts
      }
    });
    hub.flush();
    await route.fulfill({ status: method === 'PUT' ? 200 : 204, headers: headers(), json: method === 'PUT' ? row : undefined });
  });

  await page.route('**/api/v1/groups', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const body = route.request().postDataJSON() as { name?: string; icon?: string | null };
    const group = { id: api.id(), name: body.name ?? 'Группа', position: api.groups.length, icon: body.icon ?? null, created_at: new Date().toISOString() };
    api.groups = [...api.groups, group];
    hub.append('conversations', { kind: 'group_changed', payload: { group, groups: api.groups, counts: api.counts } });
    hub.flush();
    await route.fulfill({ status: 201, headers: headers(), json: group });
  });

  await page.route('**/api/v1/groups/*', async (route) => {
    const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
    if (route.request().method() === 'PATCH') {
      const body = route.request().postDataJSON() as { name?: string | null; position?: number | null; icon?: string | null };
      // Как у хаба: без поля значок прежний, `null` — папка.
      api.groups = api.groups.map((group) => group.id === id ? { ...group, name: body.name ?? group.name, position: body.position ?? group.position, icon: 'icon' in body ? body.icon ?? null : group.icon } : group);
    } else if (route.request().method() === 'DELETE') {
      api.groups = api.groups.filter((group) => group.id !== id);
      for (const row of api.list.values()) {
        row.group_pins = row.group_pins.filter((pin) => pin.group_id !== id);
      }
    } else {
      return route.fallback();
    }
    hub.append('conversations', { kind: 'group_changed', payload: { group: null, groups: api.groups, counts: api.counts } });
    hub.flush();
    await route.fulfill({ headers: headers(), json: { id } });
  });

  await page.route('**/api/v1/machines', async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: [...api.machines.values()] });
  });

  await page.route(/\/api\/v1\/machines\/[^/]+\/diagnostics(?:\?.*)?$/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const url = new URL(route.request().url());
    const machineId = url.pathname.split('/')[4] ?? '';
    const rawLimit = Number(url.searchParams.get('limit') ?? 20);
    const limit = Number.isFinite(rawLimit) ? Math.max(1, Math.min(50, Math.trunc(rawLimit))) : 20;
    const cursor = url.searchParams.get('cursor');
    api.diagnosticsCalls.push({ machine: machineId, limit, cursor });
    if (api.diagnosticsFailure) {
      return route.fulfill({
        status: 500,
        headers: headers(),
        json: errorBody(api.diagnosticsFailure, api.diagnosticsFailure)
      });
    }
    const offset = cursor && /^fake-(\d+)$/.test(cursor) ? Number(cursor.slice(5)) : 0;
    const view = api.diagnosticsFor(machineId);
    const items = view.chronology.items.slice(offset, offset + limit);
    const next = offset + limit < view.chronology.items.length ? `fake-${offset + limit}` : null;
    await route.fulfill({
      headers: headers(),
      json: { ...view, chronology: { ...view.chronology, items, next_cursor: next } }
    });
  });

  // Экран машин запрашивает ожидающие коды; в фейке их нет, пока сценарий не вызвал выдачу.
  await page.route('**/api/v1/machines/pending', async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: { items: api.pendingMachines } });
  });

  // Вход OpenCode: состояние, старт, отдельный переключатель продолжения и отмена.
  await page.route(/\/api\/v1\/machines\/[^/]+\/harnesses\/opencode\/login(?:\?.*)?$/, async (route) => {
    const machineId = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.loginFor(machineId) });
      return;
    }
    if (method === 'POST') {
      api.loginCalls.push({ machine: machineId, method, resume: null });
      await route.fulfill({ headers: headers(), json: api.startLogin(machineId) });
      return;
    }
    if (method === 'PATCH') {
      const body = route.request().postDataJSON() as { resume?: boolean };
      const resume = body.resume === true;
      api.loginCalls.push({ machine: machineId, method, resume });
      await route.fulfill({ headers: headers(), json: api.setLoginResume(machineId, resume) });
      return;
    }
    if (method === 'DELETE') {
      api.loginCalls.push({ machine: machineId, method, resume: null });
      await route.fulfill({ headers: headers(), json: api.cancelLogin(machineId) });
      return;
    }
    return route.fallback();
  });

  const joinCode = {
    machine_id: '00000000-0000-4000-8000-0000000000d1',
    code: 'ABCD-EFGH-JKLM-NPQR-STUV-WXYZ-23',
    command: 'curl -fsSL https://example.invalid/install.sh | bash -s -- join --hub hub.example.internal:7443 --pin sha256:0000',
    expires_at: '2099-01-01T00:00:00.000Z'
  };
  await page.route(/\/api\/v1\/machines\/join-codes$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    await route.fulfill({ headers: headers(), json: joinCode });
  });
  await page.route(/\/api\/v1\/machines\/[^/]+\/join-code$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    await route.fulfill({ headers: headers(), json: joinCode });
  });
  await page.route(/\/api\/v1\/machines\/[^/]+\/pending$/, async (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback();
    await route.fulfill({ headers: headers(), status: 204, body: '' });
  });

  const managementReplies = new Map<string, { request: string; result: unknown }>();
  await page.route(/\/api\/v1\/machines\/[^/]+\/(archive|revoke)$/, async (route) => {
    const req = route.request();
    const parts = new URL(req.url()).pathname.split('/');
    const machine = parts[4]!;
    const action = parts[5]!;
    if (req.method() !== (action === 'archive' ? 'PUT' : 'POST')) return route.fallback();
    const key = req.headers()['idempotency-key'];
    const fail = (status: number, code: string) => route.fulfill({ status, headers: headers(), json: errorBody(code, 'Запрос отклонён') });
    if (!key) return fail(400, 'invalid_request');
    const body = req.postDataJSON() as Record<string, unknown>;
    api.machineManagementCalls.push({ machine, action, key, body });
    if (api.machineManagementFailure) return fail(api.machineManagementFailure === 'reauth_required' ? 403 : 409, api.machineManagementFailure);
    const request = JSON.stringify([machine, action, body]);
    const replay = managementReplies.get(key);
    if (replay) return replay.request === request ? route.fulfill({ headers: headers(), json: replay.result }) : fail(409, 'idempotency_conflict');
    const item = api.machines.get(machine);
    const card = item?.management;
    if (!item || !card) return fail(404, 'machine_not_found');
    if (card.access === 'pending') return fail(409, 'invalid_state');
    if (body.revision !== card.revision) return fail(409, 'version_conflict');
    if (action === 'archive') {
      if (typeof body.archived !== 'boolean') return fail(400, 'invalid_request');
      if (body.archived !== card.archived) item.management = { ...card, archived: body.archived, revision: card.revision + 1 };
    } else {
      if (body.confirm_machine_id !== machine || body.confirm_disconnect !== true) return fail(400, 'invalid_request');
      if (!card.revoke_supported) return fail(409, 'invalid_state');
      if (card.access === 'active') item.management = { ...card, access: 'revoked', revision: card.revision + 1 };
    }
    managementReplies.set(key, { request, result: item.management });
    await route.fulfill({ headers: headers(), json: item.management });
  });

  await page.route(/\/api\/v1\/machines\/[^/]+\/remote-work$/, async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const machineId = new URL(route.request().url()).pathname.split('/')[4]!;
    const machine = api.machines.get(machineId);
    if (!machine) {
      await route.fulfill({ status: 404, headers: headers(), json: errorBody('machine_not_found', 'Машина не найдена') });
      return;
    }
    const body = route.request().postDataJSON() as { accepts_remote_work: boolean };
    api.remoteWorkCalls.push({ machine: machineId, accepts: body.accepts_remote_work, key });
    if (api.remoteWorkFailStatus !== null) {
      await route.fulfill({ status: api.remoteWorkFailStatus, headers: headers(), json: errorBody('internal_error', 'Сбой') });
      return;
    }
    machine.accepts_remote_work = body.accepts_remote_work;
    await route.fulfill({ headers: headers(), json: { accepts_remote_work: body.accepts_remote_work } });
  });

  await page.route(/\/api\/v1\/updates(?:\?|$)/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const url = new URL(route.request().url());
    const limit = Math.max(1, Math.min(100, Number(url.searchParams.get('limit') ?? 50) || 50));
    const cursor = url.searchParams.get('cursor') ?? null;
    const machine = url.searchParams.get('machine') ?? null;
    const kind = url.searchParams.get('kind') ?? null;
    api.updatesCalls.push({ limit, cursor, machine, kind });
    const rows = api.updates
      .filter((item) => !machine || item.machine === machine)
      .filter((item) => !kind || item.kind === kind);
    const offset = cursor ? Number(cursor) || 0 : 0;
    const items = rows.slice(offset, offset + limit);
    const next = offset + limit < rows.length ? String(offset + limit) : null;
    await route.fulfill({ headers: headers(), json: { items, next_cursor: next } });
  });

  await page.route(/\/api\/v1\/hub-release\/check$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    api.hubReleaseCheckCalls += 1;
    await route.fulfill({ headers: headers(), json: api.hubRelease });
  });

  await page.route(/\/api\/v1\/hub-release\/apply$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { version?: string };
    if (!body.version || !/^\d+\.\d+\.\d+$/.test(body.version)) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректная версия') });
      return;
    }
    api.hubReleaseApplyCalls.push({ version: body.version, key });
    // Ход обновления в форме схемы 1: PWA читает его из того же ответа, что и настоящий хаб.
    api.hubRelease = {
      ...api.hubRelease,
      updater: {
        ...api.hubRelease.updater,
        available: true,
        reason: null,
        run: {
          schema: 1,
          id: 'run-local',
          from: api.hubRelease.current,
          target: body.version,
          state: 'applying',
          helper: null,
          steps: [],
          outcome: null,
          error_code: null,
          sticky_no_restore: false,
          started_at: new Date().toISOString(),
          finished_at: null
        }
      }
    };
    await route.fulfill({ status: 202, headers: headers(), json: { run_id: 'run-local' } });
  });

  await page.route(/\/api\/v1\/hub-release$/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: api.hubRelease });
  });

  await page.route('**/api/v1/spawn-whitelist', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.spawnWhitelistView() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    api.spawnWhitelistKeys.push(key);
    const body = route.request().postDataJSON() as { entries: { harness?: string; model?: string }[] | null };
    const entries = body.entries;
    const seen = new Set<string>();
    const valid = entries === null || (Array.isArray(entries) && entries.length <= 64 && entries.every((entry) => {
      if (!entry.harness || !entry.model || entry.model.length > 256) return false;
      const token = `${entry.harness}/${entry.model}`;
      if (seen.has(token)) return false;
      seen.add(token);
      return true;
    }));
    if (!valid) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('spawn_whitelist_invalid', 'Некорректный белый список') });
      return;
    }
    api.spawnWhitelist = entries as { harness: string; model: string }[] | null;
    await route.fulfill({ headers: headers(), json: api.spawnWhitelistView() });
  });

  await page.route('**/api/v1/routing-policy', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.routingPolicyView() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { policy: unknown | null; revision: number };
    const issue = api.routingPolicyIssue(body.policy ?? null);
    if (issue) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('routing_policy_invalid', issue) });
      return;
    }
    if (!api.saveRoutingPolicy(body.policy ?? null, body.revision)) {
      await route.fulfill({ status: 409, headers: headers(), json: errorBody('routing_policy_conflict', 'Политика уже изменена') });
      return;
    }
    hub.flush();
    await route.fulfill({ headers: headers(), json: api.routingPolicyView() });
  });

  await page.route('**/api/v1/search', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    try {
      await route.fulfill({ headers: headers(), json: api.search(route.request().postDataJSON()) });
    } catch (error) {
      const failure = error as { status: number; code: string; message: string };
      await route.fulfill({ status: failure.status, headers: headers(), json: errorBody(failure.code, failure.message) });
    }
  });

  await page.route('**/api/v1/routing-policy/preview', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const body = route.request().postDataJSON() as { task_type: string; level?: string; workdir?: string };
    try {
      const answer = api.previewRoutingPolicy(body.task_type, body.level, body.workdir);
      await route.fulfill({ headers: headers(), json: answer });
    } catch (error) {
      const failure = error as { status: number; code: string; message: string; details?: Record<string, unknown> };
      await route.fulfill({ status: failure.status, headers: headers(), json: errorBody(failure.code, failure.message, failure.details) });
    }
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/spawn-queue$/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    await route.fulfill({ headers: headers(), json: api.spawnQueueView(id) });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/spawn-queue\/[^/]+$/, async (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback();
    const parts = new URL(route.request().url()).pathname.split('/');
    const id = parts[4] ?? '';
    const queueId = parts.at(-1) ?? '';
    const answer = api.cancelSpawnQueue(id, queueId);
    hub.flush();
    await route.fulfill({ headers: headers(), json: answer });
  });

  await page.route(/\/api\/v1\/conversations\/[^/]+\/spawn-queue\/[^/]+\/start-now$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const parts = new URL(route.request().url()).pathname.split('/');
    const id = parts[4] ?? '';
    const queueId = parts.at(-2) ?? '';
    try {
      const answer = api.startSpawnQueueNow(id, queueId);
      hub.flush();
      await route.fulfill({ headers: headers(), json: answer });
    } catch (error) {
      const failure = error as { status: number; code: string; message: string; details?: Record<string, unknown> };
      await route.fulfill({ status: failure.status, headers: headers(), json: errorBody(failure.code, failure.message, failure.details) });
    }
  });

  await page.route('**/api/v1/prompt-suggestion-settings', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: { enabled: api.promptSuggestionsEnabled } });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    if (!route.request().headers()['idempotency-key']) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { enabled: boolean };
    api.setPromptSuggestionsEnabled(body.enabled);
    await route.fulfill({ headers: headers(), json: { enabled: api.promptSuggestionsEnabled } });
  });

  // Напоминания агентам: состояние живёт в маршруте, остальной FakeHub о нём не знает.
  let agentReminders = { plan_enabled: true, todo_enabled: true };
  await page.route('**/api/v1/agent-reminder-settings', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: agentReminders });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    if (!route.request().headers()['idempotency-key']) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    agentReminders = route.request().postDataJSON() as typeof agentReminders;
    await route.fulfill({ headers: headers(), json: agentReminders });
  });

  // Дни оплаты подписок: мок считает ближайшую дату сам, хаб делает то же в billing.rs.
  const billingLabels: Record<string, string> = { claude: 'Claude Max', codex: 'ChatGPT', opencode: 'OpenCode Go', kimi: 'Kimi' };
  const payDays: Record<string, number | null> = { claude: null, codex: null, opencode: null, kimi: null };
  const billingView = () => {
    const now = new Date();
    const today = Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate());
    const iso = (ms: number) => new Date(ms).toISOString().slice(0, 10);
    const inMonth = (year: number, month: number, day: number) => Date.UTC(year, month, Math.min(day, new Date(Date.UTC(year, month + 1, 0)).getUTCDate()));
    return {
      timezone: 'UTC',
      today: iso(today),
      providers: Object.keys(billingLabels).map((provider) => {
        const day = payDays[provider] ?? null;
        if (day === null) return { provider, label: billingLabels[provider], pay_day: null, next_payment_on: null, days_left: null };
        const d = new Date(today);
        let next = inMonth(d.getUTCFullYear(), d.getUTCMonth(), day);
        if (next < today) next = inMonth(d.getUTCFullYear(), d.getUTCMonth() + 1, day);
        return { provider, label: billingLabels[provider], pay_day: day, next_payment_on: iso(next), days_left: Math.round((next - today) / 86_400_000) };
      }),
    };
  };
  await page.route('**/api/v1/provider-billing', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: billingView() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    if (!route.request().headers()['idempotency-key']) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { provider: string; pay_day: number | null };
    if (!(body.provider in billingLabels) || (body.pay_day !== null && !(Number.isInteger(body.pay_day) && body.pay_day >= 1 && body.pay_day <= 31))) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('provider_billing_invalid', 'Некорректный день оплаты') });
      return;
    }
    payDays[body.provider] = body.pay_day;
    await route.fulfill({ headers: headers(), json: billingView() });
  });

  await page.route('**/api/v1/claude-auto-memory-settings', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: { claude_auto_memory: api.claudeAutoMemory } });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    if (!route.request().headers()['idempotency-key']) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { claude_auto_memory: 'on' | 'off' };
    api.claudeAutoMemory = body.claude_auto_memory;
    await route.fulfill({ headers: headers(), json: { claude_auto_memory: api.claudeAutoMemory } });
  });

  // Общая память: те же отказы и формы, что у хаба. Домен обязателен в каждом запросе.
  const memoryFail = async (route: Route, error: unknown) => {
    if (!(error instanceof FakeMemoryError)) throw error;
    await route.fulfill({ status: error.status, headers: headers(), json: errorBody(error.code, error.message, error.details) });
  };
  await page.route(/\/api\/v1\/memory(?:\?.*)?$/, async (route) => {
    const request = route.request();
    try {
      if (request.method() === 'GET') {
        await route.fulfill({ headers: headers(), json: api.listMemory(new URL(request.url()).searchParams) });
      } else if (request.method() === 'POST') {
        await route.fulfill({ status: 201, headers: headers(), json: api.createMemory(request.postDataJSON()) });
      } else return route.fallback();
    } catch (error) { await memoryFail(route, error); }
  });
  await page.route(/\/api\/v1\/memory\/usage(?:\?.*)?$/, async (route) => {
    const request = route.request();
    try { await route.fulfill({ headers: headers(), json: api.memoryUsage(new URL(request.url()).searchParams) }); }
    catch (error) { await memoryFail(route, error); }
  });
  await page.route(/\/api\/v1\/memory\/[^/?]+(?:\?.*)?$/, async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const id = url.pathname.split('/').at(-1) ?? '';
    try {
      if (request.method() === 'GET') await route.fulfill({ headers: headers(), json: api.getMemory(id, url.searchParams.get('domain')) });
      else if (request.method() === 'PUT') await route.fulfill({ headers: headers(), json: api.updateMemory(id, request.postDataJSON()) });
      else if (request.method() === 'DELETE') { api.deleteMemory(id, url.searchParams.get('domain')); await route.fulfill({ status: 204, headers: headers() }); }
      else return route.fallback();
    } catch (error) { await memoryFail(route, error); }
  });
  await page.route(/\/api\/v1\/memory\/[^/?]+\/(?:archive|restore)$/, async (route) => {
    const request = route.request();
    const parts = new URL(request.url()).pathname.split('/');
    const action = parts.at(-1);
    const id = parts.at(-2) ?? '';
    try {
      const body = request.postDataJSON();
      await route.fulfill({ headers: headers(), json: action === 'archive' ? api.archiveMemory(id, body) : api.restoreMemory(id, body) });
    } catch (error) { await memoryFail(route, error); }
  });
  await page.route(/\/api\/v1\/memory\/[^/?]+\/revisions(?:\?.*)?$/, async (route) => {
    const url = new URL(route.request().url());
    const id = url.pathname.split('/').at(-2) ?? '';
    try { await route.fulfill({ headers: headers(), json: api.memoryRevisions(id, url.searchParams.get('domain')) }); }
    catch (error) { await memoryFail(route, error); }
  });

  await page.route('**/api/v1/hibernate-settings', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: { idle_minutes: api.hibernateIdleMinutes } });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    if (!route.request().headers()['idempotency-key']) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as { idle_minutes: number | null };
    api.setHibernateIdleMinutes(body.idle_minutes);
    await route.fulfill({ headers: headers(), json: { idle_minutes: api.hibernateIdleMinutes } });
  });

  await page.route('**/api/v1/message-snippets**', async (route) => {
    const method = route.request().method();
    const url = new URL(route.request().url());
    const tail = url.pathname.replace('/api/v1/message-snippets', '');
    if (method === 'GET' && !tail) {
      await route.fulfill({
        headers: headers(),
        json: api.listMessageSnippets(url.searchParams.get('scope') ?? 'global', url.searchParams.get('project_key') ?? '')
      });
      return;
    }
    if (method === 'POST' && !tail) {
      await route.fulfill({ status: 201, headers: headers(), json: api.createMessageSnippet(route.request().postDataJSON() as never) });
      return;
    }
    if (method === 'PUT' && tail === '/order') {
      await route.fulfill({ headers: headers(), json: api.reorderMessageSnippets(route.request().postDataJSON() as never) });
      return;
    }
    const id = tail.replace(/^\//, '');
    if (method === 'PATCH' && id) {
      await route.fulfill({ headers: headers(), json: api.patchMessageSnippet(id, route.request().postDataJSON() as never) });
      return;
    }
    if (method === 'DELETE' && id) {
      await route.fulfill({ status: 204, headers: headers(), body: '' });
      return;
    }
    return route.fallback();
  });

  await page.route('**/api/v1/subscriptions', async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: { subscriptions: api.subscriptions } });
  });

  await page.route(/\/api\/v1\/limits(?:\?|$)/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const url = new URL(route.request().url());
    const provider = url.searchParams.get('provider');
    const account = url.searchParams.get('account');
    const rows = api.limits.filter((row) =>
      (!provider || row.provider === provider)
      && (!account || (row.account ?? 'owner') === account)
    );
    await route.fulfill({ headers: headers(), json: rows });
  });

  await page.route('**/api/v1/limit-display', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.limitDisplayView() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    let body: unknown;
    try {
      body = route.request().postDataJSON();
    } catch {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректное тело') });
      return;
    }
    try {
      const saved = api.putLimitDisplay(body, route.request().headers()['idempotency-key'] ?? null);
      await route.fulfill({ headers: headers(), json: saved });
    } catch (error) {
      if (!(error instanceof FakeLimitDisplayError)) throw error;
      await route.fulfill({ status: error.status, headers: headers(), json: errorBody(error.code, error.message, error.details) });
    }
  });

  const limitSourceKey = (value: unknown): boolean => {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
    const key = value as Record<string, unknown>;
    if (Object.keys(key).length !== 3 || typeof key.machine_id !== 'string' || typeof key.harness !== 'string') return false;
    const group = key.group;
    if (typeof group !== 'object' || group === null || Array.isArray(group)) return false;
    const kind = (group as { kind?: unknown }).kind;
    if (kind === 'native') return Object.keys(group).length === 1;
    if (kind === 'prefix') {
      const prefix = (group as { prefix?: unknown }).prefix;
      return Object.keys(group).length === 2 && typeof prefix === 'string' && prefix.length > 0;
    }
    return false;
  };
  const limitSourceAction = (value: unknown): boolean => {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
    const action = value as Record<string, unknown>;
    if (action.kind === 'auto' || action.kind === 'outside') return Object.keys(action).length === 1;
    return action.kind === 'pair' && Object.keys(action).length === 3 && typeof action.subscription === 'string' && typeof action.account === 'string';
  };
  const limitSourcePreviewBody = (value: unknown): boolean => {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
    const body = value as Record<string, unknown>;
    return Object.keys(body).length === 3 && Number.isInteger(body.revision) && limitSourceKey(body.key) && limitSourceAction(body.action);
  };
  const limitSourcePutBody = (value: unknown): boolean => {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
    const body = value as Record<string, unknown>;
    return Object.keys(body).length === 4 && Number.isInteger(body.revision) && typeof body.preview_id === 'string'
      && limitSourceKey(body.key) && limitSourceAction(body.action);
  };
  const limitSourceFailure = async (route: Route, error: unknown) => {
    if (!(error instanceof FakeLimitSourceError)) throw error;
    await route.fulfill({ status: error.status, headers: headers(), json: errorBody(error.code, error.message, error.details) });
  };

  await page.route('**/api/v1/limit-sources/preview', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    let body: unknown;
    try {
      body = route.request().postDataJSON();
    } catch {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    if (!limitSourcePreviewBody(body)) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    api.limitSources.calls.push({ kind: 'preview', body: structuredClone(body) });
    await api.takeLimitSourceGate('preview');
    try {
      await route.fulfill({
        headers: headers(),
        json: api.limitSources.preview(body as Parameters<typeof api.limitSources.preview>[0])
      });
    } catch (error) {
      await limitSourceFailure(route, error);
    }
  });

  await page.route('**/api/v1/limit-sources', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      api.limitSources.calls.push({ kind: 'get' });
      await api.takeLimitSourceGate('get');
      await route.fulfill({ headers: headers(), json: api.limitSources.view() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    let body: unknown;
    try {
      body = route.request().postDataJSON();
    } catch {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    if (!limitSourcePutBody(body)) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректный запрос') });
      return;
    }
    api.limitSources.calls.push({ kind: 'put', key, body: structuredClone(body) });
    await api.takeLimitSourceGate('put');
    try {
      const result = api.limitSources.put(body as Parameters<typeof api.limitSources.put>[0], key);
      if (result.applied) api.limitSourcesSaveApplied += 1;
      if (result.applied && api.limitSourcesDropPutResponseOnce) {
        api.limitSourcesDropPutResponseOnce = false;
        await route.abort('failed');
        return;
      }
      await route.fulfill({ headers: headers(), json: result.view });
    } catch (error) {
      await limitSourceFailure(route, error);
    }
  });

  const goFailure = async (route: Route, error: unknown) => {
    if (!(error instanceof FakeGoAccountsError)) throw error;
    if (error.status === 0) {
      await route.abort('failed');
      return;
    }
    await route.fulfill({
      status: error.status,
      headers: headers(),
      json: errorBody(error.code, error.message, error.details)
    });
  };
  const goMissingBody = Symbol('go-invalid-body');
  const goJson = async (route: Route): Promise<unknown> => {
    try {
      return route.request().postDataJSON();
    } catch {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Некорректное тело') });
      return goMissingBody;
    }
  };
  const goMutation = async (
    route: Route,
    run: (body: unknown, key: string, account?: string) => unknown,
    account?: string
  ) => {
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = await goJson(route);
    if (body === goMissingBody) return;
    try {
      await route.fulfill({ headers: headers(), json: run(body, key, account) });
    } catch (error) {
      await goFailure(route, error);
    }
  };

  await page.route(/\/api\/v1\/go-accounts(?:\?|$)/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: api.goAccounts.view() });
  });
  await page.route('**/api/v1/go-accounts/conversion/preview', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const body = await goJson(route);
    if (body === goMissingBody) return;
    try {
      await route.fulfill({ headers: headers(), json: api.goAccounts.previewConversion(body) });
    } catch (error) {
      await goFailure(route, error);
    }
  });
  await page.route('**/api/v1/go-accounts/conversion/confirm', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    await goMutation(route, (body, key) => api.goAccounts.confirmConversion(body, key));
  });
  await page.route(/\/api\/v1\/go-accounts\/[^/]+\/permissions$/, async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    const account = decodeURIComponent(parts[4] ?? '');
    await goMutation(
      route,
      (body, key, name) => api.goAccounts.putPermissions(name ?? '', body, key),
      account
    );
  });
  await page.route('**/api/v1/go-selection-settings', async (route) => {
    if (route.request().method() !== 'PUT') return route.fallback();
    await goMutation(route, (body, key) => api.goAccounts.putTurnCost(body, key));
  });

  await page.route('**/api/v1/limit-settings', async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: api.limitSettingsView() });
      return;
    }
    if (method !== 'PUT') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    api.limitSettingsKeys.push(key);
    const body = route.request().postDataJSON() as { settings: { warn_remaining_pct?: number; danger_remaining_pct?: number; reserve_remaining_pct?: number } | null };
    const settings = body.settings;
    const percent = (value: unknown) => Number.isInteger(value) && (value as number) >= 0 && (value as number) <= 99;
    const valid = settings === null || (
      settings !== undefined
      && percent(settings.warn_remaining_pct)
      && percent(settings.danger_remaining_pct)
      && percent(settings.reserve_remaining_pct)
      && settings.danger_remaining_pct! <= settings.warn_remaining_pct!
    );
    if (!valid) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('limit_settings_invalid', 'Некорректные пороги лимитов') });
      return;
    }
    api.limitSettings = settings as typeof api.limitSettings;
    await route.fulfill({ headers: headers(), json: api.limitSettingsView() });
  });

  await page.route(/\/api\/v1\/schedules$/, async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      await route.fulfill({ headers: headers(), json: [...api.schedules.values()] });
      return;
    }
    if (method !== 'POST') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const body = route.request().postDataJSON() as Parameters<typeof api.createSchedule>[0];
    if (body?.target?.kind === 'session_report' && api.scheduleTargetError) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('schedule_invalid', api.scheduleTargetError, { field: 'target' }) });
      return;
    }
    if (!body?.name || !body.cron || !body.prompt || !body.target) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('schedule_invalid', 'Некорректное расписание') });
      return;
    }
    await route.fulfill({ headers: headers(), json: api.createSchedule(body, key) });
  });

  await page.route(/\/api\/v1\/schedules\/defaults$/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await route.fulfill({ headers: headers(), json: { timezone: api.scheduleOwnerTimezone } });
  });

  await page.route(/\/api\/v1\/schedules\/preview$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const body = route.request().postDataJSON() as { cron?: string; count?: number };
    if (!body?.cron || api.scheduleNextFires(body.cron, 1).length === 0) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('schedule_invalid', 'Некорректное выражение cron') });
      return;
    }
    await route.fulfill({ headers: headers(), json: api.scheduleNextFires(body.cron, Math.max(1, Math.min(20, body.count ?? 5))) });
  });

  for (const action of ['pause', 'resume'] as const) {
    await page.route(new RegExp(`/api/v1/schedules/[^/]+/${action}$`), async (route) => {
      if (route.request().method() !== 'POST') return route.fallback();
      const key = route.request().headers()['idempotency-key'];
      if (!key) {
        await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
        return;
      }
      const id = new URL(route.request().url()).pathname.split('/')[4] ?? '';
      try {
        await route.fulfill({ headers: headers(), json: api.setScheduleEnabled(id, action === 'resume', key) });
      } catch {
        await route.fulfill({ status: 404, headers: headers(), json: errorBody('not_found', 'Расписание не найдено') });
      }
    });
  }

  await page.route(/\/api\/v1\/schedules\/[^/]+\/run$/, async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const key = route.request().headers()['idempotency-key'];
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    const id = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    const body = (route.request().postDataJSON() ?? {}) as { run_anyway?: boolean; report_conversation_id?: string };
    const target = api.schedules.get(id)?.target;
    if (body.report_conversation_id && !(target?.kind === 'session_report' && target.conversation_id === body.report_conversation_id)) {
      await route.fulfill({ status: 422, headers: headers(), json: errorBody('schedule_invalid', 'Некорректное расписание', { field: 'target' }) });
      return;
    }
    try {
      await route.fulfill({ headers: headers(), json: api.runSchedule(id, key, body.run_anyway === true) });
    } catch {
      await route.fulfill({ status: 404, headers: headers(), json: errorBody('not_found', 'Расписание не найдено') });
    }
  });

  await page.route(/\/api\/v1\/schedules\/[^/]+\/runs(?:\?.*)?$/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const url = new URL(route.request().url());
    const id = url.pathname.split('/')[4] ?? '';
    try {
      await route.fulfill({ headers: headers(), json: api.scheduleRunPage(id, url.searchParams.get('cursor') ?? undefined, Number(url.searchParams.get('limit') ?? 100)) });
    } catch {
      await route.fulfill({ status: 404, headers: headers(), json: errorBody('not_found', 'Расписание не найдено') });
    }
  });

  await page.route(/\/api\/v1\/schedules\/(?!preview$|defaults$)[^/]+$/, async (route) => {
    const method = route.request().method();
    const id = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
    const key = route.request().headers()['idempotency-key'];
    if (method === 'GET') {
      try { await route.fulfill({ headers: headers(), json: api.getSchedule(id) }); }
      catch { await route.fulfill({ status: 404, headers: headers(), json: errorBody('not_found', 'Расписание не найдено') }); }
      return;
    }
    if (!key) {
      await route.fulfill({ status: 400, headers: headers(), json: errorBody('invalid_request', 'Нужен Idempotency-Key') });
      return;
    }
    try {
      if (method === 'PATCH') {
        const body = route.request().postDataJSON() as Parameters<typeof api.patchSchedule>[1];
        await route.fulfill({ headers: headers(), json: api.patchSchedule(id, body, key) });
      } else if (method === 'DELETE') {
        api.deleteSchedule(id, key);
        await route.fulfill({ headers: headers(), json: api.getScheduleOrNull(id) ?? { id } });
      } else return route.fallback();
    } catch (error) {
      const conflict = error instanceof Error && error.name === 'FakeScheduleConflict';
      await route.fulfill({
        status: conflict ? 409 : 404,
        headers: headers(),
        json: errorBody(conflict ? 'schedule_revision_conflict' : 'not_found', conflict ? 'Расписание изменено с другого устройства' : 'Расписание не найдено',
          conflict ? { current_revision: (error as { current?: number }).current } : undefined)
      });
    }
  });

  await page.route(/\/api\/v1\/presets(?:\?.*)?$/, async (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      const purpose = new URL(route.request().url()).searchParams.get('purpose') === 'nudge' ? 'nudge' : 'instructions';
      await route.fulfill({ headers: headers(), json: api.presetList(purpose) });
      return;
    }
    if (method === 'POST') {
      const body = route.request().postDataJSON() as { title?: string; description?: string | null; text?: string; purpose?: 'instructions' | 'nudge' };
      const purpose = body.purpose === 'nudge' ? 'nudge' : 'instructions';
      const error = validatePresetBody(body, api, null);
      if (error) {
        await route.fulfill({ status: error.status, headers: headers(), json: errorBody(error.code, error.message, error.details) });
        return;
      }
      const id = api.id();
      const text = body.text!.trim();
      const record = {
        id,
        kind: 'custom' as const,
        purpose,
        title: body.title!.trim(),
        description: (body.description ?? '').trim(),
        revision: 1,
        text_bytes: new TextEncoder().encode(text).length,
        text,
        created: { by: 'owner', conversation_id: null, conversation_title: null, at: new Date().toISOString() },
        last_edit: null,
        used_by: 0
      };
      api.presets.set(id, record);
      hub.append('conversations', { kind: 'instruction_preset_changed', payload: { preset: api.presetSummary(record), deleted: false } });
      hub.flush();
      await route.fulfill({ status: 201, headers: headers(), json: { ...api.presetSummary(record), text } });
      return;
    }
    await route.fallback();
  });

  await page.route(/\/api\/v1\/presets\/[^/]+$/, async (route) => {
    const url = new URL(route.request().url());
    const id = url.pathname.split('/').at(-1) ?? '';
    const method = route.request().method();
    const purpose = url.searchParams.get('purpose') === 'nudge' ? 'nudge' : 'instructions';
    const builtinNudge = purpose === 'nudge' && id === 'nudge_default'
      ? { id: 'nudge_default', kind: 'nudge' as const, purpose: 'nudge' as const, title: 'Продолжай (английский)', description: '', revision: null, text_bytes: null, text: NUDGE_BUILTIN_TEXT, created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null }, last_edit: null, used_by: 0 }
      : undefined;
    const stored = builtinNudge ?? api.presets.get(id) ?? (id === 'clean' || id === 'owner' ? builtinPreset(api, id) : undefined);
    if (method === 'GET') {
      if (!stored || (stored as { purpose?: string }).purpose !== purpose) {
        await route.fulfill({ status: 404, headers: headers(), json: errorBody('preset_not_found', 'Пресет не найден') });
        return;
      }
      await route.fulfill({ headers: headers(), json: { ...api.presetSummary(stored), text: stored.text } });
      return;
    }
    if (!stored || stored.kind !== 'custom' || (stored as { purpose?: string }).purpose !== purpose) {
      await route.fulfill({ status: stored && (stored as { purpose?: string }).purpose === purpose ? 409 : 404, headers: headers(), json: stored && (stored as { purpose?: string }).purpose === purpose ? errorBody('preset_builtin', 'Встроенный пресет нельзя изменить или удалить') : errorBody('preset_not_found', 'Пресет не найден') });
      return;
    }
    if (method === 'DELETE') {
      api.applyPresetDeletion(id);
      await route.fulfill({ status: 204, headers: headers() });
      return;
    }
    if (method === 'PATCH') {
      const body = route.request().postDataJSON() as { title?: string; description?: string | null; text?: string; base_revision?: number };
      if (body.base_revision !== stored.revision) {
        await route.fulfill({ status: 409, headers: headers(), json: errorBody('preset_revision_conflict', 'Пресет уже изменён', { current_revision: stored.revision }) });
        return;
      }
      const merged = {
        title: body.title !== undefined ? body.title : stored.title,
        description: body.description !== undefined ? (body.description ?? '') : stored.description,
        text: body.text !== undefined ? body.text : stored.text ?? ''
      };
      const error = validatePresetBody(merged, api, id);
      if (error) {
        await route.fulfill({ status: error.status, headers: headers(), json: errorBody(error.code, error.message, error.details) });
        return;
      }
      const text = merged.text.trim();
      stored.title = merged.title.trim();
      stored.description = (merged.description ?? '').trim();
      stored.text = text;
      stored.text_bytes = new TextEncoder().encode(text).length;
      stored.revision = (stored.revision ?? 0) + 1;
      hub.append('conversations', { kind: 'instruction_preset_changed', payload: { preset: api.presetSummary(stored), deleted: false } });
      hub.flush();
      await route.fulfill({ headers: headers(), json: { ...api.presetSummary(stored), text } });
      return;
    }
    await route.fallback();
  });

  await page.route('**/api/v1/conversations/*/runs/*', async (route) => {    if (route.request().method() !== 'GET') return route.fallback();
    const runId = new URL(route.request().url()).pathname.split('/').at(-1) ?? '';
    const info = api.runs.get(runId);
    if (!info) {
      await route.fulfill({
        status: 404,
        headers: headers(),
        json: errorBody('not_found', 'Run not found')
      });
      return;
    }
    await route.fulfill({ headers: headers(), json: info });
  });

  await page.route(/\/api\/v1\/plan\?/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const orchestrator = new URL(route.request().url()).searchParams.get('orchestrator') ?? '';
    if (!api.list.has(orchestrator)) {
      await route.fulfill({ status: 404, headers: headers(), json: errorBody('not_found', 'Conversation not found') });
      return;
    }
    await route.fulfill({ headers: headers(), json: api.planView(orchestrator) });
  });

  await page.route('**/api/v1/conversations/*/delegation', async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    const list = api.delegations.get(id) ?? [];
    await route.fulfill({ headers: headers(), json: list });
  });

  await page.route('**/api/v1/machines/*/workdirs/recent', async (route) => {
    await route.fulfill({ headers: headers(), json: { workdirs: ['/srv/canterlot', '/srv/notes'] } });
  });

  await page.route('**/api/v1/machines/*/claude-histories?*', async (route) => {
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    api.historyCalls.push({ machine: parts[4] ?? '', workdir: url.searchParams.get('workdir') ?? '' });
    await route.fulfill({ headers: headers(), json: { histories: api.claudeHistoryItems } });
  });

  await page.route('**/api/v1/machines/*/workdirs/suggest?*', async (route) => {
    const path = new URL(route.request().url()).searchParams.get('path') ?? '';
    await route.fulfill({ headers: headers(), json: api.suggestWorkdirs(path) });
  });

  await page.route(/\/api\/v1\/machines\/[^/]+\/owner-instructions\/file.*/, async (route) => {
    const url = new URL(route.request().url());
    const kind = url.searchParams.get('kind') ?? '';
    const project = url.searchParams.get('project') ?? '';
    const name = url.searchParams.get('name') ?? '';
    const key = kind === 'memory_index' ? `memory_index:${project}` : kind === 'memory_file' ? `memory_file:${project}:${name}` : kind;
    const found = api.ownerFiles.get(key);
    if (!found) {
      await route.fulfill({ headers: headers(), json: { kind, harness: 'claude', path: '', present: false, size: 0, mtime: null, truncated: false, content: '', files: [] } });
      return;
    }
    await route.fulfill({ headers: headers(), json: found });
  });

  await page.route(/\/api\/v1\/machines\/[^/]+\/owner-instructions\/?(\?.*)?$/, async (route) => {
    if (!route.request().url().includes('/owner-instructions/file')) {
      await route.fulfill({ headers: headers(), json: api.ownerOverview });
    } else {
      await route.fallback();
    }
  });

  const secretFailure = (err: unknown) => {
    const failure = err as { status?: number; code?: string; message?: string };
    return {
      status: failure.status ?? 500,
      headers: headers(),
      json: { code: failure.code ?? 'internal', message: failure.message ?? 'Ошибка секрета' }
    };
  };

  await page.route('**/api/v1/secret-requests/*/answer', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    try {
      const body = route.request().postDataJSON() as { value?: unknown; decline?: unknown };
      const answer = body.decline === true ? { decline: true as const } : { value: String(body.value ?? '') };
      const view = api.answerSecretRequest(id, answer);
      await route.fulfill({ headers: headers(), json: view });
    } catch (err) {
      await route.fulfill(secretFailure(err));
    }
  });

  await page.route('**/api/v1/secret-requests/*/revoke', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const id = new URL(route.request().url()).pathname.split('/')[4] ?? '';
    try {
      await route.fulfill({ headers: headers(), json: api.revokeSecretRequest(id) });
    } catch (err) {
      await route.fulfill(secretFailure(err));
    }
  });

  const decisions = api.decisions;

  await page.route('**/api/v1/conversations/*/requests/*/decision', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback();
    const url = new URL(route.request().url());
    const parts = url.pathname.split('/');
    const convId = parts[4] ?? '';
    const reqId = parts[6] ?? '';
    const key = route.request().headers()['idempotency-key'] ?? '';
    const body = route.request().postDataJSON() as Record<string, unknown>;

    let isClosed = false;
    let closedReason = 'closed';
    for (const ev of hub.log(`conversation:${convId}`)) {
      const p = ev.payload as Record<string, unknown>;
      if (String(p?.request_id ?? '') === reqId && ev.kind === 'request_closed') {
        isClosed = true;
        closedReason = String(p.reason ?? 'closed');
      }
    }

    if (isClosed) {
      await route.fulfill({
        status: 409,
        headers: headers(),
        json: {
          error: {
            code: 'request_not_open',
            message: 'Запрос уже закрыт',
            scope: 'delivery',
            retry: 'explicit_new_operation',
            correlation_id: '00000000-0000-4000-8000-0000000000c2',
            details: {
              current_state: 'closed_without_decision',
              reason: closedReason
            }
          }
        }
      });
      return;
    }

    const existing = decisions.get(reqId);
    if (existing) {
      if (JSON.stringify(existing.decision) === JSON.stringify(body)) {
        await route.fulfill({
          status: 200,
          headers: headers(),
          json: {
            request_id: reqId,
            winner_decision_id: existing.winnerId,
            state: 'decision_saved',
            decision: existing.decision
          }
        });
        return;
      } else {
        await route.fulfill({
          status: 409,
          headers: headers(),
          json: {
            error: {
              code: 'decision_conflict',
              message: 'Решение уже принято другим участником',
              scope: 'delivery',
              retry: 'explicit_new_operation',
              correlation_id: '00000000-0000-4000-8000-0000000000c1',
              details: {
                winner_decision_id: existing.winnerId,
                winner_decision: existing.decision,
                current_state: 'decision_saved'
              }
            }
          }
        });
        return;
      }
    }

    const winnerId = crypto.randomUUID();
    decisions.set(reqId, { winnerId, decision: body, key });

    hub.append(`conversation:${convId}`, {
      kind: 'request_decided',
      conversation_id: convId,
      payload: {
        request_id: reqId,
        winner_decision_id: winnerId,
        decision: body
      }
    });
    hub.flush();

    if (api.decisionAutoProgress === true) {
      setTimeout(() => {
        hub.append(`conversation:${convId}`, {
          kind: 'request_transmitting',
          conversation_id: convId,
          payload: { request_id: reqId }
        });
        hub.flush();

        setTimeout(() => {
          hub.append(`conversation:${convId}`, {
            kind: 'request_closed',
            conversation_id: convId,
            payload: { request_id: reqId, reason: 'applied' }
          });
          const detail = api.details.get(convId);
          if (detail) {
            detail.activity = {
              state: 'idle',
              evidence: {},
              since: new Date().toISOString()
            };
          }
          hub.flush();
        }, 120);
      }, 120);
    } else if (api.decisionAutoProgress === 'transmitting') {
      // Пауза держит «сохранено хабом» видимым: за 120 мс нагруженная страница
      // применяет оба события в одном кадре и промежуточный этап не отрисовывается.
      setTimeout(() => {
        hub.append(`conversation:${convId}`, {
          kind: 'request_transmitting',
          conversation_id: convId,
          payload: { request_id: reqId }
        });
        hub.flush();
      }, 1500);
    }

    await route.fulfill({
      status: 200,
      headers: headers(),
      json: {
        request_id: reqId,
        winner_decision_id: winnerId,
        state: 'decision_saved',
        decision: body
      }
    });
  });
  // Как у настоящего хаба: без сеанса каждый путь, кроме публичных путей входа, отвечает 401.
  await page.route('**/api/v1/**', async (route) => {
    if (hub.auth.signedIn || new URL(route.request().url()).pathname.startsWith('/api/v1/auth/')) return route.fallback();
    await hub.auth.refuse(route);
  });
  // Присутствие: последний обработчик выигрывает у общего 401 выше.
  await page.route('**/api/v1/presence', async (route) => {
    if (!hub.auth.signedIn) return hub.auth.refuse(route);
    if (route.request().method() !== 'POST') return route.fallback();
    const body = route.request().postDataJSON() as { conversation_id?: unknown; visible?: unknown };
    if (typeof body?.conversation_id !== 'string' || typeof body.visible !== 'boolean') {
      return route.fulfill({ status: 400, json: errorBody('invalid_request', 'Некорректная отметка') });
    }
    hub.presence.push({ conversation_id: body.conversation_id, visible: body.visible, at: Date.now() });
    await route.fulfill({ status: 204 });
  });

  await installJobRoutes(page, hub, api);
  await installCloudRoutes(page, api);
}

function errorBody(code: string, message: string, details?: Record<string, unknown>): unknown {
  return {
    error: {
      code,
      message,
      scope: 'delivery',
      retry: 'explicit_new_operation',
      correlation_id: '00000000-0000-4000-8000-0000000000e8',
      ...(details ? { details } : {})
    }
  };
}

function builtinPreset(api: FakeHubApi, id: string) {
  return api.presets.get(id);
}

function validatePresetBody(
  body: { title?: string; description?: string | null; text?: string },
  api: FakeHubApi,
  selfId: string | null
): { status: number; code: string; message: string; details?: Record<string, unknown> } | null {
  const title = (body.title ?? '').trim();
  if (!title || title.length > 80 || /[\u0000-\u001f\u007f]/.test(title)) {
    return { status: 422, code: 'preset_invalid', message: 'Некорректный пресет', details: { field: 'title' } };
  }
  if ((body.description ?? '').length > 500) {
    return { status: 422, code: 'preset_invalid', message: 'Некорректный пресет', details: { field: 'description' } };
  }
  const text = (body.text ?? '').trim();
  if (!text) {
    return { status: 422, code: 'preset_invalid', message: 'Некорректный пресет', details: { field: 'text' } };
  }
  if (new TextEncoder().encode(text).length > 65_536) {
    return { status: 422, code: 'preset_invalid', message: 'Некорректный пресет', details: { field: 'text' } };
  }
  const clash = [...api.presets.values()].some(
    (preset) => preset.id !== selfId && preset.title.toLowerCase() === title.toLowerCase()
  );
  if (clash) {
    return { status: 409, code: 'preset_title_taken', message: 'Пресет с таким названием уже есть' };
  }
  if (selfId === null) {
    const customs = [...api.presets.values()].filter((preset) => preset.kind === 'custom').length;
    if (customs >= 100) {
      return { status: 409, code: 'preset_limit_reached', message: 'Слишком много пресетов' };
    }
  }
  return null;
}

function recount(api: FakeHubApi) {
  return api.recount();
}

/** Числа макетов 09/10, даты относительно дня запуска. */
export async function seedSecondaryScreens(page: Page, api: FakeHubApi, ids: { machine: string; pinned: string }, hubVersion = APP_VERSION) {
  const metrics = { machine_time_ms: Date.now(), cpu_cores: 8, cpu_permille: 240, mem_total_bytes: 32 * 1024 ** 3, mem_available_bytes: Math.round(19.2 * 1024 ** 3), load1_centi: 184, load5_centi: 162, load15_centi: 141, disks: [{ label: 'data', total_bytes: 295_000_000_000, free_bytes: 24_000_000_000 }, { label: 'root_0', total_bytes: 295_000_000_000, free_bytes: 200_000_000_000 }], executions: [] };
  const machine = api.machines.get(ids.machine)!;
  Object.assign(machine, { os: 'Linux · x86_64', availability: 'available', heartbeat_age_ms: 2000, availability_since: new Date(Date.now() - 3_600_000).toISOString(), metrics: { ...metrics, observed_at: new Date().toISOString() }, warnings: ['disk_usage_high'] });
  const historyRequests: URLSearchParams[] = [];
  await page.route('**/api/v1/config', r => r.fulfill({ json: { version: hubVersion, schema_version: 1, auth: {}, machines: { disk_warn_pct: 85, disk_warn_free_gb: 30, disk_critical_free_gb: 10, metrics_stale_after_secs: 90 }, limits: { max_attachment_bytes: 104_857_600, max_attachments_per_input: 10, upload_chunk_bytes: 8_388_608, max_input_text_bytes: 262_144, queue_limit: 100 }, defaults: { crunch_resume_text: 'продолжи с места остановки' }, sessions: { trash_retention_secs: 86_400 }, deployment: api.deployment, limit_thresholds: api.limitThresholds() } }));
  await page.route('**/api/v1/limits/history?*', r => {
    const query = new URL(r.request().url()).searchParams; historyRequests.push(query);
    const provider = query.get('provider') ?? 'claude';
    const speed = {
      claude: [{ provider: 'claude', model: 'claude-opus-5-5', today: { runs: 3, tokens_per_second: 68.4, first_token_ms: 2100 }, period: { runs: 41, tokens_per_second: 71.2, first_token_ms: 1900 } }],
      opencode: [{ provider: 'opencode', model: 'beam', today: { runs: 0, tokens_per_second: null, first_token_ms: null }, period: { runs: 12, tokens_per_second: 1240, first_token_ms: 420 } }]
    }[provider] ?? [];
    if (provider === 'opencode') return r.fulfill({ json: { series: [], usage: [], speed } });
    const start = new Date(query.get('from')!);
    const days = Array.from({ length: 7 }, (_, n) => { const date = new Date(start); date.setDate(date.getDate() + n); return date; });
    return r.fulfill({ json: {
      series: [{ provider, five_hour: days.map((date, n) => ({ observed_at: date.toISOString(), used_permille: 180 + n * 30, used_pct: 18 + n * 3 })), weekly: days.map((date, n) => ({ observed_at: date.toISOString(), used_permille: 560 + n * 60, used_pct: 56 + n * 6 })) }],
      usage: [{ day: new Intl.DateTimeFormat('en-CA', { timeZone: query.get('tz') ?? 'UTC' }).format(days.at(-1)!), conversation_id: ids.pinned, provider, agent: 'main', model: 'opus', input_tokens: 126000, output_tokens: 8400, cache_read_tokens: 1000, cache_write_tokens: 2000, weekly_delta_permille: 32, runs: 2, overlapped_runs: 0 }, { day: new Intl.DateTimeFormat('en-CA', { timeZone: query.get('tz') ?? 'UTC' }).format(days.at(-1)!), conversation_id: ids.pinned, provider, agent: 'agent-1', model: 'haiku', input_tokens: 18000, output_tokens: 1200, cache_read_tokens: 0, cache_write_tokens: 0, weekly_delta_permille: 2, runs: 1, overlapped_runs: 1 }],
      speed
    } });
  });
  return { metrics, historyRequests };
}
