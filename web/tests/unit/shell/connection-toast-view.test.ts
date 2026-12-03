import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { mountAnnouncements } from '#lib/a11y/announce.js';
import ConnectionBanner from '#lib/shell/ConnectionBanner.svelte';
import ConnectionToast from '#lib/shell/ConnectionToast.svelte';

describe('shell/connection toast view', () => {
  let instance: ReturnType<typeof mount> | undefined;
  let announcements: { destroy(): void } | undefined;
  let host: HTMLElement;

  beforeEach(() => {
    vi.useFakeTimers();
    // Без движения переходы Svelte не держат уходящий узел: проверяется сам тост, а не анимация.
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    host = document.createElement('div');
    document.body.append(host);
    announcements = mountAnnouncements(host);
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    announcements?.destroy();
    document.body.textContent = '';
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  function show(props: { lastAt?: number } = {}): void {
    instance = mount(ConnectionToast, { target: document.body, props: { phase: 'offline', since: 0, now: 0, ...props } });
    flushSync();
  }
  const toast = () => document.querySelector<HTMLButtonElement>('[data-toast="link"]');

  it('names the day when the data is older than today', () => {
    vi.setSystemTime(new Date(2026, 0, 2, 9, 0));
    show({ lastAt: new Date(2026, 0, 1, 14, 32).getTime() });
    expect(toast()?.textContent).toContain('данные на вчера 14:32');
  });

  it('says what happened, dates the data and reads it out', () => {
    vi.setSystemTime(new Date(2026, 0, 1, 15, 0));
    show({ lastAt: new Date(2026, 0, 1, 14, 32).getTime() });
    expect(toast()?.textContent).toContain('Нет связи с сервером. Переподключаюсь…');
    expect(toast()?.textContent).toContain('данные на 14:32');
    vi.advanceTimersByTime(1);
    expect(host.textContent).toBe('Нет связи с сервером. Переподключаюсь…');
  });

  it('omits the stamp until a frame has arrived', () => {
    show();
    expect(toast()?.textContent).not.toContain('данные на');
  });

  it('is dismissed by a tap', () => {
    show();
    toast()!.click();
    vi.advanceTimersByTime(1_000);
    flushSync();
    expect(toast()).toBeNull();
  });

  it('is dismissed by a swipe up and ignores a small or downward move', () => {
    show();
    const pointer = (type: string, clientY: number) => {
      toast()!.dispatchEvent(new MouseEvent(type, { bubbles: true, clientY }));
      flushSync();
    };
    pointer('pointerdown', 60);
    pointer('pointermove', 55);
    pointer('pointermove', 90);
    pointer('pointerup', 90);
    expect(toast()).not.toBeNull();
    pointer('pointerdown', 60);
    pointer('pointermove', 30);
    vi.advanceTimersByTime(1_000);
    flushSync();
    expect(toast()).toBeNull();
  });

  it('leaves the banner to the other states: no link notice and no strip in the list', () => {
    instance = mount(ConnectionBanner, {
      target: document.body,
      props: { phase: 'offline', scope: 'idle', ownSlot: true, onrefresh: () => undefined }
    });
    flushSync();
    expect(document.querySelector('[data-banner]')).toBeNull();
    expect(document.querySelector('.ownSlot')).toBeNull();
    expect(document.body.textContent).not.toContain('Нет связи');
  });

  it('keeps a cloud card in the banner while the link is down', () => {
    instance = mount(ConnectionBanner, {
      target: document.body,
      props: { phase: 'offline', scope: 'idle', ownSlot: true, cloud: { text: 'Облачное окно ждёт решения', label: 'Открыть', run: () => undefined }, onrefresh: () => undefined }
    });
    flushSync();
    expect(document.querySelector('[data-banner="cloud"]')).not.toBeNull();
  });
});
