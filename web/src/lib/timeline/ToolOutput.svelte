<script lang="ts">
  import { flushSync, getContext } from 'svelte';
  import { OUTPUT_SCROLL, type OutputScroll } from '#lib/timeline/virtual.js';
  import { fmt } from '#lib/format/ru.js';
  import { stripAnsi } from '#lib/render/ansi.js';
  import type { BlockModel, BlockPage } from '#lib/stores/blocks.js';
  import { cleanToolOutput, prettyToolOutput, takeToolPage } from '#lib/timeline/present.js';

  let {
    block,
    caption = '',
    running = false,
    load
  }: {
    block: BlockModel;
    caption?: string;
    running?: boolean;
    load: (blockId: string, offset: number) => Promise<BlockPage>;
  } = $props();
  const scroll = getContext<OutputScroll | undefined>(OUTPUT_SCROLL);
  let out: HTMLDivElement;
  let marker = $state<HTMLSpanElement>();
  let start = $state<HTMLButtonElement>();
  let end = $state<HTMLButtonElement>();
  let full = $state('');
  let partial = $state(false);
  let split = $state(0);
  let failed = $state(false);
  let capped = $state(false);
  let offset = $state(0);
  let busy = $state(false);
  const TAIL_LINES = 20;
  const clean = $derived(prettyToolOutput(cleanToolOutput(stripAnsi(block.text))));
  const shownLines = $derived(clean.split('\n'));
  const tail = $derived(shownLines.slice(-TAIL_LINES).join('\n'));
  const lines = $derived(block.lineCount ?? 0);
  const more = $derived(!capped && (partial || (!full && (block.truncated || shownLines.length > TAIL_LINES))));
  const formatted = $derived(prettyToolOutput(cleanToolOutput(full)));
  const complete = $derived(Boolean(full) && !partial);

  function navigate(target: HTMLButtonElement | undefined): void {
    if (!scroll?.host || !target) return;
    const host = scroll.host;
    const view = host.getBoundingClientRect();
    const button = target.getBoundingClientRect();
    const inset = Number.parseFloat(getComputedStyle(host).paddingTop) || 0;
    const top = target === end ? inset : (view.height - button.height) / 2;
    scroll.moveBy(out, button.top - view.top - top);
    target.focus({ preventScroll: true });
  }

  async function loadMore(event: MouseEvent & { currentTarget: HTMLButtonElement }): Promise<void> {
    if (busy || capped) return;
    const trigger = event.currentTarget;
    const source = block;
    busy = true;
    let page: BlockPage;
    try {
      page = await load(source.id, offset);
    } catch {
      failed = true;
      return;
    } finally {
      busy = false;
    }
    if (source !== block || !marker || !trigger.isConnected || trigger.closest('[inert]')) return;
    const next = takeToolPage(full, page.content);
    // Место чтения важно в момент прихода страницы: за время запроса можно уйти от кнопки.
    const view = scroll?.host?.getBoundingClientRect();
    const old = marker.getBoundingClientRect();
    const below = view && old.bottom <= view.top;
    const button = trigger.getBoundingClientRect();
    const visible = view && button.bottom > view.top && button.top < view.bottom;
    const reading = view && (old.top <= view.top || visible);
    const bottom = out.getBoundingClientRect().bottom;
    const focused = document.activeElement === trigger;
    flushSync(() => {
      failed = false;
      full = next.text;
      capped = next.capped;
      offset = page.next_offset ?? page.total_bytes;
      partial = offset < page.total_bytes || capped;
      // Если пришло продолжение, старый хвост уже не в самом конце вывода.
      split = complete ? formatted.lastIndexOf(tail) : 0;
    });
    if (!marker || !out?.isConnected) return;
    if (below) scroll?.moveBy(out, out.getBoundingClientRect().bottom - bottom);
    else if (reading) {
      const current = marker.getBoundingClientRect();
      scroll?.moveBy(out, split < 0 ? current.bottom - old.bottom : current.top - old.top);
    }
    if (focused && visible && !trigger.isConnected) start?.focus({ preventScroll: true });
  }

  function save(): void {
    const blob = new Blob([full], { type: 'text/plain' });
    const url = URL.createObjectURL(blob);
    const link = document.createElement('a');
    link.href = url;
    link.download = 'tool-output.txt';
    link.click();
    URL.revokeObjectURL(url);
  }
</script>

<div class="out" bind:this={out}>
  {#if caption}<p class="caption">{caption}</p>{/if}
  {#if clean.trim() || full}
    {#if full && scroll}
      <button type="button" bind:this={end} onclick={() => navigate(start)}>К концу вывода</button>
    {/if}
    {#if partial}
      <pre>{formatted}</pre>
      <p class="caption">Последние строки</p>
    {/if}
    <pre>{complete && split > 0 ? formatted.slice(0, split) : ''}<span bind:this={marker}>{complete ? formatted.slice(Math.max(0, split)) : tail}</span></pre>
    {#if more}
      <button type="button" onclick={loadMore} aria-busy={busy}>
        {#if partial}Показать ещё{:else}Показать полностью{#if lines > 0}{` · ${lines} ${fmt.plural(lines, ['строка', 'строки', 'строк'])}`}{/if}{/if}
      </button>
    {/if}
    {#if full && scroll}
      <button type="button" bind:this={start} onclick={() => navigate(end)}>К началу вывода</button>
    {/if}
    {#if failed}<p class="caption" role="status">Не удалось загрузить вывод. Повторите попытку.</p>{/if}
    {#if capped}<button type="button" onclick={save}>Сохранить файлом</button>{/if}
  {:else}
    <p class="none">{running ? 'Вывод ещё не пришёл' : 'Вывода нет'}</p>
  {/if}
</div>

<style>
  .out { display: flex; flex-direction: column; align-items: flex-start; min-width: 0; padding: var(--s4) var(--s6) var(--s2); border-radius: var(--radius-card); background: var(--code); }
  pre { width: 100%; margin: 0; max-width: 100%; white-space: pre-wrap; overflow-wrap: anywhere; font-family: var(--font-mono); }
  .caption { margin: var(--s0) var(--s0) var(--s2); color: var(--secondary); font-size: var(--fs-sm); }
  .none { margin: var(--s0); padding-bottom: var(--s2); color: var(--secondary); font-size: var(--fs-sm); }
  button { min-height: var(--target); padding: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-sm); text-align: left; }
</style>
