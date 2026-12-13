import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { BlockModel } from '#lib/stores/blocks.js';
import { DilSession } from '#lib/timeline/dilSession.svelte.js';
import DilSessionHarness from './dil-session-harness.svelte';

const FORM = [
  '{@body const [note, setNote] = DIL.useState("", { key: "note" })}',
  '<box><textarea value={note} onChange={setNote} placeholder="Заметка" rows={2} /></box>'
].join('\n');

let instance: ReturnType<typeof mount> | undefined;

function makeBlock(text: string, state: BlockModel['state'] = 'final'): BlockModel {
  const block = new BlockModel('b-session', 'text');
  block.mainAssistantText = true;
  block.agent = 'main';
  block.parentId = null;
  block.text = text;
  block.state = state;
  block.rev = 1;
  block.inputCommandId = 'run-1';
  block.createdAt = Date.now() - 60_000;
  block.startedAt = block.createdAt;
  block.finishedAt = block.createdAt;
  return block;
}

function render(session: DilSession, block: BlockModel): HTMLElement {
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(DilSessionHarness, { target, props: { session, block } });
  flushSync();
  return target;
}

function typeInto(area: HTMLTextAreaElement, value: string): void {
  area.value = value;
  area.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

describe('session state across block transitions', () => {
  it('revokes_edits_when_the_source_becomes_plain_markdown_and_returns', () => {
    const session = new DilSession('chat-1');
    const block = makeBlock(FORM);
    const target = render(session, block);
    typeInto(target.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]')!, 'черновик формы');
    expect(target.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('черновик формы');

    block.text = 'Обычный текст без карточки.';
    flushSync();
    expect(target.querySelector('[data-dil="card"]')).toBeNull();
    expect(session.size).toBe(0);
    expect(target.textContent).toContain('Обычный текст без карточки.');

    block.text = FORM;
    flushSync();
    // Источник вернулся дословно, но несохранённая правка уже не воскресает.
    expect(target.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
  });

  it('revokes_edits_and_disables_controls_on_final_to_streaming_to_final', () => {
    const session = new DilSession('chat-1');
    const block = makeBlock(FORM);
    const target = render(session, block);
    typeInto(target.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]')!, 'черновик формы');

    block.state = 'streaming';
    flushSync();
    const area = target.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]');
    // Поток: карточка ещё видна по снимку, но редактирование уже закрыто.
    if (area) expect(area.disabled).toBe(true);

    block.state = 'final';
    flushSync();
    const again = target.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]')!;
    expect(again.disabled).toBe(false);
    expect(again.value).toBe('');
  });

  it('keeps_edits_across_unmount_and_remount_in_the_same_final_source', () => {
    const session = new DilSession('chat-1');
    const block = makeBlock(FORM);
    const target = render(session, block);
    typeInto(target.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]')!, 'после прокрутки');
    if (instance) void unmount(instance);
    instance = undefined;
    target.remove();

    const again = render(session, block);
    expect(again.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('после прокрутки');
  });
});
describe('cards disappearing from a block', () => {
  const TWO = [
    '{@body const [one, setOne] = DIL.useState("", { key: "one" })}',
    '<box><title>Первая</title><textarea value={one} onChange={setOne} placeholder="Первая" rows={1} /></box>',
    '',
    '{@body const [two, setTwo] = DIL.useState("", { key: "two" })}',
    '<box><title>Вторая</title><textarea value={two} onChange={setTwo} placeholder="Вторая" rows={1} /></box>'
  ].join('\n');
  const SECOND_ONLY = [
    '{@body const [two, setTwo] = DIL.useState("", { key: "two" })}',
    '<box><title>Вторая</title><textarea value={two} onChange={setTwo} placeholder="Вторая" rows={1} /></box>'
  ].join('\n');

  it('does_not_resurrect_edits_after_a_card_disappears_and_the_source_returns', () => {
    const session = new DilSession('chat-1');
    const block = makeBlock(TWO);
    const target = render(session, block);
    const areas = () => [...target.querySelectorAll<HTMLTextAreaElement>('textarea[data-dil="textarea"]')];
    expect(areas()).toHaveLength(2);
    typeInto(areas()[0]!, 'первая правка');
    typeInto(areas()[1]!, 'вторая правка');

    block.text = SECOND_ONLY;
    flushSync();
    expect(areas()).toHaveLength(1);
    // Карточка переехала на новую позицию: старая запись не переносится.
    expect(areas()[0]!.value).toBe('');

    block.text = TWO;
    flushSync();
    expect(areas()).toHaveLength(2);
    expect(areas()[0]!.value).toBe('');
    expect(areas()[1]!.value).toBe('');
  });
});
