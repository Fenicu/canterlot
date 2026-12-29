<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { fmt } from '#lib/format/ru.js';
  import { durationMs, easing, motionScale, prefersReducedMotion } from '#lib/motion.js';
  import { reasoningPref } from '#lib/screens/settings/preferences.js';
  import { TextReveal } from '#lib/render/reveal.js';
  import type { BlockModel } from '#lib/stores/blocks.js';
  import type { FeedFolds } from '#lib/timeline/folds.js';
  import { liveElapsed } from '#lib/timeline/present.js';
  import {
    REASONING_TAIL_CHARS,
    reasoningDuration,
    reasoningLiveLines,
    reasoningPresentation,
    reasoningPreview,
    reasoningTail,
    reasoningTailRange,
    reasoningWindow,
    reasoningWordCount,
    suffixPrefixOverlap,
    type ReasoningChoice,
    type ReasoningLiveLine,
    type ReasoningLiveStyle
  } from '#lib/timeline/reasoning.js';
  import TextBlock from '#lib/timeline/TextBlock.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import { blockFold } from '#lib/ui/fold.js';

  let { block, folds, now }: { block: BlockModel; folds: FeedFolds; now: number } = $props();

  const streaming = $derived(block.state === 'streaming' || block.state === 'stale');
  const choice = $derived.by((): ReasoningChoice => {
    const value = folds.choice(block.id);
    return value === undefined ? null : value ? 'open' : 'closed';
  });
  const preference = $derived(reasoningPref());
  const shown = $derived(
    reasoningPresentation(preference, streaming, choice, streaming ? 0 : reasoningWordCount(block.text))
  );
  let tailClipped = $state(false);

  let revision = $state(0);
  function bumpRevision(): void {
    revision = untrack(() => revision) + 1;
  }
  let animate = $state(false);
  let hidden = $state(typeof document !== 'undefined' && document.hidden);
  const reveal = new TextReveal();
  function wallNow(): number {
    return typeof performance === 'undefined' ? Date.now() : performance.now();
  }
  const initialReveal = untrack(() => ({
    text: block.text,
    live: block.state === 'streaming' || block.state === 'stale'
  }));
  reveal.update(initialReveal.text, {
    final: !initialReveal.live,
    now: wallNow(),
    instant: true
  });
  const initialRange = untrack(() => reasoningTailRange(initialReveal.text));
  let displayStart = initialRange.start;
  let windowBlock: BlockModel = untrack(() => block);
  let windowSource = initialReveal.text;
  // Границу длинного абзаца берём из предыдущей раскладки. При большой порции
  // или до первого замера режем по слову, не теряя весь абзац из-за короткого суффикса.
  let visualBreak = 0;
  const visibleTail = $derived.by(() => {
    void revision;
    const source = block.text;
    const limit = reveal.shownLength;
    const replaced = windowBlock !== block || !source.startsWith(windowSource);
    windowBlock = block;
    windowSource = source;
    if (replaced || limit - displayStart > REASONING_TAIL_CHARS) {
      const { start, end } = reasoningTailRange(source, limit);
      if (replaced || end - displayStart > REASONING_TAIL_CHARS) {
        displayStart = start;
        if (start > 0 && !/\s/.test(source[start - 1]!)) {
          if (!replaced && visualBreak >= start && visualBreak < end) displayStart = visualBreak;
          else {
            const boundary = source.slice(start, end).search(/\s+\S/);
            if (boundary >= 0 && boundary < REASONING_TAIL_CHARS / 2)
              displayStart += boundary + 1;
          }
        }
        visualBreak = 0;
      }
    }
    return reasoningWindow(source, displayStart, limit);
  });

  interface LiveSpanModel {
    key: number;
    text: string;
    style: ReasoningLiveStyle;
    reveal: boolean;
  }
  interface LiveLineModel {
    key: number;
    heading: boolean;
    plain: string;
    spans: LiveSpanModel[];
  }
  interface LiveView {
    lines: LiveLineModel[];
    plain: string;
    anchor: LiveAnchor | null;
  }
  interface LiveAnchor {
    lineKey: number;
    spanIndex: number;
  }

  let liveKey = 1;
  let liveInitialized = false;
  let liveBlockModel: BlockModel | undefined;
  let seenSource = '';
  let liveAppend = false;
  let renderedLines: LiveLineModel[] = [];
  let renderedPlain = '';
  let renderedStarts: number[] = [];

  function rawLinePlain(line: ReasoningLiveLine): string {
    return line.spans.map((span) => span.text).join('');
  }
  function startsOf(lines: LiveLineModel[]): number[] {
    const starts: number[] = [];
    let at = 0;
    for (const line of lines) {
      starts.push(at);
      at += line.plain.length + 1;
    }
    return starts;
  }
  function stylesMatch(spans: LiveSpanModel[], raw: ReasoningLiveLine['spans']): boolean {
    let style: ReasoningLiveStyle | undefined;
    let text = '';
    let run = 0;
    for (const span of spans) {
      if (style === undefined) {
        style = span.style;
        text = span.text;
      } else if (style === span.style) {
        text += span.text;
      } else {
        const expected = raw[run++];
        if (!expected || expected.style !== style || expected.text !== text) return false;
        style = span.style;
        text = span.text;
      }
    }
    if (style !== undefined) {
      const expected = raw[run++];
      if (!expected || expected.style !== style || expected.text !== text) return false;
    }
    return run === raw.length;
  }
  function buildSpans(
    raw: ReasoningLiveLine,
    from: number,
    linePlainStart: number,
    revealFrom: number,
    plainLine: string
  ): LiveSpanModel[] {
    const spans: LiveSpanModel[] = [];
    const pushPlain = (text: string, style: ReasoningLiveStyle): void => {
      if (!text) return;
      spans.push({ key: liveKey++, text, style, reveal: false });
    };
    let offset = 0;
    for (const span of raw.spans) {
      const start = offset;
      const end = offset + span.text.length;
      offset = end;
      if (end <= from) continue;
      const clipStart = Math.max(from, start);
      const text = span.text.slice(clipStart - start);
      if (!text) continue;
      let cursor = 0;
      for (const match of text.matchAll(/\S+/g)) {
        const local = match.index ?? 0;
        pushPlain(text.slice(cursor, local), span.style);
        const word = match[0];
        const position = clipStart + local;
        let wordStart = position;
        while (wordStart > 0 && /\S/.test(plainLine[wordStart - 1] ?? '')) wordStart -= 1;
        const continuation = wordStart < from;
        if (!continuation && linePlainStart + position >= revealFrom)
          spans.push({ key: liveKey++, text: word, style: span.style, reveal: true });
        else pushPlain(word, span.style);
        cursor = local + word.length;
      }
      pushPlain(text.slice(cursor), span.style);
    }
    return spans;
  }
  function freshLine(
    raw: ReasoningLiveLine,
    linePlainStart: number,
    revealFrom: number,
    key = liveKey++
  ): LiveLineModel {
    const plain = rawLinePlain(raw);
    return {
      key,
      heading: raw.heading,
      plain,
      spans: buildSpans(raw, 0, linePlainStart, revealFrom, plain)
    };
  }
  function lastWordOf(lines: LiveLineModel[]): LiveAnchor | null {
    for (let lineIndex = lines.length - 1; lineIndex >= 0; lineIndex--) {
      const line = lines[lineIndex]!;
      for (let spanIndex = line.spans.length - 1; spanIndex >= 0; spanIndex--) {
        if (/\S/.test(line.spans[spanIndex]!.text))
          return { lineKey: line.key, spanIndex };
      }
    }
    return null;
  }
  /** Срезает начало длинной строки по границе токена, сохраняя узлы оставшихся слов. */
  function trimLinePrefix(
    oldLine: LiveLineModel,
    removed: number,
    raw: ReasoningLiveLine,
    lineStart: number,
    revealFrom: number,
    text: string
  ): LiveLineModel | null {
    if (oldLine.heading !== raw.heading) return null;
    const remaining = oldLine.plain.slice(removed);
    if (!remaining || !text.startsWith(remaining)) return null;
    let accumulated = 0;
    let spanIndex = 0;
    let inside = 0;
    for (; spanIndex < oldLine.spans.length; spanIndex++) {
      const length = oldLine.spans[spanIndex]!.text.length;
      if (removed <= accumulated + length) {
        inside = removed - accumulated;
        break;
      }
      accumulated += length;
    }
    if (spanIndex >= oldLine.spans.length) return null;
    let spans: LiveSpanModel[];
    if (inside === 0) {
      spans = oldLine.spans.slice(spanIndex);
    } else {
      const partial = oldLine.spans[spanIndex]!;
      const suffix = partial.text.slice(inside);
      const rest = oldLine.spans.slice(spanIndex + 1);
      spans = suffix
        ? [{ key: liveKey++, text: suffix, style: partial.style, reveal: false }, ...rest]
        : rest;
    }
    if (text.length > remaining.length) {
      const suffix = buildSpans(raw, remaining.length, lineStart, revealFrom, text);
      spans = [...spans, ...suffix];
    }
    return { key: oldLine.key, heading: raw.heading, plain: text, spans };
  }

  // Разбирается только видимый хвост, а не весь поток; старые строки и слова переиспользуются.
  const live = $derived.by((): LiveView => {
    const source = untrack(() => block.text);
    const rawLines = reasoningLiveLines(visibleTail);
    const rawPlains = rawLines.map(rawLinePlain);
    const plain = rawPlains.join('\n');
    if (!liveInitialized || liveBlockModel !== block) {
      liveInitialized = true;
      liveBlockModel = block;
      seenSource = source;
      liveAppend = false;
      let lineStart = 0;
      const nextLines = rawLines.map((raw, index) => {
        const line = freshLine(raw, lineStart, plain.length);
        lineStart += rawPlains[index]!.length + 1;
        return line;
      });
      renderedLines = nextLines;
      renderedPlain = plain;
      renderedStarts = startsOf(nextLines);
      return { lines: nextLines, plain, anchor: lastWordOf(nextLines) };
    }
    if (source !== seenSource) {
      liveAppend = source.startsWith(seenSource) && source.length > seenSource.length;
      seenSource = source;
    }
    let overlap = 0;
    if (liveAppend && renderedPlain.length > 0)
      overlap = suffixPrefixOverlap(renderedPlain, plain);
    const revealFrom = animate && liveAppend ? overlap : plain.length;
    const canAlign =
      liveAppend && renderedPlain.length > 0 && overlap > 0 && renderedLines.length > 0;
    let nextLines: LiveLineModel[] = [];
    if (!canAlign) {
      let lineStart = 0;
      nextLines = rawLines.map((raw, index) => {
        const line = freshLine(raw, lineStart, revealFrom);
        lineStart += rawPlains[index]!.length + 1;
        return line;
      });
    } else {
      const oldLines = renderedLines;
      const oldStart = renderedPlain.length - overlap;
      let low = 0;
      let high = renderedStarts.length - 1;
      let oldIndex = 0;
      while (low <= high) {
        const middle = (low + high) >> 1;
        if (renderedStarts[middle]! <= oldStart) {
          oldIndex = middle;
          low = middle + 1;
        } else high = middle - 1;
      }
      const oldLineStart = renderedStarts[oldIndex] ?? 0;
      const partial = oldStart > oldLineStart;
      nextLines = [];
      let lineStart = 0;
      let rawIndex = 0;
      const mapped = Math.min(oldLines.length - oldIndex, rawLines.length);
      for (; rawIndex < mapped; rawIndex++) {
        const oldLine = oldLines[oldIndex + rawIndex]!;
        const raw = rawLines[rawIndex]!;
        const text = rawPlains[rawIndex]!;
        if (rawIndex === 0 && partial) {
          const trimmed = trimLinePrefix(
            oldLine,
            oldStart - oldLineStart,
            raw,
            lineStart,
            revealFrom,
            text
          );
          nextLines.push(
            trimmed ?? {
              key: oldLine.key,
              heading: raw.heading,
              plain: text,
              spans: buildSpans(raw, 0, lineStart, revealFrom, text)
            }
          );
        } else if (
          oldLine.plain === text &&
          oldLine.heading === raw.heading &&
          stylesMatch(oldLine.spans, raw.spans)
        ) {
          nextLines.push(oldLine);
        } else if (
          oldLine.heading === raw.heading &&
          text.length > oldLine.plain.length &&
          text.startsWith(oldLine.plain)
        ) {
          const suffix = buildSpans(
            raw,
            oldLine.plain.length,
            lineStart,
            revealFrom,
            text
          );
          nextLines.push({
            key: oldLine.key,
            heading: raw.heading,
            plain: text,
            spans: [...oldLine.spans, ...suffix]
          });
        } else {
          nextLines.push({
            key: oldLine.key,
            heading: raw.heading,
            plain: text,
            spans: buildSpans(raw, 0, lineStart, revealFrom, text)
          });
        }
        lineStart += text.length + 1;
      }
      for (; rawIndex < rawLines.length; rawIndex++) {
        const raw = rawLines[rawIndex]!;
        const text = rawPlains[rawIndex]!;
        nextLines.push(freshLine(raw, lineStart, revealFrom));
        lineStart += text.length + 1;
      }
    }
    renderedLines = nextLines;
    renderedPlain = plain;
    renderedStarts = startsOf(nextLines);
    return { lines: nextLines, plain, anchor: lastWordOf(nextLines) };
  });

  // В строке во время потока достаточно хвоста: последняя мысль не требует разбора всего блока на каждой дельте.
  const preview = $derived(
    shown === 'collapsed' ? reasoningPreview(streaming ? reasoningTail(block.text) : block.text, streaming ? 'live' : 'first') : ''
  );
  const running = $derived(fmt.duration(liveElapsed(now - (block.startedAt ?? block.createdAt))));
  const duration = $derived(streaming ? running : reasoningDuration(block));

  function toggle(): void {
    // Тап по живому хвосту открывает полное рассуждение.
    folds.toggle(block.id, shown === 'expanded');
  }

  let frame = 0;
  let windowEl: HTMLSpanElement | undefined = $state();
  let tailEl: HTMLSpanElement | undefined = $state();
  const lineNodes: Record<number, HTMLElement> = Object.create(null);
  function lineNode(node: HTMLElement, key: number) {
    lineNodes[key] = node;
    return {
      update(nextKey: number) {
        if (key === nextKey) return;
        if (lineNodes[key] === node) delete lineNodes[key];
        key = nextKey;
        lineNodes[key] = node;
      },
      destroy() {
        if (lineNodes[key] === node) delete lineNodes[key];
      }
    };
  }

  // Сдвиг старого содержимого внутри обрезанного окна: по якорной строке, без обхода всего DOM.
  let slideOffset = 0;
  let slideFrom = 0;
  let slideStart = 0;
  let slideDuration = 0;
  let slideEase: (value: number) => number = (value) => value;
  let slideActive = false;
  let measured: { node: Element; top: number; width: number; plain: string } | null = null;

  function firstVisualBreak(line: LiveLineModel): number | null {
    const text = line.plain;
    if (text.length < 2) return null;
    const lineNode = lineNodes[line.key];
    if (!lineNode) return null;
    const locate = (offset: number): { node: Text; local: number } | null => {
      let accumulated = 0;
      for (let index = 0; index < line.spans.length; index++) {
        const length = line.spans[index]!.text.length;
        if (offset < accumulated + length) {
          const element = lineNode.children[index];
          const child = element?.firstChild;
          if (!child || child.nodeType !== Node.TEXT_NODE) return null;
          return { node: child as Text, local: offset - accumulated };
        }
        accumulated += length;
      }
      return null;
    };
    const topAt = (offset: number): number | null => {
      if (offset < 0 || offset >= text.length) return null;
      const location = locate(offset);
      if (!location) return null;
      const range = document.createRange();
      if (typeof range.getBoundingClientRect !== "function") return null;
      range.setStart(location.node, location.local);
      range.setEnd(location.node, location.local + 1);
      const rect = range.getBoundingClientRect();
      return Number.isFinite(rect.top) ? rect.top : null;
    };
    const baseTop = topAt(0);
    if (baseTop === null) return null;
    let low = 1;
    let high = text.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      const top = topAt(middle);
      if (top !== null && top > baseTop + 0.5) high = middle;
      else low = middle + 1;
    }
    if (low >= text.length) return null;
    const code = text.charCodeAt(low);
    if (code >= 0xdc00 && code <= 0xdfff) low -= 1;
    return low || null;
  }

  function applySlide(offset: number): void {
    slideOffset = offset;
    if (!tailEl) return;
    tailEl.style.transform = offset > 0.01 ? `translateY(${offset.toFixed(3)}px)` : '';
  }

  function snapSlide(): void {
    slideActive = false;
    slideFrom = 0;
    slideOffset = 0;
    if (tailEl) tailEl.style.transform = '';
  }

  function stepSlide(time: number): boolean {
    if (!slideActive) return false;
    if (!tailEl || document.hidden || prefersReducedMotion() || motionScale() === 0) {
      snapSlide();
      return false;
    }
    const progress = slideDuration > 0
      ? Math.min(1, Math.max(0, (time - slideStart) / slideDuration))
      : 1;
    if (progress >= 1) {
      snapSlide();
      return false;
    }
    applySlide(slideFrom * (1 - slideEase(progress)));
    return true;
  }

  // Единый кадр проявления и переноса строк.
  function ensureFrame(): void {
    if (frame || hidden) return;
    frame = requestAnimationFrame(() => {
      frame = 0;
      if (hidden) return;
      const time = wallNow();
      if (prefersReducedMotion() || motionScale() === 0) {
        snapSlide();
        const liveBlock = block.state === 'streaming' || block.state === 'stale';
        reveal.update(block.text, { final: !liveBlock, now: time, instant: true, scale: 0 });
        bumpRevision();
        return;
      }
      if (reveal.tick(time)) bumpRevision();
      stepSlide(time);
      if (!reveal.done || slideActive) ensureFrame();
    });
  }

  function liveAnimationEnd(event: AnimationEvent): void {
    const node = event.target;
    if (!(node instanceof HTMLElement) || !node.classList.contains('reveal-word')) return;
    if (!event.animationName.includes('text-reveal')) return;
    node.classList.remove('reveal-word');
  }

  $effect(() => {
    const onChange = (): void => {
      hidden = document.hidden;
    };
    document.addEventListener('visibilitychange', onChange);
    return () => document.removeEventListener('visibilitychange', onChange);
  });

  $effect(() => {
    const onResize = (): void => {
      snapSlide();
      measured = null;
      visualBreak = 0;
    };
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  });

  $effect(() => {
    const source = block.text;
    const liveBlock = streaming;
    const isHidden = hidden;
    const windowShown = shown === 'live';
    const instant = !windowShown || isHidden || prefersReducedMotion() || motionScale() === 0;
    animate = !instant;
    reveal.update(source, {
      final: !liveBlock,
      now: wallNow(),
      instant,
      scale: instant ? 0 : motionScale(),
      finishMs: durationMs('--duration-text-reveal')
    });
    bumpRevision();
    if (!windowShown || isHidden) {
      if (frame) {
        cancelAnimationFrame(frame);
        frame = 0;
      }
      snapSlide();
      return;
    }
    if (!reveal.done) ensureFrame();
  });

  // Один проход после раскладки. Храним координату последнего слова без
  // текущего сдвига, чтобы не читать старый DOM перед каждой порцией текста.
  function measure(win: HTMLElement, tail: HTMLElement, view: LiveView): void {
    const rect = win.getBoundingClientRect();
    const newWindowHeight = rect.height;
    const newTailHeight = tail.getBoundingClientRect().height;
    const previous = measured;
    const anchor = view.anchor;
    const node = anchor && lineNodes[anchor.lineKey]?.children[anchor.spanIndex];
    const canSlide = animate && liveAppend && previous && previous.plain !== view.plain &&
      Math.abs(previous.width - rect.width) <= 0.5 && tail.contains(previous.node);
    const anchorRect = canSlide ? previous.node.getBoundingClientRect() : null;
    const top = node ? node.getBoundingClientRect().top - rect.top - slideOffset : 0;
    const line = view.lines[0];
    if (previous && Math.abs(previous.width - rect.width) > 0.5) visualBreak = 0;
    if (!visualBreak && line && line.plain.length > REASONING_TAIL_CHARS / 2 &&
        windowSource.startsWith(line.plain, displayStart)) {
      const drop = firstVisualBreak(line);
      if (drop) visualBreak = displayStart + drop;
    }
    const scale = motionScale();
    const lineHeight = scale > 0 && scale < 1 && anchorRect
      ? parseFloat(getComputedStyle(tail).lineHeight) : 0;
    measured = node ? { node, top, width: rect.width, plain: view.plain } : null;
    tailClipped = newTailHeight > newWindowHeight + 1;
    if (!previous || !anchorRect || prefersReducedMotion() || !scale) {
      snapSlide();
      return;
    }
    const delta = previous.top - (anchorRect.top - rect.top - slideOffset);
    if (Math.abs(delta) <= 0.5) return;
    let next = slideOffset + delta;
    if (!(next > 0.5)) {
      snapSlide();
      return;
    }
    const bound = newWindowHeight > 0 ? newWindowHeight : Math.max(newTailHeight, 1);
    if (next > bound) next = bound;
    const baseDuration = durationMs('--duration-expand');
    if (!(baseDuration > 0)) {
      snapSlide();
      return;
    }
    // Быстрая настройка (0.5): быстрая пачка строк слегка растягивает локальный срок
    // по измеренной высоте строки (не больше 1.5×). Обычная и медленная идут токеном.
    let duration = baseDuration;
    if (scale > 0 && scale < 1) {
      const outstanding = Math.max(1, next / Math.max(1, lineHeight || anchorRect.height));
      duration = baseDuration * Math.min(1.5, outstanding);
    }
    slideFrom = next;
    slideStart = wallNow();
    slideDuration = duration;
    slideEase = easing('--ease-expand');
    applySlide(next);
    slideActive = true;
    ensureFrame();
  }

  $effect(() => {
    const win = windowEl;
    const tail = tailEl;
    if (shown !== 'live' || !win || !tail || hidden) {
      measured = null;
      return;
    }
    const view = live;
    const read = () => measure(win, tail, view);
    if (typeof ResizeObserver === 'undefined') {
      untrack(read);
      return;
    }
    // Новая подписка даёт первый замер и при равной высоте: окно может
    // потерять строку сверху и одновременно получить новую снизу.
    const observer = new ResizeObserver(read);
    observer.observe(win);
    observer.observe(tail);
    return () => observer.disconnect();
  });

  onDestroy(() => {
    if (frame) cancelAnimationFrame(frame);
    frame = 0;
    if (tailEl) tailEl.style.transform = '';
    slideActive = false;
  });
