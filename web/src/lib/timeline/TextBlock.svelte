<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { edgeFade } from '#lib/render/edgeFade.js';
  import { highlightWithin } from '#lib/render/highlight.js';
  import { mermaidWithin } from '#lib/render/mermaidBlock.js';
  import Html from '#lib/render/Html.svelte';
  import { sharedMarkdown } from '#lib/render/markdown.js';
  import { caretInTail, markRevealWords, TextReveal } from '#lib/render/reveal.js';
  import { StreamingMarkdown } from '#lib/render/streamingMarkdown.js';
  import { durationMs, motionScale, prefersReducedMotion } from '#lib/motion.js';
  import { theme } from '#lib/theme.js';
  import { liveArrival } from '#lib/timeline/arrival.js';
  import { onMotionStop } from '#lib/ui/motion-stop.js';
  import type { BlockModel } from '#lib/stores/blocks.js';

  let {
    block,
    text
  }: {
    block: Pick<BlockModel, 'id' | 'text' | 'state'> & {
      rev?: number;
      checksum?: string | null;
    };
    /** Готовый к показу текст без служебной строки подсказки; по умолчанию — весь текст блока. */
    text?: string;
  } = $props();
  const engine = new StreamingMarkdown(sharedMarkdown);
  const reveal = new TextReveal();
  const arrival = liveArrival();

  const shownText = $derived(text ?? block.text);
  const streaming = $derived(block.state === 'streaming' || block.state === 'stale');
  const themeKey = $derived(`${theme.effective}:${theme.palette}`);
  const finalKey = $derived(
    streaming
      ? undefined
      : `${block.id}:${block.checksum ?? block.rev ?? 0}:${shownText.length}`
  );
  // История и открытый посреди потока блок показывают уже принятое сразу; первое живое
  // появление проявляется с первого слова, даже если весь текст пришёл одной пачкой.
  const initialFresh = untrack(() => arrival?.claimText(block.id) ?? false);
  const initial = untrack(() => ({
    text: shownText,
    live: block.state === 'streaming' || block.state === 'stale'
  }));
  const initialInstant = untrack(() =>
    !initialFresh ||
    (typeof document !== 'undefined' && document.hidden) ||
    prefersReducedMotion() ||
    motionScale() === 0
  );
  reveal.update(initial.text, {
    final: !initial.live,
    now: wallNow(),
    instant: initialInstant,
    scale: initialInstant ? 0 : motionScale(),
    finishMs: durationMs('--duration-text-reveal')
  });

  /** Кадр проявления: его смена перерисовывает показанный префикс. */
  let clock = $state(0);
  function bumpClock(): void {
    clock = untrack(() => clock) + 1;
  }
  let frame = 0;
  let animate = $state(untrack(() => !initialInstant));
  let hidden = $state(typeof document !== "undefined" && document.hidden);
  // У первого живого появления первое слово ещё не показано: его нужно завернуть в проявление.
  let shownBefore = untrack(() => (initialFresh && !initialInstant ? '' : reveal.text));
  let root: HTMLDivElement | undefined = $state();

  const shown = $derived.by(() => {
    void clock;
    const final = block.state !== 'streaming' && block.state !== 'stale';
    const next = reveal.text;
    // Хвост растёт только вперёд; замена снимка не должна переигрываться.
    const delta = next.startsWith(shownBefore) ? next.slice(shownBefore.length) : '';
    const newWords = countWords(delta);
    shownBefore = next;
    return { text: next, newWords, settled: final && reveal.done };
  });

  // Разбор хвоста идёт только на новое слово, а не на каждый кадр проявления.
  let parsedText = '';
  let parsed: ReturnType<StreamingMarkdown['update']> | null = null;
  const rendered = $derived.by(() => {
    if (shown.settled) return engine.update(shownText, true, finalKey);
    if (parsed === null || parsedText !== shown.text) {
      parsedText = shown.text;
      parsed = engine.update(shown.text, false, undefined, { prosePlain: true });
    }
    return parsed;
  });

  function wallNow(): number {
    return typeof performance === 'undefined' ? Date.now() : performance.now();
  }

  function countWords(value: string): number {
    return value.match(/\S+/g)?.length ?? 0;
  }

  /** Слова, доигравшие анимацию: снять обёртку можно только в кадре проявления. */
  const finishedWords: HTMLElement[] = [];

  /** Выключили движение посреди проявления: остаток текста виден сразу, без ожидания кадров. */
  function snapReveal(): void {
    const live = block.state === 'streaming' || block.state === 'stale';
    reveal.update(shownText, {
      final: !live,
      now: wallNow(),
      instant: true,
      scale: 0
    });
    if (root) for (const node of root.querySelectorAll<HTMLElement>('.reveal-word')) finishedWords.push(node);
    unwrapFinished();
    bumpClock();
  }

  // Снятие обёрток — такая же правка DOM, как шаг проявления: обе идут в одном кадре,
  // иначе событие анимации добавляет кадру лишнюю пачку изменений.
  function unwrapFinished(): void {
    for (const word of finishedWords.splice(0)) {
      if (!word.isConnected) continue;
      const text = document.createTextNode(word.textContent ?? '');
      word.replaceWith(text);
      const previous = text.previousSibling;
      if (previous?.nodeType === Node.TEXT_NODE) {
        (previous as Text).appendData(text.data);
        text.remove();
      }
    }
  }

  // Дельты не перерисовывают текст сами: один показ на кадр, а не на событие.
  function ensureFrame(): void {
    if (frame || hidden) return;
    frame = requestAnimationFrame(() => {
      frame = 0;
      if (hidden) return;
      if (prefersReducedMotion() || motionScale() === 0) {
        snapReveal();
        return;
      }
      reveal.tick(wallNow());
      unwrapFinished();
      bumpClock();
      if (!reveal.done) ensureFrame();
    });
  }

  $effect(() => {
    const onChange = (): void => {
      hidden = document.hidden;
    };
    document.addEventListener("visibilitychange", onChange);
    return () => document.removeEventListener("visibilitychange", onChange);
  });

  $effect(() => {
    return onMotionStop(() => {
      if (typeof document !== 'undefined' && document.hidden) return;
      if (frame) {
        cancelAnimationFrame(frame);
        frame = 0;
      }
      snapReveal();
    });
  });

  $effect(() => {
    const text = shownText;
    const live = block.state === 'streaming' || block.state === 'stale';
    const isHidden = hidden;
    const instant = isHidden || prefersReducedMotion() || motionScale() === 0;
    animate = !instant;
    reveal.update(text, {
      final: !live,
      now: wallNow(),
      instant,
      scale: instant ? 0 : motionScale(),
      finishMs: durationMs('--duration-text-reveal')
    });
    if (isHidden) {
      if (frame) {
        cancelAnimationFrame(frame);
        frame = 0;
      }
      bumpClock();
      return;
    }
    if (instant || !reveal.done || reveal.text !== shownBefore || !live)
      ensureFrame();
  });

  onDestroy(() => {
    if (frame) cancelAnimationFrame(frame);
  });

  /** Простой хвост дописывается: показанные слова не пересобираются, новые проявляются. */
  function revealTail(node: HTMLElement, value: { text: string; animate: boolean }) {
    let shown = '';

    const append = (value: string, animated: boolean) => {
      for (const part of value.match(/(\s+|\S+)/g) ?? []) {
        if (!animated || /^\s+$/.test(part) || part.length > 600) {
          node.append(document.createTextNode(part));
          continue;
        }
        const word = document.createElement('span');
        word.className = 'reveal-word';
        word.textContent = part;
        node.append(word);
        word.addEventListener(
          'animationend',
          () => {
            finishedWords.push(word);
            // Хвост мог доиграть раньше, чем кончился показ: тогда кадр нужно завести самим.
            ensureFrame();
          },
          { once: true }
        );
      }
    };

    const update = (next: { text: string; animate: boolean }) => {
      if (next.text.startsWith(shown)) {
        append(next.text.slice(shown.length), next.animate);
      } else {
        node.replaceChildren();
        append(next.text, false);
      }
      shown = next.text;
    };

    update(value);
    return { update };
  }

  /** Подсветка стартует, только когда текст завершён; пока идёт поток, значение пустое и работы нет. */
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

