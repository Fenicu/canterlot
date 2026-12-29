import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { ComposerModel } from '#lib/composer/model.svelte.js';
import { compactSessionContext } from '#lib/screens/chat/controls.js';
import { ApiError } from '#lib/api/http.js';
import type { DraftRecord } from '#lib/drafts/sync.js';
import type { ChatStore, InlineLive } from '#lib/stores/chat.svelte.js';
import { setPointerTypeForTest } from '#lib/composer/sendRules.js';
import { pane } from '#lib/shell/pane.svelte.js';

const mocks = vi.hoisted(() => ({
  insert: vi.fn(),
  capabilities: ['compact_v1'],
  getDraft: vi.fn(),
  put: vi.fn(),
  drafts: { load: vi.fn(async () => null), set: vi.fn(), clear: vi.fn(async () => undefined) }
}));

const connection = $state({ status: { phase: 'live' } });
vi.mock('#lib/app/runtime.js', () => ({
  getRuntime: () => ({
    journal: {},
    drafts: mocks.drafts,
    deviceId: 'device-1',
    connection,
    machines: { items: new Map([['m1', { capabilities: mocks.capabilities, harnesses: [] }]]) }
  })
}));
vi.mock('#lib/screens/chat/open.js', () => ({
  sessionUploads: () => ({ list: () => [], restore: vi.fn(), retry: vi.fn(), cancel: vi.fn(async () => undefined) })
}));
vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  getConversationDraft: mocks.getDraft,
  insertInlineSuggestion: mocks.insert,
  putConversationDraft: mocks.put
}));
vi.mock('#lib/api/config.js', () => ({ loadConfig: () => new Promise(() => undefined) }));
vi.mock('#lib/dictation/status.svelte.js', () => ({
  dictationStatus: {
    available: false,
    missing: false,
    refresh: () => Promise.resolve(),
    hideForMissingMicrophone: vi.fn(),
    noteUnavailable: vi.fn()
  }
}));

const { default: Composer } = await import('#lib/composer/Composer.svelte');

const TEXT = 'Продолжить с проверкой.';

function liveOffer(): InlineLive {
  const source = {
    block_id: '00000000-0000-4000-8000-000000000101',
    block_revision: 1,
    execution_id: '00000000-0000-4000-8000-000000000201',
    execution_generation: 1,
    input_command_id: '00000000-0000-4000-8000-000000000301',
    input_id: '00000000-0000-4000-8000-000000000401',
    consent_revision: 5
  };
  return {
    token: 1,
    blockId: source.block_id,
    blockRevision: 1,
    text: TEXT,
    source,
    insert: { binding: 'a'.repeat(64), empty_revision: 7, source }
  };
}

class LiveChat {
  id = 'conv-1';
  detail = { harness: { id: 'pi', title: 'Pi', provider: 'pi' }, machine: { id: 'm1', name: 'workstation' } };
  activity = { state: 'idle', evidence: {} };
  queue = { pause_reasons: [], hold_reasons: [], run_slot: 'free', queued: 0 };
  promptSuggestion: string | null = null;
  context = $state<{ tokens: number; window: number | null } | null>(null);
  execution = $state({ execution_id: 'exec-1', state: 'running' });
  settings = $state({ effective: { permission_mode: 'owner' } });
  compacting = $state(false);
  noteCompactionRequested(): void {
    this.compacting = true;
  }
  draft = $state<DraftRecord | null>(null);
  draftSerial = $state(1);
  inlineLive = $state<InlineLive | null>(null);
  inlineEligible = true;
  inlineOfferBlock = $state<string | null>(null);
  inlineProjections = new Map([
    [
      '00000000-0000-4000-8000-000000000101',
      {
        blockId: '00000000-0000-4000-8000-000000000101',
        rev: 1,
        text: TEXT,
        start: 0,
        end: TEXT.length,
        source: liveOffer().source,
        display: 'Ответ.',
        marker: {
          text: TEXT,
          start: 0,
          end: TEXT.length,
          charStart: 0,
          charEnd: TEXT.length,
          line: 0,
          display: 'Ответ.'
        }
      }
    ]
  ]);

  constructor(draft: DraftRecord | null = null) {
    this.draft = draft;
  }

  snapshot(draft: DraftRecord | null): void {
    this.draft = draft;
    this.draftSerial += 1;
    if (draft?.device_id && draft.device_id !== 'device-1' && this.inlineLive) {
      this.dismissInlineLive();
    }
  }

