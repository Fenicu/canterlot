import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';

const runtime = {
  list: { routingRevision: null, items: new Map() },
  machines: { items: new Map() },
};
vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => runtime }));
vi.mock('#lib/routing/titles.svelte.js', () => ({ routingTitles: { ensure: () => undefined, title: (key: string) => key } }));
vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  cancelSpawnQueue: vi.fn(),
  getSpawnQueue: vi.fn(),
  startSpawnQueueNow: vi.fn(),
}));

const { default: SpawnQueueStrip } = await import('#lib/screens/chat/SpawnQueueStrip.svelte');

let component: ReturnType<typeof mount> | undefined;

beforeEach(() => {
  // ticker uses intervals only when retained; the strip itself renders synchronously from chat.spawnQueue.
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.textContent = '';
});

describe('SpawnQueueStrip Go assignment', () => {
  it('shows the assigned Go account on a queued item instead of Auto', () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    const chat = {
      id: 'conv-1',
      spawnQueue: [
        {
          id: 'q1',
          parent_id: 'conv-1',
          title: 'Проверка',
          task_type: 'bugfix',
          level: 'high',
          harness: null,
          model: null,
          go_account: 'go-b',
          reason: 'stagger',
          detail: { detail: '' },
          state: 'queued',
          not_before: '2026-12-17T10:00:00.000Z',
          expires_at: '2026-12-17T11:00:00.000Z',
          attempts: 0,
          child_id: null,
          result: null,
          created_at: '2026-12-17T09:59:00.000Z',
          updated_at: '2026-12-17T09:59:00.000Z',
          position: 1,
        },
      ],
    };
    component = mount(SpawnQueueStrip, { target, props: { chat: chat as never } });
    flushSync();
    // Раскрываем список очереди.
    target.querySelector<HTMLButtonElement>('.head')!.click();
    flushSync();
    const item = target.querySelector<HTMLElement>('[data-queue-item="q1"]')!;
    expect(item.textContent).toContain('Подписка Go: go-b');
    expect(item.textContent).not.toContain('Подписка Go: Авто');
  });
});
