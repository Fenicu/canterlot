import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import EventEntry from '#lib/timeline/EventEntry.svelte';
import { branchStartReasonLabel } from '#lib/format/labels.js';
import { freshInput, type InputOrigin, type InputView } from '#lib/stores/inputs.js';

// Ровно та служебная заметка, которую `branches::fallback_to_text_in_tx` кладёт в ленту:
// origin с событием branch_fallback и текст для владельца, а не для агента.
// Схема события не расширена ради этой заметки: лишний флаг остаётся в JSON хаба.
const FALLBACK_ORIGIN = {
  kind: 'event',
  chain_depth: 0,
  event: { kind: 'branch_fallback', branch_fallback: true }
} as unknown as InputOrigin;
const FALLBACK_NOTE =
  '_Нативную ветку создать не удалось: родная сессия источника не продолжилась. Ветка продолжена текстом._';

let instance: ReturnType<typeof mount> | undefined;

function render(input: InputView): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(EventEntry, {
    target,
    props: { input, conversationId: '00000000-0000-4000-8000-0000000000c1', open: false, onToggle: () => {} }
  });
  flushSync();
  return target;
}

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

describe('timeline/EventEntry: заметка о текстовой ветке', () => {
  it('берёт причину из origin, а не показывает текст заметки или код события', () => {
    const input = freshInput('k1', FALLBACK_NOTE, Date.parse('2026-11-10T12:00:00.000Z'));
    input.state = 'accepted';
    input.placement = 'feed';
    input.origin = FALLBACK_ORIGIN;

    const target = render(input);
    const line = target.querySelector('[data-event-kind="branch_fallback"]');

    expect(line?.textContent).toBe(`Ветка продолжена текстом: ${branchStartReasonLabel('fork_failed')}`);
    expect(target.textContent).not.toContain('_Нативную ветку');
    expect(target.textContent).not.toContain('branch_fallback');
  });
});
