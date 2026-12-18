import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { ComposerModel, type ComposerDeps } from '#lib/composer/model.svelte.js';
import { branchingAllowed } from '#lib/screens/chat/branch.js';
import SessionSettings from '#lib/screens/chat/SessionSettings.svelte';
import type { DraftStore } from '#lib/drafts/store.js';
import type { OpJournal } from '#lib/ops/journal.js';
import type { ConnectionManager } from '#lib/sync/connection.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import type { UploadManager } from '#lib/uploads/manager.js';
import { chatWith } from './fixtures.js';

vi.mock('#lib/api/client.js', () => ({
  listPresets: vi.fn(async () => ({ data: [] }))
}));

function depsWith(go: Record<string, unknown>): { deps: ComposerDeps; begin: ReturnType<typeof vi.fn> } {
  const begin = vi.fn(async () => ({}));
  const chat = {
    id: 'conv-go-1',
    detail: {
      harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
      machine: { id: 'm1', name: 'workstation' },
      ...go
    },
    inputs: new SvelteMap(),
    admitLocal() {},
    discardLocal() {},
    queue: { queued: 0, pause_reasons: [], hold_reasons: [], run_slot: null },
    activity: { state: 'idle' }
  } as unknown as ChatStore;
  const deps = {
    conversationId: 'conv-go-1',
    chat,
    ops: { begin, run: vi.fn(), settle() {} } as unknown as OpJournal,
    drafts: {
      set() {},
      load: async () => null,
      clear: async () => undefined
    } as unknown as DraftStore,
    uploads: {
      list: () => [
        {
          id: 'upload-1',
          phase: 'ready',
          attachmentId: 'att-1',
          name: 'report.txt',
          mime: 'text/plain',
          size: 12
        }
      ]
    } as unknown as UploadManager,
    config: () => ({
      max_attachment_bytes: 104_857_600,
      max_attachments_per_input: 10,
      max_input_text_bytes: 262_144,
      queue_limit: 100,
      upload_chunk_bytes: 8_388_608
    }),
    canSend: async () => 'ok' as const,
    connection: () => ({ phase: 'live' }) as unknown as ConnectionManager,
    now: () => 0,
    schedule: () => () => undefined,
    online: () => true
  } as unknown as ComposerDeps;
  return { deps, begin };
}

describe('named Go chat unsupported actions', () => {
  it('blocks branching in a pinned Go chat', () => {
    expect(
      branchingAllowed({
        side_of: null,
        harness: { id: 'opencode' },
        go_account: 'go-primary',
        go_confirmed: true
      } as never)
    ).toBe(false);
    expect(branchingAllowed({ side_of: null, harness: { id: 'opencode' } })).toBe(true);
  });

  it('refuses sending with attachments in a named chat without dropping the draft or uploading an ambient turn', async () => {
    const { deps, begin } = depsWith({ go_account: 'go-primary', go_confirmed: true });
    const model = new ComposerModel(deps);
    model.text = 'Текст остаётся';
    const gate = model.gate;
    expect(gate.ok).toBe(false);
    expect(gate.ok ? '' : gate.reason).toContain('Go');
    await model.send();
    expect(begin).not.toHaveBeenCalled();
    expect(model.text).toBe('Текст остаётся');
    expect(deps.uploads.list('conv-go-1')).toHaveLength(1);
  });

  it('explains the pinned profile and disables permission/preset changes in session settings', () => {
    let instance: ReturnType<typeof mount> | undefined;
    try {
      const target = document.createElement('div');
      document.body.appendChild(target);
      instance = mount(SessionSettings, {
        target,
        props: { chat: chatWith({ go_account: 'go-primary', go_confirmed: true }) }
      });
      flushSync();
      const text = target.textContent ?? '';
      expect(text).toContain('закреплён');
      expect(text).toContain('новом чате');
      const pinned = target.querySelector<HTMLElement>('[data-go-pinned]');
      expect(pinned).not.toBeNull();
      expect(pinned!.textContent).toContain('объявленных моделей');
      const labelOf = (label: string) =>
        [...target.querySelectorAll('label')].find((item) => item.textContent?.trim() === label);
      const presetLabel = labelOf('Новые инструкции');
      const preset = presetLabel ? target.querySelector<HTMLSelectElement>(`#${CSS.escape(presetLabel.htmlFor)}`) : null;
      expect(preset?.disabled).toBe(true);
      const permissionLabel = labelOf('Новый режим');
      const permission = permissionLabel
        ? target.querySelector<HTMLSelectElement>(`#${CSS.escape(permissionLabel.htmlFor)}`)
        : null;
      expect(permission?.disabled).toBe(true);
    } finally {
      if (instance) void unmount(instance);
      document.body.textContent = '';
    }
  });

  afterEach(() => {
    document.body.textContent = '';
  });
});