</script>

<div class="reasoning" data-open={shown === 'expanded' ? '' : undefined} data-presentation={shown}>
  <button type="button" class="toggle" aria-label={shown === 'live' ? `Рассуждает · ${duration}. Раскрыть целиком` : undefined} aria-expanded={shown === 'expanded'} onclick={toggle}>
    <span class="chevron"><Icon name="chevron" /></span>
    <span class="label">
      {streaming ? 'Рассуждает' : 'Рассуждение'}
      {#if duration && shown === 'live'}<span class="duration live">{duration}</span>{/if}
    </span>
    {#if shown === 'live'}
      <!-- Два видимых ряда и запас на сдвиг. Выше них нет смысла держать
           отдельный узел для каждого слова и пробела. -->
      <span class="window" data-role="reasoning-window" aria-live="off" data-clipped={tailClipped ? '' : undefined} bind:this={windowEl}>
        <span class="tail" bind:this={tailEl} onanimationend={liveAnimationEnd}>
          {#each live.lines as line, lineIndex (line.key)}
            <span class="live-line" data-heading={line.heading ? '' : undefined} use:lineNode={line.key}>
              {#if lineIndex < live.lines.length - 6}
                {line.plain}
              {:else}
                {#each line.spans as span (span.key)}<span class:bold={span.style === 'bold'} class:code={span.style === 'code'} class:reveal-word={span.reveal}>{span.text}</span>{/each}
              {/if}
            </span>{#if lineIndex < live.lines.length - 1}<br />{/if}
          {/each}
        </span>
      </span>
    {:else}
      {#if preview}
        <span class="sep" aria-hidden="true">·</span>
        <span class="preview">{preview}</span>
      {/if}
      {#if duration}<span class="duration">{duration}</span>{/if}
    {/if}
  </button>
  {#if shown === 'expanded'}
    <div class="fold" transition:blockFold>
      <div class="body"><TextBlock {block} /></div>
    </div>
  {/if}
</div>

<style>
  .reasoning { display: flex; flex-direction: column; min-width: 0; margin-block: calc(var(--s2) * -1); color: var(--secondary); transition: margin-block-end var(--duration-expand) var(--ease-expand); }
  /* Отрицательные поля ставят строку вровень с соседями, а у раскрытого блока нижнее из них
     отнимает место у последней строки: тело заканчивается под шапкой следующей
     карточки. Раскрытый блок возвращает поле за тот же срок, что идёт складка, поэтому сосед
     едет вместе с ней, а не прыгает в конце. */
  .reasoning[data-open] { margin-block-end: 0; }
  .toggle { white-space: nowrap; display: flex; align-items: center; gap: var(--s3); width: 100%; min-width: 0; min-height: var(--target); padding: var(--s0) var(--s4); border-radius: var(--radius-pill); background: var(--transparent); color: var(--secondary); font-size: var(--fs-sm); text-align: start; }
  .chevron { flex: none; color: var(--muted); transition: transform var(--duration-expand) var(--ease-expand); }
  .chevron :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  [data-open] .chevron { transform: rotate(90deg); }
  .label { flex: none; white-space: nowrap; }
  .sep { flex: none; color: var(--muted); }
  /* Длинная строка не расширяет карточку: хвост обрезается многоточием по ширине строки. */
  .preview { flex: 1 1 auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .duration { flex: none; margin-inline-start: auto; color: var(--muted); font-variant-numeric: tabular-nums; white-space: nowrap; }
  .duration.live { display: block; margin-inline-start: var(--s0); }
  /* Колонка сетки не берёт ширину содержимого: строка кода и таблица шире карточки
     прокручиваются внутри себя, а не растягивают тело рассуждения и всю ленту вбок. */
  .fold { display: grid; grid-template-rows: 1fr; grid-template-columns: minmax(0, 1fr); }
  /* clip, а не hidden: иначе тело прокручиваемо, и ссылка внутри уезжает из-под пальца посреди раскрытия. */
  .body { max-width: var(--prose-max); min-height: 0; overflow: clip; font-size: var(--fs-meta); }
  /* Две строки хвоста помещаются в цель касания. После финала её занимает начало мысли. */
  .window {
    display: flex;
    flex-direction: column;
    justify-content: flex-end;
    min-height: 0;
    min-width: 0;
    flex: 1;
    contain: layout paint;
    max-height: calc(var(--fs-meta) * var(--lh-body) * 2);
    overflow: clip;
    color: var(--secondary);
    font-size: var(--fs-meta);
    line-height: var(--lh-body);
  }
  /* Тень сверху только у срезанного хвоста: пока все строки влезли, она не нужна. */
  .window[data-clipped] {
    -webkit-mask-image: linear-gradient(to bottom, transparent, currentColor var(--s4));
    mask-image: linear-gradient(to bottom, transparent, currentColor var(--s4));
  }
  /* Хвост прижат к низу: новые строки появляются внизу, старые уезжают вверх под градиент. */
  .tail { flex: none; min-width: 0; white-space: pre-wrap; overflow-wrap: anywhere; }
  /* Лёгкая разметка потока: знаки Markdown не видны, но текст не превращается в HTML. */
  .live-line[data-heading] { color: var(--text); font-weight: var(--weight-semibold); }
  .bold { color: var(--text); font-weight: var(--weight-semibold); }
  .code { font-family: var(--font-mono); color: var(--text); }
</style>
