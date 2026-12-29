import type { Page } from '@playwright/test';
import { createHash } from 'node:crypto';
import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import { FakeHub, FakeHubApi, seedConversation, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { expect, resizeViewport, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const SHOTS = process.env.PW_216_SHOTS === '1';
const SHOT_DIR = resolve(import.meta.dirname, '../../../.superpowers/screenshots/task278-inline-placeholder');

/**
 * Живая фраза — placeholder пустого поля, а не отдельная панель над ним.
 * Доказательство — placeholder при пустом настоящем значении; отсутствие
 * старой панели проверяется лишь попутно и само по себе ничего не доказывает.
 */
async function expectLivePlaceholder(page: Page, prefix: RegExp) {
  const field = page.getByRole('textbox', { name: 'Сообщение' });
  await expect(field, 'живое предложение в placeholder пустого поля').toHaveAttribute('placeholder', prefix, { timeout: 15_000 });
  await expect(field).toHaveValue('');
  await expect(page.locator('[data-next-offer]')).toHaveCount(0);
  return field;
}

/**
 * Живые события шлём только после настоящей подписки клиента на область разговора:
 * раньше подписки журнал дочитается реплеем, и ход честно не считается свежим.
 */
async function waitSubscribed(boot: Boot): Promise<void> {
  await expect
    .poll(() => boot.hub.subscribed(`conversation:${boot.id}`), {
      timeout: 15_000,
      message: 'клиент подписан на область разговора',
    })
    .toBe(true);
}

/** Полная фраза для диктора: текст элементов, на которые ссылается aria-describedby поля. */
async function describedText(page: Page): Promise<string> {
  return page.getByRole('textbox', { name: 'Сообщение' }).evaluate((el) =>
    (el.getAttribute('aria-describedby') ?? '')
      .split(/\s+/)
      .filter(Boolean)
      .map((id) => document.getElementById(id)?.textContent ?? '')
      .join(' '),
  );
}

async function shot(page: Page, name: string): Promise<void> {
  if (!SHOTS) return;
  await mkdir(SHOT_DIR, { recursive: true });
  await page.screenshot({ path: resolve(SHOT_DIR, name) });
}

const OWNER = '00000000-0000-4000-8000-0000000000e1';
const AT = '2026-12-14T09:00:00.000Z';

interface Boot {
  hub: FakeHub;
  api: FakeHubApi;
  id: string;
  execution: string;
  input: string;
  command: string;
  draftRevision: number;
  emptyFence: number;
}

function sha256(text: string): string {
  return createHash('sha256').update(text).digest('hex');
}

function markerView(
  blockId: string,
  text: string,
  source: {
    execution_id: string;
    input_command_id: string;
    input_id: string;
    consent_revision: number;
  },
  emptyRevision: number,
  rev = 1,
) {
  const open = '⟦next: ';
  const marker = text.lastIndexOf(open);
  const phraseStart = marker + open.length;
  const phraseEnd = text.lastIndexOf('⟧');
  const phrase = text.slice(phraseStart, phraseEnd);
  const encoder = new TextEncoder();
  const start = encoder.encode(text.slice(0, phraseStart)).length;
  const end = start + encoder.encode(phrase).length;
  const origin = {
    block_id: blockId,
    block_revision: rev,
    execution_id: source.execution_id,
    execution_generation: 1,
    input_command_id: source.input_command_id,
    input_id: source.input_id,
    consent_revision: source.consent_revision,
  };
  return {
    block_id: blockId,
    revision: rev,
    suggestion: {
      text: phrase,
      start,
      end,
      source: origin,
    },
    insert: {
      binding: 'a'.repeat(64),
      empty_revision: emptyRevision,
      source: origin,
    },
  };
}

function historyBlock(blockId: string, text: string, command: string, seq = '1', rev = 1) {
  return {
    kind: 'block' as const,
    id: blockId,
    block_kind: 'text' as const,
    content: text,
    content_bytes: new TextEncoder().encode(text).length,
    content_truncated: false,
    created_seq: seq,
    created_at: AT,
    rev,
    state: 'final',
    // Главный поток Pi помечается `orchestrator`, как и в настоящем журнале.
    agent: 'orchestrator',
    model: 'mock/m',
    tool_name: null,
    summary: null,
    parent_block_id: null,
    input_command_id: command,
    main_assistant_text: true,
  };
}

async function bootChat(page: Page, opts: { history?: string; harness?: 'pi' | 'codex' | 'opencode' } = {}): Promise<Boot> {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const harness = opts.harness ?? 'pi';
  const id = seedConversation(api, {
    title: 'Подсказка в ответе',
    harness: { id: harness, title: harness === 'pi' ? 'Pi' : harness === 'codex' ? 'Codex' : 'OpenCode', provider: harness },
    model: 'mock/m',
    permission_mode: 'owner',
    spawn_depth: 0,
    parent_id: null,
  });
  const execution = api.id();
  const input = api.id();
  const command = api.id();
  api.details.set(id, {
    ...api.details.get(id),
    execution: { execution_id: execution, generation: 1, state: 'running' },
    activity: { state: 'idle', evidence: {}, since: AT },
    settings: {
      effective: { model: 'mock/m', effort: 'medium', permission_mode: 'owner' },
      pending: null,
      rev: 1,
    },
  });
  const seeded = api.putDraft(id, { text: 'Черновик', attachment_ids: [], device_id: 'seed', base_revision: 0 });
  api.putDraft(id, { text: '', attachment_ids: [], device_id: 'seed', base_revision: seeded.revision });
  const draft = api.draft(id);
  const emptyFence = api.emptyFence(id);
  if (opts.history) {
    const block = api.id();
    const historyCommand = api.id();
    const historyInput = api.id();
    api.histories.set(id, [historyBlock(block, opts.history, historyCommand)]);
    api.blocks.set(block, { text: opts.history, rev: 1, state: 'final' });
    api.setInlineSuggestion(id, markerView(block, opts.history, {
      execution_id: execution,
      input_command_id: historyCommand,
      input_id: historyInput,
      consent_revision: 5,
    }, emptyFence));
  }
  await installChatRoutes(page, hub, api, OWNER);
  return { hub, api, id, execution, input, command, draftRevision: draft.revision, emptyFence };
}

interface SentInput {
  input: string;
  prompt: string;
  idempotencyKey: string;
}

/** Настоящая отправка из композера: перехват ответа POST inputs, чтобы живой ход вёл настоящий ввод. */
function watchSentInputs(page: Page): SentInput[] {
  const sent: SentInput[] = [];
  page.on('response', (response) => {
    void (async () => {
      const request = response.request();
      if (request.method() !== 'POST' || !/\/conversations\/[^/]+\/inputs$/.test(response.url())) return;
      const body = (await response.json()) as { id: string; idempotency_key: string };
      const sentBody = request.postDataJSON() as { content?: { type: string; text?: string }[] };
      const prompt = (sentBody.content ?? [])
        .filter((part) => part.type === 'text')
        .map((part) => part.text ?? '')
        .join('');
      sent.push({ input: body.id, prompt, idempotencyKey: body.idempotency_key });
    })();
  });
  return sent;
}

function liveEvents(
  boot: Boot,
  text: string,
  blockId: string,
  turn: { execution?: string; input?: string; command?: string; seq?: string; sent?: SentInput; inputSeq?: string } = {},
): void {
  const scope = `conversation:${boot.id}`;
  const execution = turn.execution ?? boot.execution;
  const sent = turn.sent;
  const input = sent?.input ?? turn.input ?? boot.input;
  const command = turn.command ?? boot.command;
  // Порядок настоящего хода Pi по журналу хаба: ввод, очередь и доставка, работа,
  // рассуждение и текст, финал без текста (тело собрано дельтой и сверяется по checksum),
  // свободная очередь, конец хода и простой. Очереди в derived_changed поля run_slot нет:
  // живёт только в queue_state_changed, как в схеме. Фазу хода даёт evidence derived_changed.
  const reasoningId = boot.api.id();
  boot.api.hub.append(scope, {
    kind: 'input_queued',
    conversation_id: boot.id,
    payload: {
      input_id: input,
      input_seq: turn.inputSeq ?? '1',
      idempotency_key: sent?.idempotencyKey ?? `live-${input}`,
      state: 'queued',
      content: [{ type: 'text', text: sent?.prompt ?? 'Вопрос' }],
    },
  });
  if (sent) {
    // Пустой черновик после настоящей отправки: putDraft сам ставит draft_changed в журнал.
    boot.api.putDraft(boot.id, { text: '', attachment_ids: [], device_id: 'seed', base_revision: 0 });
  }
  boot.api.setInlineSuggestion(boot.id, markerView(blockId, text, {
    execution_id: execution,
    input_command_id: command,
    input_id: input,
    consent_revision: 5,
  }, boot.api.emptyFence(boot.id), 3));
  boot.api.hub.append(scope, {
    kind: 'queue_state_changed',
    conversation_id: boot.id,
    payload: { pause_reasons: [], hold_reasons: [], run_slot: { dispatching: { input_id: input, attempt: 1, command_id: command } } },
  });
  for (const state of ['dispatched', 'on_machine', 'transmitting']) {
    boot.api.hub.append(scope, {
      kind: 'input_state_changed',
      conversation_id: boot.id,
      payload: { input_id: input, state, attempt: 1, command_id: command },
    });
  }
  boot.api.hub.append(scope, {
    kind: 'queue_state_changed',
    conversation_id: boot.id,
    payload: { pause_reasons: [], hold_reasons: [], run_slot: { running: { input_id: input, command_id: command } } },
  });
  boot.api.hub.append(scope, {
    kind: 'input_state_changed',
    conversation_id: boot.id,
    payload: { input_id: input, state: 'accepted', attempt: 1, command_id: command },
  });
  const working = {
    conversation_id: boot.id,
    activity: { state: 'working', evidence: { phase: 'awaiting_input' }, since: AT },
    unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    last_activity_at: AT,
    settings: { model: 'mock/m', effort: 'medium', permission_mode: 'owner' },
    crunch: { enabled: false },
    working_ms: 0,
  };
  boot.api.hub.append(scope, { kind: 'derived_changed', conversation_id: boot.id, payload: working });
  boot.api.hub.append(scope, {
    kind: 'block_started',
    conversation_id: boot.id,
    execution_id: execution,
    payload: {
      block_id: reasoningId,
      rev: 1,
      kind: 'reasoning',
      input_command_id: command,
      parent_block_id: null,
      agent: 'orchestrator',
      model: 'mock/m',
      tool_name: null,
      summary: null,
      approved_by: null,
      main_assistant_text: false,
    },
  });
  boot.api.hub.append(scope, {
    kind: 'block_started',
    conversation_id: boot.id,
    execution_id: execution,
    payload: {
      block_id: blockId,
      rev: 1,
      kind: 'text',
      input_command_id: command,
      parent_block_id: null,
      agent: 'orchestrator',
      model: 'mock/m',
      tool_name: null,
      summary: null,
      approved_by: null,
      main_assistant_text: true,
    },
  });
  boot.api.hub.append(scope, {
    kind: 'block_delta',
    conversation_id: boot.id,
    execution_id: execution,
    payload: { block_id: blockId, base_rev: 1, rev: 2, append: text },
  });
  boot.api.hub.append(scope, { kind: 'derived_changed', conversation_id: boot.id, payload: working });
  boot.api.hub.append(scope, {
    kind: 'block_final',
    conversation_id: boot.id,
    execution_id: execution,
    payload: { block_id: reasoningId, rev: 2, checksum: sha256(''), text_omitted: true, summary: null },
  });
  boot.api.hub.append(scope, {
    kind: 'block_final',
    conversation_id: boot.id,
    execution_id: execution,
    payload: { block_id: blockId, rev: 3, checksum: sha256(text), text_omitted: true, summary: null },
  });
  boot.api.hub.append(scope, {
    kind: 'queue_state_changed',
    conversation_id: boot.id,
    payload: { pause_reasons: [], hold_reasons: [], run_slot: 'free' },
  });
  boot.api.hub.append(scope, {
    kind: 'run_finished',
    conversation_id: boot.id,
    execution_id: execution,
    payload: { input_id: input, input_command_id: command },
  });
  boot.api.hub.append(scope, {
    kind: 'derived_changed',
    conversation_id: boot.id,
    payload: {
      conversation_id: boot.id,
      activity: { state: 'idle', evidence: {}, since: AT },
      unread_count: 0,
      queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
      last_activity_at: AT,
      settings: { model: 'mock/m', effort: 'medium', permission_mode: 'owner' },
      crunch: { enabled: false },
      working_ms: 0,
    },
  });
  boot.api.blocks.set(blockId, { text, rev: 3, state: 'final' });
  boot.api.blocks.set(reasoningId, { text: '', rev: 2, state: 'final' });
  boot.api.histories.set(boot.id, [...(boot.api.histories.get(boot.id) ?? []), historyBlock(blockId, text, command, turn.seq ?? '2', 3)]);
  boot.api.hub.flush();
}

async function contextChat(page: Page): Promise<Boot> {
  const boot = await bootChat(page, { history: 'Сохранённый ответ.' });
  const machine = boot.api.details.get(boot.id)!.machine as { id: string; name: string };
  Object.assign(seedMachine(boot.api, {
    ...machine,
    harnesses: [{ id: 'pi', title: 'Pi', provider: 'pi', models: [], permission_modes: ['owner'] }],
  }), { capabilities: ['compact_v1'] });
  boot.hub.dictation.status = { available: true, reason: null, mode: 'gpu', engine: 'warm' };
  return boot;
}

test('контекст Pi при открытии и возврате показывает новое окно до ввода', async ({ page }) => {
  const boot = await contextChat(page);
  const sent = watchSentInputs(page);
  boot.api.pushContext(boot.id, 300_000, 500_000);
  boot.hub.flush();
  await page.goto(`/c/${boot.id}`);
  const previous = page.getByRole('button', { name: 'Контекст: ост. 40%' });
  await expect(previous).toBeVisible();
  await waitSubscribed(boot);
  const scope = `conversation:${boot.id}`;
  const execution = boot.api.id();
  const next = { execution_id: execution, generation: 2, state: 'running' };
  boot.api.details.get(boot.id)!.execution = next;
  boot.hub.append(scope, {
    kind: 'execution_state_changed', conversation_id: boot.id, execution_id: execution,
    payload: { generation: 2, state: 'running', outcome: null },
  });
  boot.hub.flush();
  await expect(page.getByRole('button', { name: 'Контекст: Сжать' })).toBeVisible();
  const measure = (owner: string, window: number) => boot.hub.append(scope, {
    kind: 'context_changed', conversation_id: boot.id, execution_id: owner,
    payload: { tokens: 300_000, window_tokens: window },
  });
  measure(execution, 272_000);
  boot.hub.flush();
  const indicator = page.getByRole('button', { name: 'Контекст: ост. 0%' });
  await expect(indicator).toBeVisible();
  await page.reload();
  await expect(indicator).toBeVisible();
  await waitSubscribed(boot);
  measure(boot.execution, 500_000);
  boot.api.pushCompaction(boot.id, { ok: false });
  boot.hub.flush();
  await expect(page.locator('.feed')).toContainText('Сжатие контекста не удалось');
  await indicator.click();
  await expect(page.locator('[data-details]')).toContainText('300 тыс. из 272 тыс. токенов');
  await expect(page.getByRole('button', { name: 'Сжать контекст' })).toBeEnabled();
  expect(sent).toHaveLength(0);
});

test.describe('Сенсорный ввод', () => {
  test.use({ hasTouch: true });

  test('сжатие Pi в свёрнутом поле после возобновления без замера и подсказки', async ({ page }) => {
    const boot = await contextChat(page);
    const execution = { execution_id: boot.api.id(), generation: 2, state: 'running' };
    boot.api.details.get(boot.id)!.execution = execution;
    boot.api.inlineSuggestions.clear();
    const posts: string[] = [];
    page.on('request', (request) => {
      if (request.method() === 'POST' && /\/(compact|inputs)$/.test(request.url())) posts.push(request.url());
    });
    const snapshot = page.waitForResponse(`**/conversations/${boot.id}/snapshot`);
    await page.goto(`/c/${boot.id}`);
    expect((await (await snapshot).json()).data.detail.execution).toEqual(execution);
    await waitSubscribed(boot);
    await expect(page.locator('.feed')).toContainText('Сохранённый ответ.');
    await expect(page.locator('[data-composer]')).toHaveAttribute('data-compact-phone', '');
    await expect(page.locator('[data-suggestion-accept]')).toHaveCount(0);
    const indicator = page.getByRole('button', { name: /^Контекст:/ });
    await expect(indicator).toHaveAccessibleName('Контекст: Сжать');
    await indicator.tap();
    await expect(indicator).toHaveAttribute('aria-expanded', 'true');
    await expect(page.locator('[data-details]')).toContainText('Расход контекста неизвестен');
    await page.getByRole('button', { name: 'Сжать контекст' }).tap();
    expect(posts).toHaveLength(0);
    await page.getByRole('button', { name: 'Точно сжать?' }).tap();
    await expect(indicator).toHaveAttribute('data-compacting', 'true');
    boot.api.pushCompaction(boot.id, { trigger: 'manual', ok: true });
    boot.api.pushContext(boot.id, 11_000, 272_000);
    boot.hub.flush();
    await expect(indicator).toHaveAccessibleName('Контекст: ост. 96%');
    await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveValue('');
    expect(posts).toEqual([expect.stringContaining(`/conversations/${boot.id}/compact`)]);
  });

  for (const eventsFirst of [true, false]) {
    test(`ответ на сжатие Pi приходит ${eventsFirst ? 'после' : 'до'} событий сжатия`, async ({ page }) => {
      const boot = await contextChat(page);
      const posts: string[] = [];
      const received = Promise.withResolvers<void>();
      const release = Promise.withResolvers<void>();
      await page.route(`**/conversations/${boot.id}/compact`, async (route) => {
        if (route.request().method() === 'POST') {
          posts.push('compact');
          received.resolve();
          await release.promise;
        }
        await route.fallback();
      });
      page.on('request', (request) => {
        if (request.method() === 'POST' && request.url().endsWith('/inputs')) posts.push('input');
      });
      const compact = () => {
        boot.api.pushCompaction(boot.id, { trigger: 'manual', ok: true });
        boot.api.pushContext(boot.id, null, null);
        boot.api.pushContext(boot.id, 11_000, 272_000);
        boot.hub.flush();
      };
      await page.goto(`/c/${boot.id}`);
      await waitSubscribed(boot);
      liveEvents(boot, 'Готово.\n\n⟦next: Продолжить работу.⟧', boot.api.id());
      await expectLivePlaceholder(page, /^Продолжить работу/);
      const indicator = page.getByRole('button', { name: /^Контекст/ });
      await indicator.tap();
      await page.getByRole('button', { name: 'Сжать контекст' }).tap();
      await page.getByRole('button', { name: 'Точно сжать?' }).tap();
      try {
        await received.promise;
        if (eventsFirst) {
          compact();
          await expect(page.locator('.feed')).toContainText('Контекст сжат вручную');
          await expect(indicator).toHaveAccessibleName('Контекст: ост. 96%');
        } else {
          // Свежий замер двигает курсор разговора, но не закрывает запрос сжатия.
          boot.api.pushContext(boot.id, 136_000, 272_000);
          boot.hub.flush();
          await expect(indicator).toHaveAccessibleName('Контекст: ост. 50%');
        }
        await page.getByRole('button', { name: 'Сжимается…' }).tap();
      } finally {
        release.resolve();
      }
      // Подробности закрывает обработчик успешного ответа, а не событие из потока.
      await expect(indicator).toHaveAttribute('aria-expanded', 'false');
      if (!eventsFirst) {
        await expect(indicator).toHaveAttribute('data-compacting', 'true');
        compact();
      }
      await expect(indicator).toHaveAccessibleName('Контекст: ост. 96%');
      await expect(indicator).not.toHaveAttribute('data-compacting', 'true');
      await expect(page.locator('[data-key="compaction-live"]')).toHaveCount(0);
      await indicator.tap();
      await expect(page.getByRole('button', { name: 'Сжать контекст' })).toBeEnabled();
      await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveValue('');
      expect(posts).toEqual(['compact']);
    });
  }

  test('телефон с подсказкой Pi позволяет сжать контекст без замера', async ({ page }) => {
    const boot = await contextChat(page);
    const sent = watchSentInputs(page);
    const compact: string[] = [];
    page.on('request', (request) => {
      if (request.method() === 'POST' && request.url().endsWith('/compact')) compact.push(request.url());
    });
    await page.goto(`/c/${boot.id}`);
    await waitSubscribed(boot);
    const indicator = page.getByRole('button', { name: /^Контекст/ });
    await expect(indicator).toBeVisible();
    liveEvents(boot, 'Готово.\n\n⟦next: Продолжить работу.⟧', boot.api.id());
    const field = await expectLivePlaceholder(page, /^Продолжить работу/);
    const accept = page.locator('[data-suggestion-accept]');
    for (const width of [360, 320]) {
      await resizeViewport(page, { width, height: 740 });
      await expect(accept).toBeVisible();
      await expect(indicator).toBeVisible();
      const box = (await indicator.boundingBox())!;
      expect(box.width).toBeGreaterThanOrEqual(44);
      expect(box.height).toBeGreaterThanOrEqual(44);
      expect(box.x + box.width).toBeLessThanOrEqual((await accept.boundingBox())!.x);
      expect(await page.locator('.capsule').evaluate((node) => node.scrollWidth - node.clientWidth)).toBeLessThanOrEqual(1);
    }
    await indicator.tap();
    await page.getByRole('button', { name: 'Сжать контекст' }).tap();
    expect(compact).toHaveLength(0);
    await expect(accept).toBeVisible();
    await page.getByRole('button', { name: 'Точно сжать?' }).tap();
    await expect(indicator).toHaveAttribute('data-compacting', 'true');
    boot.api.pushCompaction(boot.id, { trigger: 'manual', ok: true });
    boot.api.pushContext(boot.id, null, null);
    boot.api.pushContext(boot.id, 11_000, 272_000);
    boot.hub.flush();
    await expect(indicator).toHaveAccessibleName('Контекст: ост. 96%');
    expect(compact).toHaveLength(1);
    expect(sent).toHaveLength(0);
    await expect(field).toHaveValue('');
    // С началом сжатия предложение уходит в историю и больше не подставляется.
    await expect(accept).toHaveCount(0);
    await expect(page.locator('[data-next-suggestion]')).toContainText('Продолжить работу.');
  });
});

const PHRASE = 'Проверить CRLF, эмодзи 🚀 и очень длинную фразу, чтобы хвост не прятался за краем панели поля ввода, а полный текст оставался доступным для чтения и прокрутки на узком телефоне без потери смысла и без скрытых знаков';
const LIVE_TEXT = `Готово.\n\n⟦next: ${PHRASE}⟧`;

// Каждая ширина — отдельный свежий старт: одно настоящее касание на 360, 384 и 412.
for (const width of [360, 384, 412]) {
  test(`телефон ${width}: фраза в placeholder пустого поля и подставляется одним касанием`, async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== 'phone', 'касание проверяется на телефоне');
    const boot = await bootChat(page, { history: 'Исторический ответ.\n\n⟦next: Старая фраза.⟧' });
    await page.goto(`/c/${boot.id}`);
    await expect(page.locator('[data-next-suggestion]')).toContainText('Старая фраза.', { timeout: 15_000 });
    // Историческая фраза не даёт живой подсказки и не показывает служебную строку.
    await expect(page.locator('.feed')).not.toContainText('⟦next:');
    await waitSubscribed(boot);

    liveEvents(boot, LIVE_TEXT, boot.api.id());
    const field = await expectLivePlaceholder(page, /^Проверить CRLF/);
    // Полная фраза — в описании поля для диктора, в самом поле остаётся только обрезанный placeholder.
    expect(await describedText(page)).toContain(PHRASE);
    // Забор пустого поля — номер очистки, а не ревизия обычного GET.
    expect(boot.emptyFence).toBeGreaterThan(0);
    expect(boot.draftRevision).toBe(0);
    // Как у Claude: живая подсказка разворачивает капсулу, а не прячется в однострочный покой.
    await expect(page.locator('.composer[data-compact-phone]')).toHaveCount(0);
    // Историческая подпись того же экрана не дублирует живую фразу.
    await expect(page.locator('[data-next-suggestion]')).toHaveCount(1);

    await resizeViewport(page, { width, height: 820 });
    const accept = page.locator('[data-suggestion-accept]');
    await expect(accept).toBeVisible();
    const box = await accept.boundingBox();
    expect(box?.height ?? 0, `высота кнопки при ${width}`).toBeGreaterThanOrEqual(44);
    // Длинный placeholder ограничен видимыми строками поля: целиком или префикс с многоточием.
    await expect.poll(async () => {
      const placeholder = (await field.getAttribute('placeholder')) ?? '';
      return placeholder === PHRASE || (placeholder.endsWith('…') && PHRASE.startsWith(placeholder.slice(0, -1)));
    }, { message: `placeholder ограничен полем при ${width}` }).toBe(true);
    await shot(page, `phone-${width}-offer.png`);

    // Одно касание без предварительного фокуса: обрезанный placeholder в черновик не копируется.
    await accept.tap();
    await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveValue(PHRASE);
    expect(boot.api.inlineInsertCalls).toHaveLength(1);
    const call = boot.api.inlineInsertCalls[0]!;
    expect(call.body).not.toHaveProperty('text');
    expect(call.body.empty_revision).toBe(boot.emptyFence);
    expect(JSON.stringify(call.body)).not.toContain(PHRASE);
    expect(call.key).not.toBe('');
  });
}

