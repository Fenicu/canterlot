import { describe, expect, it, vi } from 'vitest';
import { SvelteMap } from 'svelte/reactivity';
import { ComposerModel, type ComposerDeps } from '#lib/composer/model.svelte.js';
import type { DraftRecord } from '#lib/drafts/sync.js';
import type { DraftStore } from '#lib/drafts/store.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import type { UploadManager } from '#lib/uploads/manager.js';

function makeModel(opts: { server?: DraftRecord | null; noServer?: boolean } = {}) {
  const local = new Map<string, { text: string; attachments?: { id: string }[] }>();
  const put = vi.fn(async (text: string, _ids: string[], base: number) => ({
    text,
    attachment_ids: [] as string[],
    revision: base + 1,
    device_id: 'dev-1'
  }));
  const drafts = {
    load: vi.fn(async () => local.get('conv-1') ?? null),
    set: vi.fn((_id: string, patch: { text?: string; attachments?: { id: string }[] }) => {
      const current = local.get('conv-1') ?? { text: '' };
      local.set('conv-1', { ...current, ...patch });
    }),
    clear: vi.fn(async () => undefined)
  } as unknown as DraftStore;
  const uploads = {
    list: vi.fn(() => []),
    restore: vi.fn(),
    cancel: vi.fn(async () => undefined)
  } as unknown as UploadManager;
  const chat = {
    id: 'conv-1',
    queue: { queued: 0, pause_reasons: [], hold_reasons: [], run_slot: null },
    rewinding: false,
    deleted: false,
    inputs: new SvelteMap()
  } as unknown as ChatStore;
  const deps: ComposerDeps = {
    conversationId: 'conv-1',
    chat,
    ops: {} as ComposerDeps['ops'],
    drafts,
    uploads,
    config: () => ({ max_input_text_bytes: 262_144, queue_limit: 100 }),
    canSend: async () => 'ok',
    connection: () => ({ phase: 'live', since: 0 }) as ComposerDeps['connection'] extends () => infer R ? R : never,
    serverDrafts: opts.noServer ? undefined : {
      get: async () => opts.server ?? { text: '', attachment_ids: [], revision: 0 },
      put
    },
    deviceId: 'dev-1',
    online: () => true
  };
  const model = new ComposerModel(deps);
  return { model, put, drafts, chat, deps };
}

describe('ComposerModel.appendDilSuggestion', () => {
  it('refuses_before_draft_hydration_completes', async () => {
    const { model } = makeModel();
    expect(model.dilDraftSnapshot()).toBeNull();
    expect(model.appendDilSuggestion('готово', null)).toBe(false);
    expect(model.text).toBe('');
    await model.startDraft(null);
    expect(model.appendDilSuggestion('готово', model.dilDraftSnapshot())).toBe(true);
    expect(model.text).toBe('готово');
  });

  it('appends_to_an_existing_draft_without_touching_attachments_or_sending', async () => {
    const { model, deps } = makeModel({ server: { text: 'черновик', revision: 2 } });
    await model.startDraft({ text: 'черновик', revision: 2 });
    expect(model.appendDilSuggestion('далее', model.dilDraftSnapshot())).toBe(true);
    expect(model.text).toBe('черновик\n\nдалее');
    expect(deps.uploads.detach).toBeUndefined();
  });

  it('rejects_slash_commands_and_oversized_results_without_effect', async () => {
    const { model } = makeModel();
    await model.startDraft(null);
    expect(model.appendDilSuggestion('/side вопрос', model.dilDraftSnapshot())).toBe(false);
    expect(model.appendDilSuggestion('  /side', model.dilDraftSnapshot())).toBe(false);
    expect(model.text).toBe('');
    model.text = 'a'.repeat(65_530);
    expect(model.appendDilSuggestion('😀😀', model.dilDraftSnapshot())).toBe(false);
    expect(model.text).toBe('a'.repeat(65_530));
  });

  it('rejects_while_sending_and_while_a_remote_draft_is_pending', async () => {
    const { model } = makeModel({ server: { text: '', revision: 1 } });
    await model.startDraft({ text: '', revision: 1 });
    model.sending = true;
    expect(model.appendDilSuggestion('x', model.dilDraftSnapshot())).toBe(false);
    model.sending = false;

    // Локальная правка ещё не ушла на хаб: чужой черновик ждёт паузы, а не применяется.
    const staleToken = model.dilDraftSnapshot();
    model.text = 'моя правка';
    model.typed();
    model.remoteDraft({ text: 'чужой', revision: 5, device_id: 'dev-2' });
    expect(model.dilDraftSnapshot()).toBeNull();
    expect(model.appendDilSuggestion('x', staleToken)).toBe(false);
    expect(model.text).toBe('моя правка');
  });

  it('refuses_without_server_draft_sync', () => {
    const { model } = makeModel({ noServer: true });
    expect(model.dilDraftSnapshot()).toBeNull();
    expect(model.appendDilSuggestion('x', null)).toBe(false);
    expect(model.text).toBe('');
  });

  it('refuses_during_rewind', async () => {
    const { model, chat } = makeModel();
    await model.startDraft(null);
    (chat as unknown as { rewinding: boolean }).rewinding = true;
    expect(model.appendDilSuggestion('x', model.dilDraftSnapshot())).toBe(false);
    expect(model.text).toBe('');
  });

  it('a_token_captured_before_typing_is_stale_even_if_the_text_returns', async () => {
    const { model } = makeModel({ server: { text: 'база', revision: 1 } });
    await model.startDraft({ text: 'база', revision: 1 });
    const token = model.dilDraftSnapshot();
    expect(token).not.toBeNull();
    model.text = 'база и правка';
    model.typed();
    expect(model.appendDilSuggestion('x', token)).toBe(false);
    model.text = 'база';
    model.typed();
    // Поколение правок выросло: даже дословный возврат текста согласие не воскрешает.
    expect(model.appendDilSuggestion('x', token)).toBe(false);
    expect(model.text).toBe('база');
    expect(model.appendDilSuggestion('x', model.dilDraftSnapshot())).toBe(true);
    expect(model.text).toBe('база\n\nx');
  });

  it('a_token_is_stale_after_a_remote_draft_replaces_the_text', async () => {
    const { model } = makeModel({ server: { text: '', revision: 1 } });
    await model.startDraft({ text: '', revision: 1 });
    const token = model.dilDraftSnapshot();
    model.snapshotDraft({ text: 'с другого устройства', revision: 2, device_id: 'dev-2' });
    expect(model.appendDilSuggestion('x', token)).toBe(false);
    expect(model.text).toBe('с другого устройства');
    expect(model.appendDilSuggestion('x', model.dilDraftSnapshot())).toBe(true);
    expect(model.text).toBe('с другого устройства\n\nx');
  });
});
