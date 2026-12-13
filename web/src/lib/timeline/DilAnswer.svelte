<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { edgeFade } from '#lib/render/edgeFade.js';
  import { highlightWithin } from '#lib/render/highlight.js';
  import { mermaidWithin } from '#lib/render/mermaidBlock.js';
  import Html from '#lib/render/Html.svelte';
  import { tryDilDocument, type DilDocument } from '#lib/render/dil/index.js';
  import DilCardView from '#lib/render/dil/DilCardView.svelte';
  import { theme } from '#lib/theme.js';
  import { isMainAgent } from '#lib/timeline/present.js';
  import type { BlockModel } from '#lib/stores/blocks.js';
  import TextBlock from '#lib/timeline/TextBlock.svelte';

  let {
    block,
    contextOk = false
  }: {
    block: BlockModel;
    /** Контекст ставит Timeline: только основная лента нормального чата, без ветки, подачи и боковой копии. */
    contextOk?: boolean;
  } = $props();

  /** Разбор потока не чаще этого интервала: дельты объединяются, а не разбираются по одной. */
  const STREAM_PARSE_MS = 200;

  /**
   * Допуск к карточкам определяется происхождением и контекстом, а не разметкой:
   * явный признак основного текста, видимый верхний текст главного агента без
   * промежуточного состояния, пропуска, отсечения и отката.
   */
  function eligibleNow(): boolean {
    return (
      contextOk &&
      block.mainAssistantText === true &&
      block.kind === 'text' &&
      block.parentId === null &&
      isMainAgent(block.agent) &&
      !block.provisional &&
      !block.truncated &&
      !block.sawGap &&
      block.rewoundBy === null &&
      block.state !== 'stale' &&
      block.state !== 'incomplete'
    );
  }

  const eligible = $derived(eligibleNow());
  const themeKey = $derived(`${theme.effective}:${theme.palette}`);

  // Первый разбор — синхронно при появлении: уже готовый ответ не мигает обычным Markdown.
  let doc = $state<DilDocument | null>(
    untrack(() => (eligibleNow() ? tryDilDocument(block.text, block.state === 'final') : null))
  );
  let lastParseAt = Date.now();
  let timer: ReturnType<typeof setTimeout> | null = null;
  let destroyed = false;

  function cancelTimer(): void {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  $effect(() => {
    const ok = eligibleNow();
    const text = block.text;
    const state = block.state;
    void block.rev;
    if (!ok) {
      cancelTimer();
      doc = null;
      return;
    }
    if (state === 'final') {
      // Канонический снимок разбирается сразу — даже той же длины, что промежуточный.
      cancelTimer();
      doc = tryDilDocument(text, true);
      lastParseAt = Date.now();
      return;
    }
    if (timer !== null) return;
    const delay = Math.max(0, STREAM_PARSE_MS - (Date.now() - lastParseAt));
    timer = setTimeout(() => {
      timer = null;
      if (destroyed) return;
      untrack(() => {
        // Отложенный разбор сверяется с текущим снимком: устаревший не публикуется.
        if (!eligibleNow() || block.state !== 'streaming') return;
        doc = tryDilDocument(block.text, false);
        lastParseAt = Date.now();
      });
    }, delay);
  });

  onDestroy(() => {
    destroyed = true;
    cancelTimer();
  });

  const openSources = new SvelteSet<number>();
  function toggleSource(start: number): void {
    if (openSources.has(start)) openSources.delete(start);
    else openSources.add(start);
  }

  /** Подсветка — только в завершённых Markdown-островах, как у обычного TextBlock. */
  function highlightFinal(node: HTMLElement, text: string | null) {
    let stop: () => void = () => undefined;
    const apply = (value: string | null) => {
      stop();
      stop = value === null ? () => undefined : highlightWithin(node);
    };
    apply(text);
    return { update: apply, destroy: () => stop() };
  }
</script>

{#if !eligible || !doc}
  <TextBlock {block} />
{:else}
  <div
    class="text prose dil-answer"
    data-block={block.id}
    data-dil-document={doc.final ? 'final' : 'streaming'}
    use:highlightFinal={doc.final ? doc.source : null}
    use:mermaidWithin={{ streaming: !doc.final, themeKey }}
    use:edgeFade
  >
    {#each doc.parts as part (part.start)}
      {#if part.kind === 'markdown'}
        <Html html={part.html} copy source={doc.source.slice(part.start, part.end)} final={doc.final} />
      {:else if part.kind === 'card'}
        <div class="dil-part">
          <DilCardView card={part.card} />
          <button
            type="button"
            class="dil-source-toggle"
            aria-expanded={openSources.has(part.start)}
            onclick={() => toggleSource(part.start)}
          >Исходник</button>
          {#if openSources.has(part.start)}
            <pre class="dil-source" data-dil="source"><code>{doc.source.slice(part.start, part.end)}</code></pre>
          {/if}
        </div>
      {:else if part.kind === 'literal'}
        <pre class="dil-literal" data-dil="literal"><code>{doc.source.slice(part.start, part.end)}</code></pre>
      {:else}
        <div class="dil-pending" data-dil="pending">
          <span class="dil-pending-mark" aria-hidden="true"></span>
          Карточка собирается…
        </div>
      {/if}
    {/each}
    {#if !doc.final}<span class="caret" aria-hidden="true"></span>{/if}
  </div>
{/if}

<style>
  .dil-answer { min-width: 0; }
  /* Растяжение по умолчанию: карточка-figure уже решает свою ширину, а от flex-start она сжималась в минимальную. */
  .dil-part { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; max-width: 100%; }
  /* Цель касания и фокус с клавиатуры у «Исходника» не меньше обычного поля ввода. */
  .dil-source-toggle {
    align-self: flex-start;
    min-height: var(--target);
    padding-inline: var(--s6);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--secondary);
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
  }
  .dil-source-toggle:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
  .dil-source, .dil-literal {
    width: 100%;
    box-sizing: border-box;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .dil-pending {
    display: flex;
    align-items: center;
    gap: var(--s3);
    min-height: var(--target);
    padding: var(--s3) var(--s6);
    border: var(--hairline) dashed var(--line);
    border-radius: var(--radius-sm);
    color: var(--muted);
    font-size: var(--fs-sm);
  }
  .dil-pending-mark {
    flex: none;
    width: var(--s3);
    height: var(--s3);
    border-radius: var(--radius-round);
    background: var(--muted);
  }
</style>
