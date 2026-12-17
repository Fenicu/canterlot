<script lang="ts">
  import { onMount, onDestroy, tick, untrack, type Snippet } from 'svelte';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import IconButton from './IconButton.svelte';
  import { leave } from './exit';
  import { dropLayer, isTopLayer, pushLayer } from './layers';
  // `marker` — приглушённая пометка в строке заголовка: заголовок тогда держится одной строкой и режется многоточием.
  // `feed` — лист с лентой чата: фон ленты, тело без своей прокрутки и отступов, прокручивает сама лента.
  let { open, title, subtitle, marker, feed = false, routeKey, onclose, onrevive, actions, footer, children }: { open: boolean; title: string; subtitle?: string; marker?: string; feed?: boolean; routeKey?: string; onclose: (released: Promise<void>) => void; onrevive?: () => void; actions?: Snippet; footer?: Snippet; children: Snippet } = $props();
  const id = $props.id();
  let dialog: HTMLDialogElement;
  let heading: HTMLHeadingElement | undefined;
  let mounted = $state(false);
  let opener: HTMLElement | null = null;
  let layer: object | null = null;
  let entry = $state(false);
  function restore() {
    dropLayer(layer);
    layer = null;
    opener?.focus({ preventScroll: true });
  }
  /**
   * Снять свою запись истории. «Назад» отрабатывает отдельной задачей, и до неё переход или новый лист хозяина
   * попал бы под этот шаг: обещание выполняется, когда страница уже стоит на прежней записи.
   */
  function release(): Promise<void> {
    const key = routeKey;
    const own = entry && key !== undefined && page.state.sheet === key;
    entry = false;
    if (!own) return Promise.resolve();
    history.back();
    return new Promise((resolve) => {
      const stop = $effect.root(() => {
        $effect(() => {
          if (page.state.sheet === key) return;
          resolve();
          queueMicrotask(() => stop());
        });
      });
    });
  }
  /** Закрытый лист ещё доигрывает уход: скрыт для чтения с экрана и ничего не принимает. */
  function retire() {
    dialog.setAttribute('aria-hidden', 'true');
  }
  // Хозяин убрал лист из документа: закрыть сразу, а узел остаётся на время ухода (см. `ui/exit.ts`).
  // Запись истории снимается и здесь: иначе после каждого такого листа «Назад» один раз ничего не делает.
  function leaving(): boolean {
    const wasOpen = dialog.open;
    if (wasOpen) {
      dialog.close();
      restore();
      void release();
    }
    return wasOpen;
  }
  function close() {
    if (!dialog.open) return;
    dialog.close();
    retire();
    restore();
    onclose(release());
  }
  function keydown(event: KeyboardEvent) {
    if (event.key !== 'Tab' || event.defaultPrevented || !isTopLayer(layer)) return;

    const items = [
      ...dialog.querySelectorAll<HTMLElement>('button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex="0"]')
    ].filter((node) => node.closest('dialog') === dialog && node.tabIndex >= 0 && node.getClientRects().length > 0);

    const first = items[0];
    const last = items.at(-1);

    if (event.shiftKey && (document.activeElement === first || document.activeElement === heading)) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first?.focus();
    }
  }
  // Нажатие должно и начаться за листом: выделение текста, отпущенное над фоном, лист не закрывает.
  let pressedBackdrop = false;
  function overBackdrop(event: MouseEvent): boolean {
    if (event.target !== dialog) return false;
    const box = dialog.getBoundingClientRect();
    return event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom;
  }
  function backdropClick(event: MouseEvent) {
    if (pressedBackdrop && overBackdrop(event)) close();
    pressedBackdrop = false;
  }
  onMount(() => { mounted = true; });
  onDestroy(() => { if (dialog?.open) restore(); });
  function show() {
    opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;

    if (routeKey && page.state.sheet !== routeKey) {
      // eslint-disable-next-line svelte/no-navigation-without-resolve
      void goto('', { shallow: true, state: { ...page.state, sheet: routeKey } }).then(() => {
        entry = true;
      });
    }

    dialog.removeAttribute('aria-hidden');
    dialog.showModal();
    // Сам showModal ставит фокус на «Закрыть», и без указателя на нём загорается кольцо.
    // Заголовок принимает фокус тихо, а Tab ведёт дальше по листу. Лист, открытый ради ввода,
    // помечает своё поле `data-sheet-focus`.
    layer = pushLayer();
    const focusTarget =
      dialog.querySelector<HTMLElement>('[data-sheet-focus]') ?? heading ?? dialog.querySelector<HTMLElement>('button');
    focusTarget?.focus({ preventScroll: true });
    // В Firefox закрытие меню или пометка оболочки inert успевают вернуть фокус в документ: дожимаем его в лист.
    queueMicrotask(() => {
      if (open && dialog.open && !dialog.contains(document.activeElement)) focusTarget?.focus({ preventScroll: true });
    });
  }
  // Хозяин вернул лист, пока тот уходил: Svelte оживил тот же экземпляр со всем его состоянием, а `open` мог не
  // меняться, и эффект ниже молчит. `onrevive` даёт обёртке сбросить своё «закрыто» (см. `ConfirmDialog`).
  // Хозяин мог тут же заменить экземпляр новым (`{#key}`): тогда этот снова ушёл и открывать его не нужно.
  async function revive() {
    onrevive?.();
    await tick();
    if (open && !dialog.open && !dialog.hasAttribute('data-leaving')) show();
  }
  $effect(() => {
    if (!mounted) return;
    if (open && !dialog.open) show();
    else if (!open && dialog.open) close();
  });
  // Шаг назад снял запись листа: лист закрывается. Запись слоя, открытого поверх, тоже меняет состояние страницы,
  // но это шаг вперёд: накрытый лист остаётся под ним, как лист без своего ключа.
  $effect(() => { if (mounted && entry && routeKey && page.state.sheet !== routeKey && untrack(() => isTopLayer(layer))) close(); });