<div class="text prose" data-block={block.id} bind:this={root}
     use:highlightFinal={streaming ? null : shownText}
     use:mermaidWithin={{ streaming, themeKey }} use:edgeFade>
  {#each rendered.chunks as chunk, index (chunk.id)}
    {@const html = shown.settled && index === rendered.chunks.length - 1 ? markRevealWords(chunk.html, animate ? shown.newWords : 0) : chunk.html}
    <Html {html} copy source={streaming ? undefined : block.text} final={!streaming} />
  {/each}
  {#if rendered.tail.plain}
    <div class="tail"><div use:revealTail={{ text: rendered.tail.text ?? '', animate }}></div>{#if streaming}<span class="caret" aria-hidden="true"></span>{/if}</div>
  {:else if rendered.tail.html}
    {@const tail = markRevealWords(rendered.tail.html, animate ? shown.newWords : 0)}
    <div class="tail"><Html html={streaming ? caretInTail(tail) : tail} copy /></div>
  {:else if streaming}
    <span class="caret" aria-hidden="true"></span>
  {/if}
</div>

<style>
  .text { min-width: 0; }
  .tail > :global(div), .tail > :global(div > p:last-child) { display: inline; }

  :global(.mermaid-block) { max-width: 100%; min-width: 0; margin-block: var(--gutter); }
  :global(.mermaid-toolbar) { display: flex; gap: var(--gutter); }
  :global(.mermaid-tab) {
    min-height: var(--target);
    padding-inline: var(--gutter);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--transparent);
    color: var(--secondary);
    font-size: var(--fs-sm);
  }
  :global(.mermaid-tab[aria-pressed="true"]) {
    border-color: var(--accent);
    color: var(--text);
  }
  :global(.mermaid-view) { max-width: 100%; overflow-x: auto; }
  :global(.mermaid-view svg) { display: block; }
  :global(.mermaid-error) { color: var(--secondary); font-size: var(--fs-sm); }
  :global(.mermaid-source-hidden) { display: none; }
</style>
