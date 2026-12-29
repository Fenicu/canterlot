import { afterEach, expect, it, vi } from 'vitest';
import { flushSync, mount, tick, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { RoutineReportsModel } from '#lib/routines/reports.js';
import { BlockModel, type BlockPage } from '#lib/stores/blocks.js';
import { cell } from '#lib/stores/cell.svelte.js';
import type { ChatStore } from '#lib/stores/chat.svelte.js';
import { TimelineModel, type TimelineEntry } from '#lib/stores/timeline.js';
import Timeline from '#lib/timeline/Timeline.svelte';

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

let instance: ReturnType<typeof mount>;
afterEach(async () => {
  await unmount(instance);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  document.body.textContent = '';
});

function render(pages?: () => AsyncIterable<BlockPage>) {
  vi.useFakeTimers({ toFake: ['requestAnimationFrame', 'cancelAnimationFrame'] });
  vi.stubGlobal('ResizeObserver', Quiet);
  vi.stubGlobal('IntersectionObserver', Quiet);
  vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(600);
  const height = vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(2400);
  const block = new BlockModel('answer', 'text');
  block.text = 'Начало\n\n'.repeat(12);
  const entry: TimelineEntry = { kind: 'block', key: 'block:answer', seq: '2', block };
  const timeline = new TimelineModel();
  const call = new BlockModel('call', 'tool_call');
  const output = new BlockModel('output', 'tool_result');
  if (pages) {
    call.toolName = 'bash';
    call.text = '{"command":"node check.mjs"}';
    call.state = output.state = 'final';
    call.inputCommandId = output.inputCommandId = 'run';
    output.parentId = call.id;
    output.text = log;
    output.contentBytes = log.length;
    timeline.applyHistoryPage([
      { kind: 'block', key: 'block:call', seq: '1', block: call },
      { kind: 'block', key: 'block:output', seq: '2', block: output }
    ], 'tail');
  } else timeline.applyHistoryPage([entry], 'tail');
  const serial = cell(7);
  const chat = {
    id: 'chat', navigation: 0, timeline, routineReports: new RoutineReportsModel(),
    blocks: new SvelteMap([[call.id, call], [output.id, output]]), blockContent: pages,
    requests: { items: new SvelteMap() }, deltaMarks: [], get deltaSerial() { return serial.get(); },
    takeJumpRequest: () => null, markRead: () => undefined, settings: { effective: null }
  } as unknown as ChatStore;
  instance = mount(Timeline, { target: document.body, props: { chat, now: 1 } });
  flushSync();
  const feed = document.querySelector<HTMLElement>('.feed')!;
  const jump = () => document.querySelector<HTMLButtonElement>('.jump');
  function readAbove(top = 1200) {
    feed.dispatchEvent(new Event('wheel'));
    feed.scrollTop = top;
    feed.dispatchEvent(new Event('scroll'));
    flushSync();
    expect(feed.hasAttribute('data-pinned')).toBe(false);
  }
  function delta() {
    block.text += 'Продолжение\n\n'.repeat(24);
    block.rev++;
    serial.set(serial.get() + 1);
    flushSync();
    vi.advanceTimersToNextFrame();
    flushSync();
  }
  return { feed, jump, block, timeline, entry, height, readAbove, delta, serial, output, chat };
}

it('offers a return for one growing answer without moving the reader, and clears it on return', () => {
  const { feed, jump, height, readAbove, delta } = render();
  delta();
  expect(jump()).toBeNull();
  readAbove();
  expect(jump()?.textContent).toBe('К последним сообщениям');
  height.mockReturnValue(4300);
  delta();
  expect(feed.scrollTop).toBe(1200);
  expect(jump()?.textContent).toBe('К новым сообщениям');
  readAbove(800);
  jump()!.click();
  flushSync();
  expect(feed.hasAttribute('data-pinned')).toBe(true);
  expect(jump()).toBeNull();
  delta();
  expect(jump()).toBeNull();
});

it('does not re-pin a small move under the finger or require a frame for the next large delta', () => {
  const { feed, jump, block, height, readAbove, delta, serial } = render();
  feed.dispatchEvent(new Event('touchstart'));
  readAbove(1780);
  delta();
  expect(feed.hasAttribute('data-pinned')).toBe(false);
  expect(jump()?.textContent).toBe('К последним сообщениям');
  height.mockReturnValue(3500);
  block.text += 'Новый абзац';
  serial.set(serial.get() + 1);
  flushSync();
  expect(jump()).not.toBeNull();
  expect(feed.scrollTop).toBe(1780);
});

it('does not replay the last delta on history, reflow, or an unrelated delta', () => {
  const { jump, block, timeline, entry, height, readAbove, serial } = render();
  readAbove();
  height.mockReturnValue(4500);
  const older = new BlockModel('older', 'text');
  older.state = 'final';
  timeline.applyHistoryPage([{ kind: 'block', key: 'block:older', seq: '1', block: older }], 'older');
  flushSync();
  block.text += 'Из истории\n'.repeat(50);
  timeline.applyHistoryPage([entry], 'tail');
  flushSync();
  serial.set(serial.get() + 1);
  flushSync();
  vi.advanceTimersToNextFrame();
  flushSync();
  expect(jump()?.textContent).toBe('К последним сообщениям');
});

const log = Array.from({ length: 361 }, (_, i) => `row ${i + 1}: ${'x'.repeat(i % 90)}`).join('\n');
const page = (content = log, offset = 0): BlockPage => ({
  content, offset, total_bytes: log.length, state: 'final', rev: 1,
  next_offset: content.length + offset < log.length ? offset + content.length : null
});

function openLog(pages: () => AsyncIterable<BlockPage>) {
  const view = render(pages);
  const { feed, readAbove, height } = view;
  height.mockReturnValue(3200);
  const button = (label: string) => [...feed.querySelectorAll('button')].find(b => b.textContent?.startsWith(label))!;
  feed.querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!.click();
  flushSync();
  const out = feed.querySelector<HTMLElement>('.out')!;
  expect(out?.textContent).toContain('row 361:');
  expect(out.textContent).not.toContain('row 1:');
  // Высоты после переноса строк, а не число строк, умноженное на константу.
  const shift = () => out.textContent?.includes('row 1:') ? (out.textContent.includes('row 300:') ? 19584 : 3120) : 0;
  height.mockImplementation(() => 3200 + shift());
  const line = () => 1600 + shift() - feed.scrollTop;
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    const rect = (y: number, height: number) => new DOMRect(0, y - feed.scrollTop, 384, height);
    if (this === feed) return new DOMRect(0, 0, 384, 600);
    if (this.dataset.kind === 'day') return rect(0, 32);
    if (this === out) return rect(1000, 848 + shift());
    if (this.matches('.out pre')) return rect(1000, 800 + shift());
    if (this.matches('.out pre span')) return rect(1000 + shift(), 800);
    if (this.matches('.out button')) return rect(this.textContent === 'К концу вывода' ? 1000 : 1800 + shift(), 48);
    return rect(0, 2400 + shift());
  });
  readAbove(1300);
  const more = button('Показать полностью');
  more.focus();
  more.click();
  flushSync();
  return { ...view, out, line, button };
}