</script>
<dialog bind:this={dialog} class:feed-sheet={feed} aria-labelledby={id} out:leave|global={{ before: leaving, revive }} onkeydown={keydown} onpointerdown={(event) => { pressedBackdrop = overBackdrop(event); }} onclick={backdropClick} oncancel={(event) => { event.preventDefault(); close(); }}>
  <div class="handle" aria-hidden="true"></div>
  <header><div class="titles"><h2 id={id} bind:this={heading} tabindex="-1" class:line={marker}>{#if marker}<span class="name">{title}</span> <span class="marker">· {marker}</span>{:else}{title}{/if}</h2>{#if subtitle}<p>{subtitle}</p>{/if}</div><div class="sheet-actions">{#if actions}{@render actions()}{/if}<IconButton icon="close" label="Закрыть" onclick={close} /></div></header>
  <div class="body">{@render children()}</div>
  {#if footer}<footer class="sheet-footer">{@render footer()}</footer>{/if}
</dialog>
<style>
  dialog { position: fixed; inset: auto 0 0; width: min(100%, var(--reading-max)); max-width: 100%; max-height: var(--sheet-max); margin: auto auto 0; padding: var(--s4) var(--s8) var(--s0); border: 0; border-radius: var(--radius-sheet) var(--radius-sheet) 0 0; background: var(--surface); color: var(--text); overflow: hidden; }
  /* Раскладка столбцом не привязана к `[open]`: уходящий лист уже закрыт, но ещё виден и стоит так же. */
  dialog { flex-direction: column; }
  dialog[open] { display: flex; }
  dialog:modal { overscroll-behavior: contain; }
  dialog:modal::backdrop { overflow: hidden; overscroll-behavior: contain; }
  dialog::backdrop { background: var(--scrim-soft); }
  dialog { --sheet-from: translateY(100%); --sheet-opacity: 1; }
  dialog[open] {
    pointer-events: auto;
    opacity: 1;
    transform: none;
    transition: transform var(--duration-sheet) var(--ease-sheet), opacity var(--duration-expand) var(--ease-label);
  }
  dialog[open]::backdrop { opacity: 1; transition: opacity var(--duration-expand) var(--ease-label); }
  .handle { width: var(--handle-width); height: var(--handle-height); border-radius: var(--radius-pill); background: var(--control-line); margin: var(--s4) auto; }
  header { flex: none; display: flex; align-items: center; justify-content: space-between; gap: var(--s4); }
  .sheet-actions { flex: none; display: flex; align-items: center; gap: var(--s4); }
  .titles { min-width: 0; }
  h2:not(.line) { text-wrap: balance; }
  h2:focus { outline: none; }
  p { margin: var(--s1) var(--s0) var(--s0); color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  /* Запас по бокам вмещает кольцо фокуса полей во всю ширину: прокрутка обрезала бы его. */
  /* Тело листа прокручивается только вниз: иначе `overflow-y: auto` делает его ещё и
     горизонтальным скроллером, и на телефоне палец достаётся ему вместо широкой таблицы внутри. */
  .body { --ring-room: calc(var(--focus-width) + var(--s1)); flex: 1 1 auto; min-height: 0; padding-block: var(--s6) calc(var(--s8) + env(safe-area-inset-bottom)); padding-inline: var(--ring-room); margin-inline: calc(-1 * var(--ring-room)); overflow-x: hidden; overflow-y: auto; overscroll-behavior: contain; mask-image: linear-gradient(to bottom, var(--transparent), var(--text) var(--s6)); }
  :global([data-layout='desktop']) dialog { inset: 0; height: fit-content; margin: auto; padding: var(--s6) var(--s10) var(--s0); border-radius: var(--radius-sheet); }
  :global([data-layout='desktop']) .handle { display: none; }
  .body:has(> :global([data-sheet-flush])) { padding-bottom: var(--s0); }
  /* Нижние действия листа остаются на виду, пока подробности прокручиваются выше. */
  .sheet-footer { flex: none; display: flex; flex-direction: column; gap: var(--s4); padding-block: var(--s6) calc(var(--s6) + env(safe-area-inset-bottom)); border-top: var(--hairline) solid var(--line); background: var(--surface); }
  .sheet-footer :global(.reason) { margin-block: var(--s0); }
  :global([data-layout='desktop']) .body { padding-bottom: var(--s10); }
  :global([data-layout='desktop']) dialog { --sheet-from: translateY(var(--shift-enter)) scale(.965); --sheet-opacity: 0; }
  h2.line { display: flex; align-items: baseline; gap: var(--s1); min-width: 0; white-space: nowrap; }
  .name { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .marker { flex: none; color: var(--muted); font-size: var(--fs-meta); font-weight: var(--weight-normal); }
  .feed-sheet { padding-inline: var(--s0); background: var(--chat-bg); }
  /* Боковой чат на столе занимает правую часть окна, но остаётся тем же модальным листом. */
  :global([data-layout='desktop']) dialog.feed-sheet {
    inset: var(--s0) var(--s0) var(--s0) auto;
    width: min(100%, var(--feed-max));
    height: 100%;
    max-height: 100%;
    margin: var(--s0);
    border-radius: var(--s0);
    border-left: var(--s1) solid var(--line);
  }
  .feed-sheet header { min-height: var(--target); padding-inline: var(--s8) var(--s4); }
  .feed-sheet .body { display: flex; flex-direction: column; padding: var(--s0); margin: var(--s0); overflow: hidden; mask-image: none; }
  /*
   * Уход листа: тем же путём, каким пришёл, но быстрее. Лист закрывается сразу (фокус, история и страница
   * под ним свободны с первого кадра), а `display` и `overlay` меняются дискретно в конце перехода,
   * поэтому закрытый лист остаётся в верхнем слое, пока доезжает. При повторном открытии тот же
   * переход разворачивается с текущей позиции. Отдельной анимации, которая перебила бы его, нет.
   * Где `overlay` не поддержан (Firefox), закрытый лист выходит из верхнего слоя сразу и рисовать его
   * уход нельзя: без этого блока он закрывается мгновенно, как раньше. Без движения токен 0 мс.
   */
  @supports (overlay: auto) {
    dialog:not([open]) { pointer-events: none; opacity: var(--sheet-opacity); transform: var(--sheet-from); transition: transform var(--duration-fast) var(--ease-exit), opacity var(--duration-fast) var(--ease-exit), overlay var(--duration-fast) allow-discrete, display var(--duration-fast) allow-discrete; }
    dialog:not([open])::backdrop { pointer-events: none; opacity: 0; transition: opacity var(--duration-fast) var(--ease-exit), overlay var(--duration-fast) allow-discrete, display var(--duration-fast) allow-discrete; }
  }
  @starting-style {
    dialog[open] { opacity: var(--sheet-opacity); transform: var(--sheet-from); }
    dialog[open]::backdrop { opacity: 0; }
  }
</style>