test('реальная отправка очищает поле с забором ≠ GET, следующий ход снова даёт подсказку', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'phone', 'сценарий с отправкой проверяется на телефоне');
  const boot = await bootChat(page);
  const sentInputs = watchSentInputs(page);
  await page.goto(`/c/${boot.id}`);
  const field = page.getByRole('textbox', { name: 'Сообщение' });
  await expect(field).toBeVisible({ timeout: 15_000 });

  // Обычная отправка: черновик сначала синхронизируется своим устройством,
  // затем очищается им же; забор уходит вперёд, а GET пустого поля даёт ревизию 0.
  await field.fill('Задача');
  await field.blur();
  await expect.poll(() => boot.api.draft(boot.id).text).toBe('Задача');
  await page.locator('.composer button.send').click();
  await expect(field).toHaveValue('');
  await expect.poll(() => boot.api.emptyFence(boot.id)).toBeGreaterThan(boot.emptyFence);
  expect(boot.api.draft(boot.id).revision).toBe(0);

  await expect.poll(() => sentInputs.length).toBeGreaterThanOrEqual(1);
  await waitSubscribed(boot);
  liveEvents(boot, LIVE_TEXT, boot.api.id(), { seq: '2', sent: sentInputs[0] });
  await expectLivePlaceholder(page, /^Проверить CRLF/);
  await page.locator('[data-suggestion-accept]').click();
  await expect(field).toHaveValue(PHRASE);
  const afterFirst = boot.api.emptyFence(boot.id);

  // Принятую фразу отправляем: следующий ход снова начинается с чистого поля.
  await page.locator('.composer button.send').click();
  await expect(field).toHaveValue('');
  await expect.poll(() => boot.api.emptyFence(boot.id)).toBeGreaterThan(afterFirst);

  const second = 'Второй ответ.\n\n⟦next: Вторая фраза после отправки.⟧';
  await expect.poll(() => sentInputs.length).toBeGreaterThanOrEqual(2);
  await waitSubscribed(boot);
  liveEvents(boot, second, boot.api.id(), {
    execution: boot.api.id(),
    command: boot.api.id(),
    seq: '3',
    sent: sentInputs[1],
    inputSeq: '2',
  });
  await expectLivePlaceholder(page, /^Вторая фраза после отправки\./);
  expect(await describedText(page)).toContain('Вторая фраза после отправки.');
  await page.locator('[data-suggestion-accept]').click();
  await expect(field).toHaveValue('Вторая фраза после отправки.');
  expect(boot.api.inlineInsertCalls).toHaveLength(2);
  expect(boot.api.inlineInsertCalls[0]!.body.empty_revision).toBeLessThan(
    boot.api.inlineInsertCalls[1]!.body.empty_revision
  );
});

