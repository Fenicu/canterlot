import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import SessionSettings from '#lib/screens/chat/SessionSettings.svelte';
import type { MachineRecord } from '#lib/stores/machines.svelte.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import {
  MODEL,
  MODEL_ALT,
  account,
  chatWith,
  consumer,
  twoAccountsView
} from './fixtures.js';

const mocks = vi.hoisted(() => ({
  getGoAccounts: vi.fn(),
  listPresets: vi.fn(async () => ({ data: [] }))
}));

vi.mock('#lib/api/client.js', () => ({
  listPresets: mocks.listPresets
}));
vi.mock('#lib/go/api.js', () => ({
  getGoAccounts: mocks.getGoAccounts,
  goAccountsUnavailable: () => false
}));

const machine = {
  harnesses: [
    {
      id: 'opencode',
      title: 'OpenCode',
      provider: 'opencode',
      permission_modes: ['owner'],
      models: [{ id: 'ambient/other', title: 'Другая', efforts: ['low'] }]
    }
  ]
} as unknown as MachineRecord;

function pinnedView() {
  const view = twoAccountsView();
  view.accounts = [
    account('go-primary', {
      consumers: [
        consumer({
          harness: 'opencode',
          models: [
            { model: MODEL, efforts: ['medium', 'high'], default_effort: 'medium' },
            { model: MODEL_ALT, efforts: ['high'], default_effort: 'high' }
          ]
        })
      ]
    })
  ];
  return view;
}

function namedChat(effort = 'medium', preset: unknown = null): ChatStore {
  return chatWith(
    { go_account: 'go-primary', go_confirmed: true },
    {
      settings: {
        effective: {
          model: MODEL,
          effort,
          permission_mode: 'owner',
          instruction_profile: 'clean',
          ...(preset ? { instruction_preset: preset } : {})
        },
        pending: {},
        rev: 1
      },
      crunch: { enabled: false, resume_text: null }
    }
  );
}

let instance: ReturnType<typeof mount> | undefined;

function render(chat: ChatStore, goEnabled = true, extra: Record<string, unknown> = {}): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(SessionSettings, {
    target,
    props: { chat, machine, goEnabled, ...extra } as never
  });
  flushSync();
  return target;
}

async function settle(): Promise<void> {
  await tick();
  flushSync();
}

const control = (target: HTMLElement, id: string) =>
  target.querySelector<HTMLSelectElement>(`#${CSS.escape(id)}`);

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
  vi.clearAllMocks();
});

describe('chat/SessionSettings pinned Go profile', () => {
  it('loads declared models for the bound account and switches model with its own effort', async () => {
    mocks.getGoAccounts.mockResolvedValue({ data: pinnedView() });
    const target = render(namedChat('medium'));
    await vi.waitFor(() => expect(mocks.getGoAccounts).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => {
      const values = [...(control(target, 'model')?.options ?? [])].map((option) => option.value);
      expect(values).toContain(MODEL_ALT);
    });
    const values = [...control(target, 'model')!.options].map((option) => option.value);
    expect(values).toContain(MODEL);
    expect(values).not.toContain('ambient/other');

    const model = control(target, 'model')!;
    model.value = MODEL_ALT;
    model.dispatchEvent(new Event('change', { bubbles: true }));
    await settle();
    expect(control(target, 'effort')!.value).toBe('high');
    expect(control(target, 'effort')!.value).not.toBe('low');
  });

  it('performs no Go inventory request for legacy or gate-off chats', async () => {
    render(chatWith(), true);
    await settle();
    expect(mocks.getGoAccounts).not.toHaveBeenCalled();
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';

    render(namedChat(), false);
    await settle();
    expect(mocks.getGoAccounts).not.toHaveBeenCalled();
  });

  it('keeps the current model and effort when inventory loading fails and never adopts an ambient effort', async () => {
    mocks.getGoAccounts.mockRejectedValue(new Error('down'));
    const target = render(namedChat('high'));
    await vi.waitFor(() => expect(mocks.getGoAccounts).toHaveBeenCalledTimes(1));
    await settle();
    expect(control(target, 'model')!.value).toBe(MODEL);
    expect(control(target, 'effort')!.value).toBe('high');
  });

  it('hides applying a new instruction version in a named chat', async () => {
    mocks.getGoAccounts.mockResolvedValue({ data: pinnedView() });
    const target = render(
      namedChat('medium', {
        id: 'preset-1',
        kind: 'custom',
        title: 'Свои инструкции',
        revision: 1,
        current_revision: 2,
        deleted: false
      })
    );
    await settle();
    expect(target.textContent).toContain('Инструкции изменены после применения');
    expect([...target.querySelectorAll('button')].some((item) => item.textContent?.includes('Применить новую версию'))).toBe(false);
  });
});
