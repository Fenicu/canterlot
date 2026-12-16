import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { pane } from '#lib/shell/pane.svelte.js';
import { followHistory } from '../stubs/app-navigation.js';

const state = vi.hoisted(() => ({
  release: vi.fn(),
  resolve: undefined as ((value: { data: { conversation_id: string } }) => void) | undefined,
}));

vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  createSideChat: vi.fn(
    () =>
      new Promise<{ data: { conversation_id: string } }>((resolve) => {
        state.resolve = resolve;
      }),
  ),
  deleteSideChat: vi.fn(async () => ({ data: {} })),
  postInput: vi.fn(async () => ({ data: {} })),
}));

vi.mock('#lib/screens/chat/open.js', async (original) => ({
  ...(await original<typeof import('#lib/screens/chat/open.js')>()),
  leaseChatSession: vi.fn(() => ({
    chat: Promise.resolve({ id: 'side-1' }),
    release: state.release,
  })),
}));

const { default: SideChat } = await import('#lib/screens/chat/SideChat.svelte');

const parent = {
  id: 'parent-1',
  detail: null,
  activity: null,
  phase: null,
  execution: null,
} as never;

describe('side chat: sheet closed while the copy is being created', () => {
  let instance: ReturnType<typeof mount> | undefined;
  let unfollow: () => void;

  beforeEach(() => {
    unfollow = followHistory();
    HTMLDialogElement.prototype.showModal = function () {
      this.setAttribute('open', '');
    };
    HTMLDialogElement.prototype.close = function () {
      this.removeAttribute('open');
    };
    Element.prototype.getAnimations = () => [];
    state.release.mockClear();
    state.resolve = undefined;
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
    pane.mode = 'phone';
    unfollow();
  });

  it('keeps focus in the native chat across layout changes and restores its opener', async () => {
    const shell = document.createElement('main');
    shell.id = 'app-shell';
    const opener = document.createElement('button');
    document.body.appendChild(shell);
    shell.appendChild(opener);
    opener.focus();
    pane.mode = 'desktop';
    const onclose = vi.fn();
    instance = mount(SideChat, { target: shell, props: { parent, onclose, now: 0 } });
    flushSync();
    const panel = shell.querySelector('dialog[open]');
    expect(panel?.contains(document.activeElement)).toBe(true);
    expect(shell.inert).toBe(true);
    const original = document.activeElement;
    pane.mode = 'phone';
    flushSync();
    expect(shell.querySelector('dialog[open]')).toBe(panel);
    pane.mode = 'desktop';
    flushSync();
    expect(document.activeElement).toBe(original);
    panel!.dispatchEvent(new Event('cancel', { cancelable: true }));
    flushSync();
    expect(onclose).toHaveBeenCalledTimes(1);
    expect(shell.inert).toBe(false);
    expect(document.activeElement).toBe(opener);
  });

  it('releases the lease that arrived after the sheet closed', async () => {
    instance = mount(SideChat, {
      target: document.body,
      props: { parent, onclose: () => undefined, now: 0 },
    });
    flushSync();
    await vi.waitFor(() => expect(state.resolve).toBeDefined());

    await unmount(instance);
    instance = undefined;
    state.resolve!({ data: { conversation_id: 'side-1' } });
    await vi.waitFor(() => expect(state.release).toHaveBeenCalledTimes(1));
  });
});