test('Firefox: Tab подставляет, уход и возврат не воскрешают старое предложение', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'Tab подставляет только на столе');
  const boot = await bootChat(page, { history: 'Ответ.\n\n⟦next: Из истории.⟧' });
  await page.goto(`/c/${boot.id}`);
  await expect(page.locator('[data-next-suggestion]')).toContainText('Из истории.');
  await waitSubscribed(boot);
  liveEvents(boot, LIVE_TEXT, boot.api.id());
  const field = await expectLivePlaceholder(page, /^Проверить CRLF/);
  expect(await describedText(page)).toContain(PHRASE);
  await shot(page, 'desktop-firefox-offer.png');

  await field.focus();
  await page.keyboard.press('Tab');
  await expect(field).toHaveValue(PHRASE);
  expect(boot.api.inlineInsertCalls).toHaveLength(1);

  // Согласие сняли в другом месте: живое предложение не возвращается после ухода и возврата.
  boot.api.setSuggestionConsent('pi', false, 6);
  await page.goto('/sessions');
  await page.goBack();
  await expect(page.locator('.feed')).toBeVisible();
  await expect(page.locator('[data-next-offer]')).toHaveCount(0);
  await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveAttribute('placeholder', 'Сообщение агенту…');
});

test('набор сразу убирает живую подсказку, а очистка поля её не воскрешает', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'набор проверяется на столе');
  const boot = await bootChat(page, { history: 'Ответ.\n\n⟦next: Из истории.⟧' });
  await page.goto(`/c/${boot.id}`);
  // Та же готовность, что у Tab-доверия: история видна, подписка живая — события не реплей.
  await expect(page.locator('[data-next-suggestion]')).toContainText('Из истории.');
  await waitSubscribed(boot);
  liveEvents(boot, LIVE_TEXT, boot.api.id());
  const field = await expectLivePlaceholder(page, /^Проверить CRLF/);

  await field.focus();
  await page.keyboard.type('своё');
  await expect(field).toHaveValue('своё');
  await expect(field).toHaveAttribute('placeholder', 'Сообщение агенту…');
  expect(await describedText(page)).not.toContain(PHRASE);

  await page.keyboard.press('Control+a');
  await page.keyboard.press('Backspace');
  await expect(field).toHaveValue('');
  await expect(field).toHaveAttribute('placeholder', 'Сообщение агенту…');
  await expect(page.locator('[data-next-offer]')).toHaveCount(0);
  expect(boot.api.inlineInsertCalls).toHaveLength(0);
});

