import { vi } from 'vitest';
import { flushSync } from 'svelte';

const BASE: Record<string, number> = {
  '--duration-expand': 240,
  '--duration-text-reveal': 180,
  '--duration-enter': 280,
  '--duration-label-in': 200,
  '--duration-branch-grow': 440,
  '--duration-fast': 160,
  '--duration-ink': 480,
  '--duration-todo-strike': 480
};

let reduced = false;

/** Переключает системную настройку уменьшения движения у поддельного matchMedia. */
export function setReducedMotion(value: boolean): void {
  reduced = value;
}

/** Токены движения без таблиц стилей: длительности читаются через probeMs, как в браузере. */
export function motionTokens(): void {
  if (typeof Element !== 'undefined' && typeof Element.prototype.animate !== 'function') {
    Object.defineProperty(Element.prototype, 'animate', {
      configurable: true,
      writable: true,
      value: () => ({
        cancel: () => undefined,
        finish: () => undefined,
        play: () => undefined,
        pause: () => undefined,
        currentTime: 0,
        playState: 'finished',
        finished: Promise.resolve(),
        onfinish: null,
        oncancel: null
      })
    });
  }
  vi.stubGlobal('matchMedia', () => ({
    get matches() {
      return reduced;
    },
    media: '(prefers-reduced-motion: reduce)',
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    addListener: () => undefined,
    removeListener: () => undefined,
    dispatchEvent: () => false,
    onchange: null
  }));
  vi.stubGlobal('getComputedStyle', (node: Element) => {
    const scale = document.documentElement.style.getPropertyValue('--motion-scale') || '1';
    const style = (node as HTMLElement).style;
    const rawDuration = style?.transitionDuration ?? '';
    const token = /var\((--[a-z-]+)\)/.exec(rawDuration)?.[1] ?? '';
    const duration = `${(BASE[token] ?? 0) * Number(scale)}ms`;
    return {
      lineHeight: '24.375px',
      transitionDuration: duration,
      getPropertyValue: (name: string) => {
        if (name === '--motion-scale') return scale;
        if (name === '--shift-enter') return '8px';
        if (name === '--shift-label') return '4px';
        if (name === '--ease-expand') return 'cubic-bezier(.3, .08, .16, 1)';
        if (name === '--ease-enter') return 'cubic-bezier(.22, 1, .36, 1)';
        if (name === '--ease-label') return 'cubic-bezier(.18, .8, .28, 1)';
        if (name.startsWith('--motion-base-')) {
          const ms = BASE[name.replace('--motion-base-', '--duration-')];
          return ms === undefined ? '' : `${ms}ms`;
        }
        return '';
      }
    } as unknown as CSSStyleDeclaration;
  });
}

/** Кадры и часы под рукой: проявление и сдвиги идут только по requestAnimationFrame. */
export function ticker() {
  const queue = new Map<number, FrameRequestCallback>();
  let next = 0;
  let now = 0;
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => {
    const id = ++next;
    queue.set(id, callback);
    return id;
  });
  vi.stubGlobal('cancelAnimationFrame', (id: number) => {
    queue.delete(id);
  });
  const clock = vi.spyOn(performance, 'now').mockImplementation(() => now);
  return {
    get now(): number {
      return now;
    },
    pending(): number {
      return queue.size;
    },
    advance(ms = 16): void {
      now += ms;
      const callbacks = [...queue.values()];
      queue.clear();
      for (const callback of callbacks) callback(now);
      flushSync();
    },
    dispose(): void {
      clock.mockRestore();
    }
  };
}

export async function frame(frames: ReturnType<typeof ticker>, ms = 16): Promise<void> {
  await Promise.resolve();
  frames.advance(ms);
  await Promise.resolve();
}
