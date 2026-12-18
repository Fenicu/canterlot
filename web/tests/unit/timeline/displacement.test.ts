import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { RoutineReportsModel } from '#lib/routines/reports.js';
import { BlockModel } from '#lib/stores/blocks.js';
import { TimelineModel } from '#lib/stores/timeline.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import Timeline from '#lib/timeline/Timeline.svelte';
import { frame, motionTokens, setReducedMotion, ticker } from './support/live-motion';

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

const VIEW = 600;
const NOW = Date.parse('2026-12-18T10:00:00.000Z');

function offsetOf(node: HTMLElement | null): number {
  if (!node) return 0;
  const match = /([-0-9.]+)px/.exec(node.style.transform);
  return match ? Number(match[1]) : 0;
}

function answer(id: string, run: string, seq: string, text: string): BlockModel {
  const block = new BlockModel(id, 'text');
  block.text = text;
  block.state = 'final';
  block.agent = 'orchestrator';
  block.inputCommandId = run;
  block.createdSeq = seq;
  block.createdAt = NOW;
  return block;
}

describe('плавное вытеснение строк у низа', () => {
  let frames: ReturnType<typeof ticker>;
  let instance: ReturnType<typeof mount> | undefined;
  let target: HTMLDivElement;
  let timeline: TimelineModel;
  let contentHeight = 2400;
  let positions: WeakMap<Element, number>;
  let feed: HTMLElement;
  let seq = 0;
  let scrollTopDescriptor: PropertyDescriptor | undefined;
  let touched: Set<string>;
  let serial = 0;

  beforeEach(() => {
    document.documentElement.style.setProperty('--motion-scale', '1');
    document.documentElement.removeAttribute('data-motion');
    setReducedMotion(false);
    motionTokens();
    frames = ticker();
    vi.stubGlobal('ResizeObserver', Quiet);
    vi.stubGlobal('IntersectionObserver', Quiet);
    contentHeight = 2400;
    positions = new WeakMap();
    touched = new Set<string>();
    serial = 0;
    vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(VIEW);
    vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockImplementation(function (this: HTMLElement) {
      return this.classList?.contains('feed') ? contentHeight : 0;
    });
    scrollTopDescriptor = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollTop');
    Object.defineProperty(HTMLElement.prototype, 'scrollTop', {
      configurable: true,
      get(this: HTMLElement) {
        const value = positions.get(this) ?? 0;
        const max = Math.max(0, (this.scrollHeight || 0) - (this.clientHeight || 0));
        return Math.max(0, Math.min(value, max));
      },
      set(this: HTMLElement, value: number) {
        const max = Math.max(0, (this.scrollHeight || 0) - (this.clientHeight || 0));
        positions.set(this, Math.max(0, Math.min(Number(value) || 0, max)));
      }
    });
    timeline = new TimelineModel();
    seq = 1;
    const first = answer('answer-1', 'run-1', '1', 'Первый ответ.\n\n' + 'Строка. '.repeat(20));
    timeline.applyHistoryPage([{ kind: 'block', key: 'block:answer-1', seq: '1', block: first }], 'tail');
    const chat = {
      id: 'chat',
      timeline,
      routineReports: new RoutineReportsModel(),
      blocks: new SvelteMap([[first.id, first]]),
      requests: { items: new SvelteMap() },
      deltaMarks: [],
      deltaSerial: 0,
      get liveArrivalSerial() {
        return serial;
      },
      liveArrivalFor: () => 0,
      liveTouchedFor: (key: string) => touched.has(key),
      jumpRequest: null,
      takeJumpRequest: () => null,
      markRead: () => undefined,
      settings: { effective: null }
    } as unknown as ChatStore;
    target = document.createElement('div');
    document.body.appendChild(target);
    instance = mount(Timeline, { target, props: { chat, now: NOW } });
    flushSync();
    feed = target.querySelector<HTMLElement>('.feed')!;
    expect(feed).not.toBeNull();
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    if (scrollTopDescriptor) Object.defineProperty(HTMLElement.prototype, 'scrollTop', scrollTopDescriptor);
    else delete (HTMLElement.prototype as { scrollTop?: unknown }).scrollTop;
    scrollTopDescriptor = undefined;
    target?.remove();
    frames.dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.textContent = '';
    document.documentElement.removeAttribute('style');
    document.documentElement.removeAttribute('data-motion');
    setReducedMotion(false);
  });

  async function ready(): Promise<void> {
    await frame(frames);
    await frame(frames);
  }

  function rows(): HTMLElement[] {
    return [...feed.querySelectorAll<HTMLElement>('.row[data-kind="answer"]')];
  }

  function appendRow(text: string, grow: number, opts: { live?: boolean } = {}): void {
    const id = `answer-next-${++seq}`;
    const block = answer(id, `run-next-${seq}`, String(seq), text);
    if (opts.live !== false) {
      serial += 1;
      touched.add(`block:${id}`);
    }
    contentHeight += grow;
    timeline.upsert({ kind: 'block', key: `block:${id}`, seq: String(seq), block });
    flushSync();
  }

  it('moves_existing_rows_smoothly_with_a_bounded_retargeting_offset_and_clears_at_rest', async () => {
    await ready();
    const oldRow = rows()[0]!;
    expect(offsetOf(oldRow)).toBe(0);
    expect(offsetOf(rows()[1] ?? null)).toBe(0);

    appendRow('Второй ответ.', 400);
    await frame(frames);
    const secondRow = rows()[1]!;
    expect(offsetOf(oldRow)).toBeCloseTo(400, 0);
    expect(offsetOf(secondRow)).toBeCloseTo(offsetOf(oldRow), 1);

    await frame(frames, 80);
    const midway = offsetOf(oldRow);
    expect(midway).toBeGreaterThan(0);
    expect(midway).toBeLessThan(400);
    expect(offsetOf(secondRow)).toBeCloseTo(midway, 1);

    // Приход до окончания движения поднимает смещение заново для всех соседей,
    // включая только что появившуюся строку, но не выше экрана.
    appendRow('Третий ответ.', 500);
    await frame(frames);
    const thirdRow = rows()[2]!;
    const retargeted = offsetOf(oldRow);
    expect(retargeted).toBeGreaterThan(0);
    expect(retargeted).toBeLessThanOrEqual(VIEW + 0.001);
    expect(retargeted).toBeGreaterThanOrEqual(midway);
    for (const row of [oldRow, secondRow, thirdRow]) expect(offsetOf(row)).toBeCloseTo(retargeted, 1);
    for (let step = 0; step < 40; step++) await frame(frames);
    for (const row of rows()) expect(row.style.transform).toBe('');
    expect(feed.scrollTop).toBe(contentHeight - VIEW);
  });

  it('keeps_reading_history_fixed_without_transforms_or_scroll_stealing', async () => {
    await ready();
    const oldRow = rows()[0]!;
    feed.dispatchEvent(new Event('wheel'));
    feed.scrollTop = 0;
    feed.dispatchEvent(new Event('scroll'));
    flushSync();
    expect(feed.hasAttribute('data-pinned')).toBe(false);
    expect(offsetOf(oldRow)).toBe(0);

    appendRow('Новый ответ, пока читаю.', 400);
    await frame(frames);
    await frame(frames);
    expect(offsetOf(oldRow)).toBe(0);
    expect(feed.scrollTop).toBe(0);
    expect(feed.hasAttribute('data-pinned')).toBe(false);
  });

  it('snaps_transforms_when_the_owner_takes_over', async () => {
    await ready();
    const oldRow = rows()[0]!;
    appendRow('Второй ответ.', 400);
    await frame(frames);
    const offset = offsetOf(oldRow);
    expect(offset).toBeGreaterThan(0);
    const bottom = feed.scrollTop;
    expect(offsetOf(rows()[1]!)).toBeCloseTo(offset, 1);

    feed.dispatchEvent(new Event('wheel'));
    flushSync();
    expect(offsetOf(oldRow)).toBe(0);
    expect(offsetOf(rows()[1]!)).toBe(0);
    // Владелец прервал движение на середине: позиция прокрутки забирает сдвиг,
    // поэтому содержимое не схлопывается рывком.
    expect(feed.scrollTop).toBeCloseTo(bottom - offset, 1);

    await frame(frames, 16);
    appendRow('Третий ответ.', 300);
    await frame(frames);
    expect(offsetOf(oldRow)).toBe(0);
    expect(offsetOf(rows()[2]!)).toBe(0);
  });

  it('snapshot_and_history_growth_do_not_smooth_even_when_pinned', async () => {
    await ready();
    const oldRow = rows()[0]!;
    expect(offsetOf(oldRow)).toBe(0);
    appendRow('Ответ из снимка или страницы истории.', 400, { live: false });
    await frame(frames);
    expect(offsetOf(oldRow)).toBe(0);
    for (const row of rows()) expect(offsetOf(row)).toBe(0);
    expect(feed.scrollTop).toBe(contentHeight - VIEW);
    expect(feed.hasAttribute('data-pinned')).toBe(true);
  });

  it('snaps_transforms_when_motion_turns_off_mid_flight', async () => {
    await ready();
    const oldRow = rows()[0]!;
    appendRow('Второй ответ.', 400);
    await frame(frames);
    expect(offsetOf(oldRow)).toBeGreaterThan(0);

    document.documentElement.style.setProperty('--motion-scale', '0');
    document.documentElement.dataset.motion = 'off';
    await frame(frames);
    expect(offsetOf(oldRow)).toBe(0);
    expect(oldRow.style.transform).toBe('');
  });
});