test('два клиента: правка второго устройства убирает предложение без перезаписи', async ({ browser, page }) => {
  const boot = await bootChat(page, { history: 'Ответ.\n\n⟦next: Из истории.⟧' });
  await page.goto(`/c/${boot.id}`);
  await expect(page.locator('[data-next-suggestion]')).toContainText('Из истории.');
  await waitSubscribed(boot);
  liveEvents(boot, LIVE_TEXT, boot.api.id());
  await expectLivePlaceholder(page, /^Проверить CRLF/);

  const otherContext = await browser.newContext();
  const other = await otherContext.newPage();
  await installChatRoutes(other, boot.hub, boot.api, OWNER);
  await other.goto(`/c/${boot.id}`);
  const otherField = other.getByRole('textbox', { name: 'Сообщение' });
  await expect(otherField).toBeVisible({ timeout: 15_000 });
  await otherField.fill('Правка со второго устройства');
  await otherField.blur();

  // Первое устройство видит чужую правку и сразу теряет живую подсказку.
  await expect(page.locator('[data-next-offer]')).toHaveCount(0, { timeout: 15_000 });
  await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveAttribute('placeholder', 'Сообщение агенту…', { timeout: 15_000 });
  await expect(page.getByRole('textbox', { name: 'Сообщение' })).toHaveValue('Правка со второго устройства');
  expect(boot.api.inlineInsertCalls).toHaveLength(0);
  // Чужая правка не отправляется и остаётся обычным черновиком.
  await otherContext.close();
});

