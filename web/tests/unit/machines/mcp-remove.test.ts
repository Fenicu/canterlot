import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { followHistory } from '../stubs/app-navigation.js';

const view = {
  delegate_mcp_servers: null,
  delegate_defaults: [],
  clis: [
    {
      harness: 'codex',
      installed: true,
      source: 'user',
      error: '',
      digest: 'd1',
      servers: [
        {
          name: 'docs',
          scope: 'user',
          transport: 'stdio',
          command: 'npx docs',
          host: '',
          enabled: true,
          needs_auth: false,
          env_keys: [],
          header_keys: [],
        },
      ],
    },
  ],
};

const removeServer = vi.fn(async () => ({
  data: { results: [{ harness: 'codex', code: 'ok' }] },
}));

vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  getMachineMcpServers: vi.fn(async () => ({ data: view })),
  removeMachineMcpServer: removeServer,
}));

const { default: McpSection } = await import('#lib/screens/machines/McpSection.svelte');

const click = (name: string, root: ParentNode = document) => {
  [...root.querySelectorAll('button')]
    .find((node) => node.textContent?.trim() === name)!
    .dispatchEvent(new MouseEvent('click', { bubbles: true }));
  flushSync();
};

describe('machines screen: removing an MCP server', () => {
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
    removeServer.mockClear();
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
    unfollow();
  });

  it('asks_for_confirmation_and_names_the_server', async () => {
    instance = mount(McpSection, { target: document.body, props: { machineId: 'm1' } });
    flushSync();
    await vi.waitFor(() => expect(document.body.textContent).toContain('docs'));

    click('Удалить');
    expect(removeServer).not.toHaveBeenCalled();
    const dialog = document.querySelector('dialog[open]');
    expect(dialog).not.toBeNull();
    expect(dialog!.textContent).toContain('docs');

    click('Удалить', dialog!);
    await vi.waitFor(() => expect(removeServer).toHaveBeenCalledWith('m1', 'docs', ['codex']));
  });
});
