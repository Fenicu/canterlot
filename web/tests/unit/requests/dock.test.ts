import { createRawSnippet, flushSync, mount, unmount } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import RequestDock from '#lib/requests/RequestDock.svelte';

let instance: ReturnType<typeof mount> | undefined;
afterEach(async () => {
  if (instance) await unmount(instance);
  instance = undefined;
  document.body.textContent = '';
  vi.unstubAllGlobals();
});

function show(kind: 'permission' | 'question') {
  let resize: (() => void) | undefined;
  vi.stubGlobal('ResizeObserver', class {
    constructor(callback: () => void) { resize = callback; }
    observe() {}
    disconnect() {}
  });
  const children = createRawSnippet(() => ({
    render: () => `<div class="card-root"><div class="${kind}-card">
      <div class="card-head">Запрос</div>
      <p class="description">Описание</p>
      ${kind === 'permission' ? '<pre class="command-block">команда</pre>' : '<input>'}
      <div class="actions"><button type="button">Решение</button></div>
    </div></div>`
  }));
  const target = document.createElement('main');
  document.body.appendChild(target);
  const draft = document.createElement('textarea');
  target.appendChild(draft);
  instance = mount(RequestDock, {
    target,
    props: { children, group: 'first', question: kind === 'question' }
  });
  flushSync();
  const card = target.querySelector<HTMLElement>('.card-root')!;
  const actions = card.querySelector<HTMLElement>('.actions')!;
  const decide = vi.fn();
  actions.querySelector('button')!.onclick = decide;
  Object.defineProperty(actions, 'offsetHeight', { value: 54 });
  Object.defineProperty(card, 'scrollHeight', { value: 560 });
  const size = (height: number) => {
    Object.defineProperty(card, 'clientHeight', { value: height, configurable: true });
    resize?.();
    flushSync();
  };
  const toggle = () => target.querySelector<HTMLButtonElement>('[aria-expanded]')!;
  return { target, card, draft, decide, size, toggle };
}

describe('request dock', () => {
  it('replaces blind actions with an explicit review without disturbing the focused draft', () => {
    const { card, draft, decide, size, toggle } = show('permission');
    draft.value = 'черновик';
    draft.focus();
    size(240);
    expect(card.closest('[hidden]')).toBeNull();
    size(49);
    expect(card.closest('[hidden]')).not.toBeNull();
    expect(document.activeElement).toBe(draft);
    expect(toggle().textContent).toContain('Проверить запрос');
    toggle().click();
    flushSync();
    expect(card.closest('[hidden]')).toBeNull();
    expect(toggle().getAttribute('aria-expanded')).toBe('true');
    expect(draft.value).toBe('черновик');
    expect(decide).not.toHaveBeenCalled();
    card.querySelector('button')!.click();
    expect(decide).toHaveBeenCalledTimes(1);
  });

  it('makes room for the focused answer instead of hiding it on keyboard resize', () => {
    const { card, draft, decide, size, toggle } = show('question');
    const input = card.querySelector('input')!;
    input.focus();
    input.value = 'свой ответ';
    size(49);
    expect(document.activeElement).toBe(input);
    expect(input.closest('[hidden]')).toBeNull();
    expect(input.closest('[data-review]')).not.toBeNull();
    toggle().click();
    flushSync();
    expect(card.closest('[hidden]')).not.toBeNull();
    expect(draft.isConnected).toBe(true);
    expect(decide).not.toHaveBeenCalled();
  });

  it('retains the same answer control and keyboard focus while reading history', () => {
    const { target, decide, size, toggle } = show('question');
    size(468);
    const input = target.querySelector('input')!;
    input.value = 'ответ';
    toggle().focus();
    toggle().click();
    flushSync();
    expect(input.closest('[hidden]')).not.toBeNull();
    expect(document.activeElement).toBe(toggle());
    expect(toggle().textContent).toContain('Вернуться к ответу');
    toggle().click();
    flushSync();
    expect(target.querySelector('input')).toBe(input);
    expect(input.closest('[hidden]')).toBeNull();
    expect(input.value).toBe('ответ');
    expect(document.activeElement).toBe(toggle());
    expect(decide).not.toHaveBeenCalled();
  });
});
