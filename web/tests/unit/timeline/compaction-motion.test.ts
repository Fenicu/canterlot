import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import { setMotionScale } from '#lib/motion.js';
import type { CompactionModel } from '#lib/stores/timeline.js';
import CompactionRow from '#lib/timeline/CompactionRow.svelte';

let instance: ReturnType<typeof mount>;
const target = document.createElement('div');
const mark = () => target.querySelector('[aria-hidden="true"]');
const episode: CompactionModel = {
  id: 'a', trigger: 'auto', ok: null, preTokens: null, createdAt: 1000, finishedAt: null
};

function show(start = episode) {
  const rows = new SvelteMap([['current', start]]);
  instance = mount(CompactionRow, {
    target,
    props: { get compaction() { return rows.get('current')!; }, now: 5000 }
  });
  flushSync();
  return (ok: boolean | null, id = 'a') => {
    rows.set('current', { ...episode, id, ok, finishedAt: ok === null ? null : 5000 });
    flushSync();
  };
}

beforeEach(() => {
  document.body.append(target);
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  vi.stubGlobal('IntersectionObserver', undefined);
});

afterEach(() => {
  void unmount(instance);
  target.remove();
  target.textContent = '';
  document.documentElement.style.removeProperty('--motion-scale');
  delete document.documentElement.dataset.motion;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it('settles only the observed success and clears it when motion stops without animationend', async () => {
  const change = show();
  expect(mark()).not.toBeNull();
  change(true);
  expect(target.textContent).toContain('Контекст сжат');
  expect(mark()).not.toBeNull();
  // Повторный снимок того же итога до конца росчерка не должен оборвать его.
  const original = mark();
  change(true);
  expect(mark()).toBe(original);
  setMotionScale(0);
  await Promise.resolve();
  flushSync();
  expect(mark()).toBeNull();
  setMotionScale(1);
  change(true);
  expect(mark()).toBeNull();
});

it('never settles a failed or replaced episode', () => {
  const change = show();
  change(false);
  expect(mark()).toBeNull();
  change(null);
  change(true, 'b');
  expect(mark()).toBeNull();
});

it('leaves history and background completion still', () => {
  const change = show({ ...episode, ok: true });
  expect(mark()).toBeNull();
  change(null);
  vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
  change(true);
  expect(mark()).toBeNull();
});

it('skips settlement when motion is already off or the snapshot is stale', () => {
  const change = show();
  setMotionScale(0);
  change(true);
  expect(mark()).toBeNull();
  setMotionScale(1);
  change(null);
  target.setAttribute('data-stale', '');
  change(true);
  target.removeAttribute('data-stale');
  expect(mark()).toBeNull();
});