  dismissInlineLive(): void {
    this.inlineLive = null;
  }

  noteInsertStarted(): void {}
  noteInsertFinished(): void {}
}

describe('composer/inline offer', () => {
  let instance: ReturnType<typeof mount> | undefined;
  const compact = vi.fn<(path: string, init: RequestInit) => Promise<Response>>();
  function keys(chat: LiveChat) {
    return compact.mock.calls.map(([path, init]) => {
      expect(path).toBe(`/api/v1/conversations/${chat.id}/compact`);
      expect(init.method).toBe('POST');
      const key = new Headers(init.headers).get('Idempotency-Key');
      expect(key).toBeTruthy();
      return key;
    });
  }

  beforeEach(() => {
    // Сенсорный указатель: кнопка «Подставить» живёт в капсуле, как у Claude.
    setPointerTypeForTest('touch');
    pane.mode = 'desktop';
    connection.status = { phase: 'live' };
    mocks.drafts.set.mockClear();
    mocks.insert.mockReset();
    compact.mockReset().mockImplementation(async () => Response.json({}));
    vi.stubGlobal('fetch', compact);
    mocks.capabilities = ['compact_v1'];
    mocks.put.mockReset();
    mocks.getDraft.mockResolvedValue({ data: { text: '', attachment_ids: [], revision: 0 } });
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe(): void {}
        disconnect(): void {}
      }
    );
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    pane.mode = 'desktop';
    setPointerTypeForTest('unknown');
    document.body.textContent = '';
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  async function show(chat: LiveChat): Promise<HTMLElement> {
    const target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(Composer, { target, props: { chat: chat as unknown as ChatStore } });
    flushSync();
    await vi.waitFor(() => expect(mocks.drafts.set).toHaveBeenCalled());
    return target;
  }

  const field = (target: HTMLElement) => target.querySelector<HTMLTextAreaElement>('textarea')!;
  const accept = (target: HTMLElement) =>
    target.querySelector<HTMLButtonElement>('[data-suggestion-accept]')!;

  /** Полная фраза для диктора: элемент, на который ссылается aria-describedby поля. */
  function described(target: HTMLElement): string {
    const ids = (field(target).getAttribute('aria-describedby') ?? '').split(/\s+/).filter(Boolean);
    return ids.map((id) => document.getElementById(id)?.textContent ?? '').join(' ');
  }

  function type(target: HTMLElement, text: string): void {
    const node = field(target);
    node.value = text;
    node.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
  }

  it('shows_the_phrase_as_placeholder_and_submits_only_closed_binding_fields', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    // Отдельной панели нет: фраза — серый placeholder пустого поля, значение поля пустое.
    expect(target.querySelector('[data-next-offer]')).toBeNull();
    expect(target.querySelector('[data-next-offer-text]')).toBeNull();
    expect(field(target).value).toBe('');
    expect(field(target).placeholder).toBe(TEXT);
    expect(described(target)).toContain(TEXT);
    expect(accept(target).textContent).toBe('Подставить');

    mocks.insert.mockResolvedValue({
      data: {
        draft_revision: 8,
        draft_updated_at: null,
        binding: 'a'.repeat(64),
        source: liveOffer().source
      }
    });
    accept(target).click();
    await vi.waitFor(() => expect(mocks.insert).toHaveBeenCalledOnce());
    const body = mocks.insert.mock.calls[0]![1] as Record<string, unknown>;
    expect(body).not.toHaveProperty('text');
    expect(JSON.stringify(body)).not.toContain(TEXT);
    await vi.waitFor(() => expect(field(target).value).toBe(TEXT));
  });

  it('takes_its_own_draft_echo_before_the_post_reply_without_a_second_write', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());

    let reply: ((value: unknown) => void) | undefined;
    mocks.insert.mockReturnValue(new Promise((resolve) => { reply = resolve; }));
    accept(target).click();
    flushSync();

    // Эхо своего устройства приходит раньше ответа POST: текст встаёт один раз.
    chat.snapshot({ text: TEXT, attachment_ids: [], revision: 8, device_id: 'device-1' });
    flushSync();
    await vi.waitFor(() => expect(field(target).value).toBe(TEXT));

    reply?.({
      data: {
        draft_revision: 8,
        draft_updated_at: null,
        binding: 'a'.repeat(64),
        source: liveOffer().source
      }
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(field(target).value).toBe(TEXT);
    expect(mocks.insert).toHaveBeenCalledOnce();
  });

  it('keeps_local_typing_during_the_pending_insert_and_moves_only_the_baseline', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());

    let reply: ((value: unknown) => void) | undefined;
    mocks.insert.mockReturnValue(new Promise((resolve) => { reply = resolve; }));
    accept(target).click();
    flushSync();
    type(target, 'своя правка');

    reply?.({
      data: {
        draft_revision: 8,
        draft_updated_at: null,
        binding: 'a'.repeat(64),
        source: liveOffer().source
      }
    });
    await vi.waitFor(() => expect(field(target).value).toBe('своя правка'));
    expect(mocks.drafts.set).toHaveBeenLastCalledWith(
      'conv-1',
      expect.objectContaining({ text: 'своя правка', baseRevision: 8, unsynced: true })
    );
    expect(mocks.insert).toHaveBeenCalledOnce();
  });

  it('hides_a_stale_offer_on_a_foreign_draft_change_and_never_retries_the_post', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    chat.snapshot({ text: 'с другого устройства', attachment_ids: [], revision: 8, device_id: 'device-2' });
    chat.dismissInlineLive();
    flushSync();
    expect(target.querySelector('[data-next-offer]')).toBeNull();
    expect(target.querySelector('[data-suggestion-accept]')).toBeNull();
    expect(field(target).placeholder).toBe('Сообщение агенту…');
    expect(mocks.insert).not.toHaveBeenCalled();
  });

  it('hides_on_typing_and_does_not_revive_when_cleared', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    expect(field(target).placeholder).toBe(TEXT);

    type(target, 'своё');
    flushSync();
    expect(target.querySelector('[data-suggestion-accept]')).toBeNull();
    expect(field(target).placeholder).toBe('Сообщение агенту…');
    expect(described(target)).not.toContain(TEXT);

    type(target, '');
    flushSync();
    expect(target.querySelector('[data-suggestion-accept]')).toBeNull();
    expect(field(target).placeholder).toBe('Сообщение агенту…');
    expect(field(target).value).toBe('');
    expect(mocks.insert).not.toHaveBeenCalled();
  });

  it('keeps manual Pi compaction beside a phone offer without inventing a measurement', async () => {
    pane.mode = 'phone';
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    const indicator = target.querySelector<HTMLButtonElement>('button[aria-label^="Контекст"]');
    expect(indicator).not.toBeNull();
    expect(indicator?.getAttribute('aria-label')).not.toMatch(/\d|%/);
    expect(target.querySelector('[role="meter"]')).toBeNull();
    indicator!.click();
    flushSync();
    const action = () => target.querySelector<HTMLButtonElement>('[data-details] button')!;
    expect(action().textContent).toBe('Сжать контекст');
    action().click();
    flushSync();
    expect(action().textContent).toBe('Точно сжать?');
    expect(compact).not.toHaveBeenCalled();
    const confirmed = action();
    confirmed.click();
    confirmed.click();
    await vi.waitFor(() => expect(chat.compacting).toBe(true));
    expect(keys(chat)).toHaveLength(1);
    expect(field(target).value).toBe('');
    expect(mocks.insert).not.toHaveBeenCalled();
    indicator!.click();
    flushSync();
    expect(action().disabled).toBe(true);
    chat.compacting = false;
    chat.context = { tokens: 300_000, window: 272_000 };
    flushSync();
    expect(indicator?.getAttribute('aria-label')).toBe('Контекст: ост. 0%');
    expect(target.querySelector('[data-details]')?.textContent).toContain('300 тыс. из 272 тыс. токенов');
    expect(action().disabled).toBe(false);
    expect(accept(target)).not.toBeNull();
  });

  function confirmCompact(target: HTMLElement) {
    const indicator = target.querySelector<HTMLButtonElement>('button[aria-label^="Контекст"]')!;
    if (indicator.getAttribute('aria-expanded') !== 'true') indicator.click();
    flushSync();
    const action = () => target.querySelector<HTMLButtonElement>('[data-details] button')!;
    expect(action().disabled).toBe(false);
    action().click();
    flushSync();
    expect(action().textContent).toBe('Точно сжать?');
    action().click();
    flushSync();
  }

  it('does not re-arm compaction after rejection', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    compact.mockResolvedValueOnce(Response.json({ error: {
      code: 'refused', message: 'refused', scope: 'browser', retry: 'never', correlation_id: 'mock'
    } }, { status: 409 }));
    confirmCompact(target);
    await vi.waitFor(() => expect(target.querySelector('[data-details] [role="status"]')).not.toBeNull());
    expect(target.querySelector<HTMLButtonElement>('[data-details] button')!.disabled).toBe(false);
    expect(keys(chat)).toHaveLength(1);
    expect(chat.compacting).toBe(false);
  });

  it('sends a new POST for E2 while E1 is in flight and ignores the stale success', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    const first = Promise.withResolvers<Response>();
    const second = Promise.withResolvers<Response>();
    compact.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    confirmCompact(target);
    await vi.waitFor(() => expect(compact).toHaveBeenCalledOnce());
    const same = compactSessionContext(chat.id);
    chat.execution.execution_id = 'exec-2';
    flushSync();
    expect(target.querySelector('[data-details]')).toBeNull();
    confirmCompact(target);
    first.resolve(Response.json({}));
    await same;
    flushSync();
    expect(chat.compacting).toBe(false);
    expect(keys(chat)).toHaveLength(2);
    expect(keys(chat)[1]).not.toBe(keys(chat)[0]);
    second.resolve(Response.json({}));
    await vi.waitFor(() => expect(chat.compacting).toBe(true));
    expect(compact).toHaveBeenCalledTimes(2);
  });

  it('retries a lost reply across remount only in the same execution', async () => {
    const chat = new LiveChat();
    let target = await show(chat);
    compact.mockRejectedValueOnce(new Error('lost')).mockRejectedValueOnce(new Error('lost'));
    for (let i = 0; i < 2; i++) {
      confirmCompact(target);
      await vi.waitFor(() => expect(target.querySelector('[data-details] [role="status"]')).not.toBeNull());
      expect(chat.compacting).toBe(false);
      expect(target.querySelector<HTMLButtonElement>('[data-details] button')!.disabled).toBe(false);
      await unmount(instance!);
      target = await show(chat);
    }
    expect(keys(chat)[1]).toBe(keys(chat)[0]);
    chat.execution.execution_id = 'exec-2';
    flushSync();
    confirmCompact(target);
    await vi.waitFor(() => expect(chat.compacting).toBe(true));
    expect(keys(chat)).toHaveLength(3);
    expect(keys(chat)[2]).not.toBe(keys(chat)[0]);
  });

  it.each(['read_only', 'unsupported', 'busy', 'stopping', 'stopped', 'requested', 'compacting'])(
    'does not enable Pi compaction while %s, with or without a measurement',
    async (reason) => {
      const chat = new LiveChat();
      if (reason === 'read_only') chat.settings.effective.permission_mode = 'read_only';
      if (reason === 'unsupported') mocks.capabilities = [];
      if (reason === 'busy') Object.assign(chat.queue, { run_slot: { running: { input_id: 'i1' } } });
      if (reason === 'stopping' || reason === 'stopped') chat.execution.state = reason;
      if (reason === 'requested') Object.assign(chat.queue, { pause_reasons: [{ reason: 'context_exhausted', compaction: 'requested' }] });
      if (reason === 'compacting') chat.compacting = true;
      const target = await show(chat);
      const indicator = () => target.querySelector<HTMLButtonElement>('button[aria-label^="Контекст"]');
      const action = () => target.querySelector<HTMLButtonElement>('[data-details] button:not(:disabled)');
      indicator()?.click();
      flushSync();
      expect(action()).toBeNull();
      chat.context = { tokens: 90, window: null };
      flushSync();
      expect(indicator()).not.toBeNull();
      if (indicator()?.getAttribute('aria-expanded') !== 'true') indicator()?.click();
      flushSync();
      expect(target.querySelector('[data-details]')).not.toBeNull();
      expect(action()).toBeNull();
      expect(compact).not.toHaveBeenCalled();
    }
  );

  it('keeps_placeholder_visible_in_phone_layout_without_a_compact_shadow', async () => {
    pane.mode = 'phone';
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    // Покой отключён живой подсказкой, как у Claude: капсула развёрнута, а не однострочная тень.
    expect(target.querySelector('[data-composer]')?.hasAttribute('data-compact-phone')).toBe(false);
    expect(field(target).placeholder).toBe(TEXT);
    expect(field(target).value).toBe('');
  });

  it('keeps_claude_suggestion_on_the_same_display_without_the_insert_post', async () => {
    const chat = new LiveChat();
    chat.detail = { harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' }, machine: { id: 'm1', name: 'workstation' } };
    chat.promptSuggestion = 'Claude фраза.';
    const target = await show(chat);
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    expect(field(target).value).toBe('');
    expect(field(target).placeholder).toBe('Claude фраза.');
    expect(described(target)).toContain('Claude фраза.');

    accept(target).click();
    flushSync();
    await vi.waitFor(() => expect(field(target).value).toBe('Claude фраза.'));
    expect(mocks.insert).not.toHaveBeenCalled();
  });

  it('does_not_apply_a_stale_success_over_a_newer_remote_edit', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());

    let reply: ((value: unknown) => void) | undefined;
    mocks.insert.mockReturnValue(new Promise((resolve) => { reply = resolve; }));
    mocks.getDraft.mockResolvedValue({
      data: { text: 'новее с другого', attachment_ids: [], revision: 9, device_id: 'device-2' }
    });
    accept(target).click();
    flushSync();
    // Чужая правка приходит раньше ответа POST и уже новее вставки.
    chat.snapshot({ text: 'новее с другого', attachment_ids: [], revision: 9, device_id: 'device-2' });
    flushSync();
    await vi.waitFor(() => expect(field(target).value).toBe('новее с другого'));

    reply?.({
      data: {
        draft_revision: 8,
        draft_updated_at: null,
        binding: 'a'.repeat(64),
        source: liveOffer().source
      }
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(field(target).value).toBe('новее с другого');
    expect(mocks.insert).toHaveBeenCalledOnce();
  });

  it('keeps_typing_when_the_insert_reply_is_lost_and_the_get_returns_the_insert', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());

    mocks.insert.mockRejectedValue(
      new ApiError(500, 'internal', 'internal', 'browser', 'never', '00000000-0000-4000-8000-0000000000c2')
    );
    mocks.getDraft.mockResolvedValue({
      data: { text: TEXT, attachment_ids: [], revision: 8, device_id: 'device-1' }
    });
    accept(target).click();
    flushSync();
    // Владелец печатает, пока исход подстановки ещё не известен.
    type(target, 'своя правка');

    // GET возвращает вставку: база сдвигается, но набранное не затирается.
    await vi.waitFor(() => expect(mocks.getDraft).toHaveBeenCalled());
    await vi.waitFor(() =>
      expect(mocks.drafts.set).toHaveBeenLastCalledWith(
        'conv-1',
        expect.objectContaining({ text: 'своя правка', baseRevision: 8, unsynced: true })
      )
    );
    expect(field(target).value).toBe('своя правка');
    expect(mocks.insert).toHaveBeenCalledOnce();
  });

  it('keeps_typing_when_the_get_after_a_lost_reply_returns_a_foreign_edit', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());

    mocks.insert.mockRejectedValue(
      new ApiError(500, 'internal', 'internal', 'browser', 'never', '00000000-0000-4000-8000-0000000000c3')
    );
    mocks.getDraft.mockResolvedValue({
      data: { text: 'чужое с другого', attachment_ids: [], revision: 9, device_id: 'device-2' }
    });
    accept(target).click();
    flushSync();
    type(target, 'своя правка');

    await vi.waitFor(() =>
      expect(mocks.drafts.set).toHaveBeenLastCalledWith(
        'conv-1',
        expect.objectContaining({ text: 'своя правка', baseRevision: 9, unsynced: true })
      )
    );
    expect(field(target).value).toBe('своя правка');
    expect(mocks.insert).toHaveBeenCalledOnce();
  });

  it('does_not_call_an_equal_text_from_another_device_our_success', async () => {
    const chat = new LiveChat();
    const target = await show(chat);
    chat.inlineLive = liveOffer();
    flushSync();
    await vi.waitFor(() => expect(accept(target)).not.toBeNull());
    const adopted = vi.spyOn(ComposerModel.prototype, 'adoptInserted');
    mocks.insert.mockRejectedValue(
      new ApiError(
        409,
        'invalid_state',
        'invalid_state',
        'browser',
        'never',
        '00000000-0000-4000-8000-0000000000c1'
      )
    );
    mocks.getDraft.mockResolvedValue({
      data: { text: TEXT, attachment_ids: [], revision: 9, device_id: 'device-2' }
    });
    accept(target).click();
    // Текст другой установки — авторитетное состояние, а не наш успех.
    await vi.waitFor(() => expect(field(target).value).toBe(TEXT));
    expect(adopted).not.toHaveBeenCalled();
    expect(mocks.insert).toHaveBeenCalledOnce();
  });
});
