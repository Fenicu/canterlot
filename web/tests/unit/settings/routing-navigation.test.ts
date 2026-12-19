import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { pane } from '#lib/shell/pane.svelte.js';
import { page } from '../stubs/app-state.svelte.js';

const api = vi.hoisted(() => ({
  me: vi.fn(),
  getRoutingPolicy: vi.fn(),
  putRoutingPolicy: vi.fn(),
  listMachines: vi.fn(async () => ({ data: [] })),
  getSpawnWhitelist: vi.fn()
}));
vi.mock('#lib/api/client.js', async (original) => ({ ...(await original<typeof import('#lib/api/client.js')>()), ...api }));
vi.mock('#lib/api/config.js', () => ({ loadConfig: async () => ({ version: '1.0.0' }) }));
// Соседние разделы не обращаются к сети даже при открытии вкладки лимитов.
vi.mock('#lib/api/http.js', async (original) => ({
  ...(await original<typeof import('#lib/api/http.js')>()),
  http: vi.fn().mockRejectedValue(new Error('offline'))
}));
vi.mock('#lib/app/browser.js', () => ({
  browserRuntime: async () => ({ ownerId: (await api.me()).data.owner_id, list: {}, machines: { items: new Map() }, connection: { status: { phase: 'live' } } })
}));
const { default: SettingsScreen } = await import('#lib/screens/settings/SettingsScreen.svelte');

function policy(revision: number, title: string) {
  const task = { title, candidates: [{ harness: 'codex', model: 'default' }] };
  const saved = { task_types: { review: task } };
  return { data: { revision, policy: saved, builtin: { task_types: {} } } };
}

const input = () => document.querySelector<HTMLInputElement>('[data-settings-pane="routing"] [aria-label="Название типа review"]');
const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>('[data-role="policy-actions"] button')]
  .find((node) => node.textContent === label);
function visit(path: string) {
  page.url = new URL(path, 'http://localhost');
  flushSync();
}
function change(value: string) {
  const field = input()!;
  field.value = value;
  field.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

describe('routing edits within settings', () => {
  let screen: ReturnType<typeof mount>;
  async function open() {
    visit('/settings?c=routing');
    screen = mount(SettingsScreen, { target: document.body });
    flushSync();
    await vi.waitFor(() => expect(input()?.value).toBe('Проверка'));
    change('Оценка задачи');
    expect(button('Отменить правки')).toBeDefined();
  }
  beforeEach(() => {
    api.me.mockResolvedValue({ data: { owner_id: 'first', login: 'demo' } });
    api.getRoutingPolicy.mockResolvedValue(policy(1, 'Проверка'));
    api.getSpawnWhitelist.mockResolvedValue({ data: { entries: [], is_default: true } });
  });
  afterEach(async () => {
    await unmount(screen);
    document.body.textContent = '';
    pane.mode = 'phone';
    vi.clearAllMocks();
  });

  it.each(['phone', 'desktop'] as const)('keeps unsaved changes until cancelled on %s', async mode => {
    pane.mode = mode;
    await open();
    const away = mode === 'phone' ? '/settings' : '/settings?c=limits';
    visit(away);
    expect(document.querySelector('main')?.dataset.settings).toBe(mode === 'phone' ? 'index' : 'limits');
    expect(input()).toBeNull();
    visit('/settings?c=routing');
    await vi.waitFor(() => expect(input()).not.toBeNull());
    expect(input()?.value).toBe('Оценка задачи');
    button('Отменить правки')!.click();
    flushSync();
    expect(input()?.value).toBe('Проверка');
    expect(document.activeElement?.getAttribute('data-role')).toBe('policy-status');
    visit(away);
    visit('/settings?c=routing');
    await vi.waitFor(() => expect(input()?.value).toBe('Проверка'));
    expect(button('Отменить правки')).toBeUndefined();
    expect(api.putRoutingPolicy).not.toHaveBeenCalled();
  });

  it('refreshes the whitelist without saving or replacing edits on return', async () => {
    await open();
    expect(document.querySelector('[data-role="not-whitelisted"]')).not.toBeNull();
    visit('/settings');
    api.getSpawnWhitelist.mockResolvedValue({ data: { entries: [{ harness: 'codex', model: 'default' }] } });
    visit('/settings?c=routing');
    await vi.waitFor(() => expect(document.querySelector('[data-role="not-whitelisted"]')).toBeNull());
    expect(input()?.value).toBe('Оценка задачи');
    expect(api.putRoutingPolicy).not.toHaveBeenCalled();

    api.putRoutingPolicy.mockResolvedValue(policy(2, 'Оценка задачи'));
    button('Сохранить')!.click();
    await vi.waitFor(() => expect(button('Отменить правки')).toBeUndefined());
    expect(api.putRoutingPolicy).toHaveBeenCalledTimes(1);
    expect(api.putRoutingPolicy.mock.calls[0]?.[0]).toMatchObject({
      revision: 1, policy: { task_types: { review: { title: 'Оценка задачи' } } }
    });
  });

  it('does not rebase edits onto a policy changed while away', async () => {
    await open();
    visit('/settings');
    api.getRoutingPolicy.mockResolvedValue(policy(2, 'Обновлено'));
    visit('/settings?c=routing');
    await vi.waitFor(() => expect(input()).not.toBeNull());
    expect(input()?.value).toBe('Оценка задачи');
    await vi.waitFor(() => expect(document.querySelector('[data-role="policy-conflict"]')).not.toBeNull());
    expect(button('Сохранить')?.disabled).toBe(true);
    button('Отменить правки')!.click();
    await vi.waitFor(() => expect(input()?.value).toBe('Обновлено'));
    expect(document.querySelector('[data-role="policy-conflict"]')).toBeNull();
    expect(api.putRoutingPolicy).not.toHaveBeenCalled();
  });

  it('forgets the draft when the owner leaves settings', async () => {
    await open();
    visit('/settings');
    await unmount(screen);
    api.me.mockResolvedValue({ data: { owner_id: 'next', login: 'another' } });
    visit('/settings?c=routing');
    screen = mount(SettingsScreen, { target: document.body });
    await vi.waitFor(() => expect(input()?.value).toBe('Проверка'));
    expect(api.putRoutingPolicy).not.toHaveBeenCalled();
  });
});