it('keeps the wrapped line at its current offset, including a move during loading', async () => {
  const pending = Promise.withResolvers<BlockPage>();
  const { out, feed, readAbove, line, button } = openLog(async function* () { yield await pending.promise; });
  readAbove(1263);
  const before = line();
  pending.resolve(page());
  await vi.waitFor(() => expect(out.textContent).toContain('row 1:'));
  expect(line()).toBe(before);
  expect(feed.hasAttribute('data-pinned')).toBe(false);
  const start = button('К началу вывода');
  const end = button('К концу вывода');
  expect(document.activeElement === start).toBe(true);
  start.click();
  expect(document.activeElement).toBe(end);
  expect(feed.scrollTop).toBeLessThanOrEqual(1000);
  end.click();
  expect(document.activeElement).toBe(start);
  expect(line()).toBeGreaterThan(0);
  expect(line()).toBeLessThan(600);
});

it('does not switch the virtual window away from the latest input when expansion keeps the bottom visible', async () => {
  const pending = Promise.withResolvers<BlockPage>();
  const { out, feed, height, line } = openLog(async function* () { yield await pending.promise; });
  height.mockImplementation(() => 2260 + (out.textContent?.includes('row 1:') ? 19584 : 0));
  feed.scrollTop = 1660;
  feed.dispatchEvent(new Event('scroll'));
  flushSync();
  expect(feed.hasAttribute('data-pinned')).toBe(true);
  const before = line();
  pending.resolve(page());
  await vi.waitFor(() => expect(out.textContent).toContain('row 1:'));
  expect(line()).toBe(before);
  expect(feed.hasAttribute('data-pinned')).toBe(true);
});

