<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { announce } from '#lib/a11y/announce.js';
  import { fmt } from '#lib/format/ru.js';
  import type { ConnectionPhase } from '#lib/sync/connection.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import { dropIn, dropOut } from '#lib/ui/arrive.js';
  import InkIcon from '#lib/ui/InkIcon.svelte';
  import { swapOn } from '#lib/ui/swap.js';
  import { ConnectionToast, type LinkToast } from './connectionToast.svelte.js';

  let {
    phase,
    since,
    now,
    lastAt = 0
  }: {
    phase: ConnectionPhase;
    since: number;
    now: number;
    /** Время последнего кадра хаба: без связи тост говорит, на какое время данные. */
    lastAt?: number;
  } = $props();

  /** Столько пути вверх отличает смах от дрогнувшего пальца. */
  const SWIPE_PX = 16;

  const model = new ConnectionToast({
    schedule: (run, ms) => {
      const timer = setTimeout(run, ms);
      return () => clearTimeout(timer);
    }
  });
  onDestroy(() => model.dispose());
  const today = $derived(ticker.day);

  $effect(() => {
    const status = [phase, since, now] as const;
    untrack(() => model.update(...status));
  });

  $effect(() => {
    if (model.toast) announce(model.toast.text);
  });

  // Уходящий тост дорисовывает последнее состояние, пока уезжает.
  let last: LinkToast | null = null;
  const shown = $derived.by(() => {
    if (model.toast) last = model.toast;
    return model.toast ?? last;
  });

  let pressedAt: number | null = null;
  function press(event: PointerEvent): void {
    pressedAt = event.clientY;
    // Смах уводит палец выше самого тоста: без захвата движение до него не дойдёт.
    (event.currentTarget as HTMLElement).setPointerCapture?.(event.pointerId);
  }
  function move(event: PointerEvent): void {
    if (pressedAt === null || pressedAt - event.clientY < SWIPE_PX) return;
    pressedAt = null;
    model.dismiss();
  }
  function release(): void {
    pressedAt = null;
  }
</script>

<!-- Внешний слой фиксирован у верхнего края и не участвует в раскладке; переход пишет transform самому тосту. -->
<div class="layer">
  {#if model.toast && shown}
    <button
      type="button"
      class="toast"
      data-toast="link"
      data-tone={shown.tone}
      in:dropIn
      out:dropOut
      onclick={() => model.dismiss()}
      onpointerdown={press}
      onpointermove={move}
      onpointerup={release}
      onpointercancel={release}
    >
      <!-- Пока связи нет, это дышащий набросок; вернулась, и значок прописывается один раз в тоне успеха. -->
      <span class="link"><InkIcon name={shown.tone === 'success' ? 'wifi' : 'wifiOff'} size="normal" state={shown.tone === 'success' ? 'ink' : 'sketch'} /></span>
      <span class="text"><span class="words" use:swapOn={{ text: shown.text, key: shown.kind }}></span>{#if shown.kind === 'down' && lastAt > 0}<span class="stamp">· данные на {fmt.messageTime(lastAt, today)}</span>{/if}</span>
      <span class="sr-only">Закрыть уведомление</span>
    </button>
  {/if}
</div>

<style>
  /* Выше шапок, панелей и всплывающих списков. Модальные диалоги и листы живут в верхнем слое браузера
     и остаются над тостом. Касания мимо карточки проходят к экрану под слоем. */
  .layer { position: fixed; z-index: 1100; inset: var(--s0) var(--s0) auto; display: flex; justify-content: center; padding-block-start: calc(env(safe-area-inset-top) + var(--s4)); padding-inline: max(var(--gutter), env(safe-area-inset-left)) max(var(--gutter), env(safe-area-inset-right)); pointer-events: none; }
  /* Жест вверх принадлежит тосту, а не прокрутке страницы. */
  .toast { display: flex; align-items: center; gap: var(--s4); width: 100%; max-width: var(--toast-max); min-height: var(--target); padding: var(--s4) var(--s6); border: var(--hairline) solid var(--control-line); border-radius: var(--radius-card); background: var(--raised); box-shadow: var(--shadow); color: var(--text); font-size: var(--fs-meta); text-align: start; pointer-events: auto; touch-action: none; user-select: none; }
  /* Тон держится и под указателем: общий фон кнопки при наведении его не перекрывает. */
  .toast:hover, .toast:active { background: var(--raised); }
  .toast[data-tone='warning'] { background: var(--warning-soft); }
  .link { flex: none; display: inline-flex; --ink-live: var(--warning); --ink-rest: var(--warning); }
  [data-tone='success'] .link { --ink-live: var(--success); --ink-rest: var(--success); }
  .text { flex: 1; min-width: 0; overflow-wrap: anywhere; }
  .words { display: inline-block; max-width: 100%; vertical-align: top; }
  .stamp { margin-inline-start: var(--s2); }
</style>