test('DIL и обычная проза: карточка остаётся, метка не исполняется, лишних запросов нет', async ({ page }) => {
  const boot = await bootChat(page);
  const dilText = '{@body\n# Проверка\n\nОбычный текст карточки.\n}\n\n⟦next: Продолжить с DIL.⟧';
  const dilBlock = boot.api.id();
  boot.api.histories.set(boot.id, [historyBlock(dilBlock, dilText, boot.command)]);
  boot.api.blocks.set(dilBlock, { text: dilText, rev: 1, state: 'final' });
  boot.api.setInlineSuggestion(boot.id, markerView(dilBlock, dilText, {
    execution_id: boot.execution,
    input_command_id: boot.command,
    input_id: boot.input,
    consent_revision: 5,
  }, boot.emptyFence));
  const plain = boot.api.id();
  boot.api.histories.set(boot.id, [
    ...(boot.api.histories.get(boot.id) ?? []),
    historyBlock(plain, 'Обычный ответ без метки.', boot.command, '2'),
  ]);
  boot.api.blocks.set(plain, { text: 'Обычный ответ без метки.', rev: 1, state: 'final' });

  await page.goto(`/c/${boot.id}`);
  await expect(page.locator('[data-dil-document="final"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-next-suggestion]')).toContainText('Продолжить с DIL.');
  await expect(page.locator('.feed')).not.toContainText('⟦next:');
  await shot(page, 'dil-passive-suggestion.png');
  // По обычной прозе проекция не запрашивается: только DIL-блок.
  expect(boot.api.inlineSuggestionReads).toHaveLength(1);
  expect(boot.api.inlineSuggestionReads[0]!.block).toBe(dilBlock);

  const field = page.getByRole('textbox', { name: 'Сообщение' });
  // Пассивная историческая фраза в placeholder живой подсказки не превращается.
  expect(await field.getAttribute('placeholder')).not.toContain('Продолжить с DIL.');
  await field.fill('Обычное сообщение');
  await page.locator('.composer button.send').click();
  await expect(field).toHaveValue('');
});