it('does not pull a reader back to the output after scrolling above it during the request', async () => {
  const pending = Promise.withResolvers<BlockPage>();
  const { out, feed, readAbove } = openLog(async function* () { yield await pending.promise; });
  readAbove(250);
  const other = feed.querySelector<HTMLButtonElement>('.head button')!;
  other.focus();
  pending.resolve(page());
  await vi.waitFor(() => expect(out.textContent).toContain('row 1:'));
  expect(feed.scrollTop).toBe(250);
  expect(document.activeElement === other).toBe(true);
});

it('keeps content below the output in place when the reader moves on to an error', async () => {
  const pending = Promise.withResolvers<BlockPage>();
  const { out, feed, readAbove } = openLog(async function* () { yield await pending.promise; });
  readAbove(1900);
  const before = out.getBoundingClientRect().bottom;
  pending.resolve(page());
  await vi.waitFor(() => expect(out.textContent).toContain('row 1:'));
  expect(out.getBoundingClientRect().bottom).toBe(before);
  expect(feed.scrollTop).toBe(1900 + 19584);
});

it('finds the previous tail even if later lines arrived on the server', async () => {
  const extra = '\nlate output';
  const { out, line } = openLog(async function* () { yield { ...page(log + extra), total_bytes: log.length + extra.length }; });
  await vi.waitFor(() => expect(out.textContent).toContain(extra));
  expect(out.querySelector('pre')?.textContent).toBe(log + extra);
  expect(out.querySelector('pre span')?.textContent).toMatch(/^row 342:/);
  expect(line()).toBe(300);
});

it('preserves the tail across pages, failure and retry without appending a page twice', async () => {
  const cut = log.indexOf('row 60:');
  let requests = 0;
  const { out, line, button } = openLog(async function* () {
    requests++;
    yield page(log.slice(0, cut));
    if (requests === 2) throw new Error('offline');
    yield page(log.slice(cut), cut);
  });
  await vi.waitFor(() => expect(button('Показать ещё')).toBeDefined());
  expect(line()).toBe(300);
  expect(out.textContent).toContain('row 361:');
  expect(out.textContent).not.toContain('row 300:');
  button('Показать ещё').click();
  await vi.waitFor(() => expect(out.querySelector('[role=status]')).not.toBeNull());
  expect(line()).toBe(300);
  button('Показать ещё').click();
  button('Показать ещё').click();
  await vi.waitFor(() => expect(out.textContent).toContain('row 300:'));
  expect(requests).toBe(3);
  expect(out.querySelector('[role=status]')).toBeNull();
  expect(button('Показать ещё')).toBeUndefined();
  expect(out.querySelector('pre')?.textContent).toBe(log);
  expect(line()).toBe(300);
});

it('ignores a response to a collapsed output', async () => {
  const pending = Promise.withResolvers<BlockPage>();
  const { feed, out } = openLog(async function* () { yield await pending.promise; });
  feed.querySelector<HTMLButtonElement>('button[aria-expanded="true"]')!.click();
  flushSync();
  pending.resolve(page());
  await vi.waitFor(() => expect(out.isConnected).toBe(false));
  expect(feed.scrollTop).toBe(1300);
  expect(feed.textContent).not.toContain('row 1:');
});

it.each(['detached history', 'new navigation', 'new scroll'])(
  'does not pin the local bottom after a manual collapse with %s',
  async scenario => {
    const pending = Promise.withResolvers<BlockPage>();
    const { feed, timeline, height, chat, readAbove } = openLog(async function* () { yield await pending.promise; });
    if (scenario === 'detached history') timeline.tailDetached = true;
    flushSync();
    height.mockReturnValue(1900);
    feed.querySelector<HTMLButtonElement>('button[aria-expanded="true"]')!.click();
    flushSync();
    if (scenario === 'new navigation') chat.navigation++;
    if (scenario === 'new scroll') readAbove(1280);
    pending.resolve(page());
    // Сначала сворачивание, затем снятие временной минимальной высоты.
    await tick();
    await tick();
    flushSync();
    expect(feed.querySelector('.out')).toBeNull();
    expect(feed.querySelector<HTMLElement>('.flow')!.style.minHeight).toBe('');
    expect(feed.hasAttribute('data-pinned')).toBe(false);
    expect(feed.scrollTop).toBe(scenario === 'new scroll' ? 1280 : 1300);
  }
);
