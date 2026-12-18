<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { fmt } from '#lib/format/ru.js';
  import { durationMs, easing, motionScale, prefersReducedMotion, scaledDurationMs } from '#lib/motion.js';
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
    type ReasoningLiveStyle,
    type ReasoningPresentation
  } from '#lib/timeline/reasoning.js';
  import TextBlock from '#lib/timeline/TextBlock.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import { blockFold } from '#lib/ui/fold.js';

  let { block, folds, now }: { block: BlockModel; folds: FeedFolds; now: number } = $props();

  /** Сколько живое окно стоит после финала: строке дают дочитаться, а потом она складывается. */
  const LIVE_PAUSE_MS = 600;

  const streaming = $derived(block.state === 'streaming' || block.state === 'stale');
  const choice = $derived.by((): ReasoningChoice => {
    const value = folds.choice(block.id);
    return value === undefined ? null : value ? 'open' : 'closed';
  });
  const preference = $derived(reasoningPref());
  const base = $derived(
    reasoningPresentation(preference, streaming, choice, reasoningWordCount(block.text))
  );

  // Живое окно уже свёрнуто: блок, пришедший готовым, не раскрывается задним числом.
  let settled = $state(untrack(() => !streaming));
  let wasStreaming = untrack(() => streaming);

  $effect(() => {
    if (streaming) {
      wasStreaming = true;
      settled = false;
      return;
    }
    if (!wasStreaming) {
      if (preference !== 'live' || choice !== null) settled = true;
      return;
    }
    wasStreaming = false;
    // Окно остаётся только там, где его открыла настройка: выбор владельца и «Строкой» не ждут.
    if (preference !== 'live' || choice !== null) {
      settled = true;
      return;
    }
    const pause = scaledDurationMs(LIVE_PAUSE_MS);
    if (pause <= 0) {
      settled = true;
      return;
    }
    const timer = setTimeout(() => {
      // Пока шла пауза, владелец мог раскрыть блок или сменить настройку: тогда окно не трогаем.
      if (reasoningPref() !== 'live' || folds.choice(block.id) !== undefined) return;
      // Сворачивание идёт тем же путём, что и ручное: лента у хвоста остаётся прижатой.
      folds.autoChange(true);
      settled = true;
    }, pause);
    return () => clearTimeout(timer);
  });

  const liveWindow = $derived(preference === 'live' && choice === null && !settled);
  const shown = $derived<ReasoningPresentation>(liveWindow && base === 'collapsed' ? 'live' : base);
  // Окно растёт по содержимому до шести строк: тень сверху нужна, только когда более ранние строки уже срезаны.
  let windowHeight = $state(0);
  let tailHeight = $state(0);
  const tailClipped = $derived(tailHeight > windowHeight + 1);
  // Высоты меряет ResizeObserver, а не расчёт на каждую дельту; без него остаётся мерка при появлении окна.
  function watchHeight(set: (height: number) => void) {
    return (node: HTMLElement) => {
      const measure = (): void => set(node.clientHeight);
      measure();
      if (typeof ResizeObserver === 'undefined') return;
      const observer = new ResizeObserver(measure);
      observer.observe(node);
      return { destroy: () => observer.disconnect() };
    };
  }
  const watchWindow = watchHeight((value) => { windowHeight = value; });
  const watchTail = watchHeight((value) => { tailHeight = value; });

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
  let renderedSourceEnd = untrack(() =>
    meaningfulEnd(initialReveal.text, initialReveal.text.length)
  );

  function meaningfulEnd(source: string, limit: number): number {
    let end = Math.max(0, Math.min(limit, source.length));
    if (end > 0 && end < source.length) {
      const before = source.charCodeAt(end - 1);
      const after = source.charCodeAt(end);
      if (before >= 0xd800 && before <= 0xdbff && after >= 0xdc00 && after <= 0xdfff) end -= 1;
    }
    while (end > 0) {
      const code = source.charCodeAt(end - 1);
      if (code !== 10 && code !== 13) break;
      end -= 1;
    }
    return end;
  }

  // Показывается префикс канонического текста: устойчивое начало не сдвигается на каждом слове.
  const visibleTail = $derived.by(() => {
    void revision;
    const source = block.text;
    const end = meaningfulEnd(source, reveal.shownLength);
    if (windowBlock !== block) {
      windowBlock = block;
      windowSource = source;
      displayStart = reasoningTailRange(source, end).start;
      renderedSourceEnd = end;
      return reasoningWindow(source, displayStart, reveal.shownLength);
    }
    if (source !== windowSource) {
      if (!source.startsWith(windowSource)) {
        displayStart = reasoningTailRange(source, end).start;
        renderedSourceEnd = end;
        windowSource = source;
        return reasoningWindow(source, displayStart, reveal.shownLength);
      }
      windowSource = source;
    }
    if (end - displayStart > REASONING_TAIL_CHARS)
      displayStart = advanceWindow(source, displayStart, end);
    const tail = reasoningWindow(source, displayStart, reveal.shownLength);
    renderedSourceEnd = end;
    return tail;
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
    previousAnchor: LiveAnchor | null;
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
  let renderedAnchor: LiveAnchor | null = null;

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
    const source = block.text;
    const rawLines = reasoningLiveLines(visibleTail);
    const rawPlains = rawLines.map(rawLinePlain);
    const plain = rawPlains.join('\n');
    const previousAnchor = renderedAnchor;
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
      renderedAnchor = lastWordOf(nextLines);
      return { lines: nextLines, plain, previousAnchor: null, anchor: renderedAnchor };
    }
    if (source !== seenSource) {
      liveAppend = source.startsWith(seenSource) && source.length > seenSource.length;
      seenSource = source;
    }
    let overlap = 0;
    if (animate && liveAppend && renderedPlain.length > 0)
      overlap = suffixPrefixOverlap(renderedPlain, plain);
    const revealFrom = animate && liveAppend ? overlap : plain.length;
    const canAlign =
      animate && liveAppend && renderedPlain.length > 0 && overlap > 0 && renderedLines.length > 0;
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
    const anchor = lastWordOf(nextLines);
    renderedAnchor = anchor;
    return { lines: nextLines, plain, previousAnchor, anchor };
  });

  // В строке во время потока достаточно хвоста: последняя мысль не требует разбора всего блока на каждой дельте.
  const preview = $derived(
    shown === 'collapsed' ? reasoningPreview(streaming ? reasoningTail(block.text) : block.text, streaming ? 'live' : 'first') : ''
  );
  const running = $derived(fmt.duration(liveElapsed(now - (block.startedAt ?? block.createdAt))));
  const duration = $derived(streaming ? running : reasoningDuration(block));

  function toggle(): void {
    // Тап по живому окну раскрывает блок целиком, а не сворачивает его: окно уже открыто.
    folds.toggle(block.id, shown === 'expanded');
  }

  let frame = 0;
  let windowEl: HTMLDivElement | undefined = $state();
  let tailEl: HTMLDivElement | undefined = $state();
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
  let seenWindowNode: HTMLDivElement | undefined;
  let seenTailNode: HTMLDivElement | undefined;
  let geometryModel: BlockModel | undefined;
  let geometrySource = '';
  let geometryAppend = false;
  let geometryVisible = '';
  let geometryTailHeight = 0;
  let geometryWindowHeight = 0;
  let geometryWidth = 0;
  let geometryResize = 0;
  let resizeTick = $state(0);
  let pendingAnchor: { view: LiveView; node: HTMLElement; top: number } | null = null;

  function findVisualDropOnLine(line: LiveLineModel | undefined, minDrop: number): number | null {
    if (!line) return null;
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
    const offset = Math.min(Math.max(0, minDrop), text.length - 1);
    const baseTop = topAt(offset);
    let candidate = -1;
    if (baseTop !== null) {
      if (offset === 0) candidate = 0;
      else {
        const previousTop = topAt(offset - 1);
        if (previousTop !== null && previousTop < baseTop - 0.5) candidate = offset;
        else {
          let low = offset + 1;
          let high = text.length - 1;
          while (low <= high) {
            const middle = (low + high) >> 1;
            const top = topAt(middle);
            if (top !== null && top > baseTop + 0.5) {
              candidate = middle;
              high = middle - 1;
            } else low = middle + 1;
          }
        }
      }
    }
    if (candidate <= 0 || candidate >= text.length) return null;
    if (candidate > 0) {
      const code = text.charCodeAt(candidate);
      if (code >= 0xdc00 && code <= 0xdfff) candidate -= 1;
    }
    return candidate > 0 ? candidate : null;
  }

  /** Одна согласованная проекция до обновления DOM: сдвигает начало только на нужные строки. */
  function advanceWindow(source: string, start: number, end: number): number {
    const excess = end - start - REASONING_TAIL_CHARS;
    if (excess <= 0) return start;
    const oldEnd = renderedSourceEnd;
    const oldSpan = oldEnd - start;
    if (renderedLines.length === 0 || renderedPlain.length === 0 || oldSpan <= 0 || excess >= oldSpan)
      return reasoningTailRange(source, end).start;
    const line = renderedLines[0]!;
    const oldTail = reasoningWindow(source, start, oldEnd);
    const newline = oldTail.indexOf("\n");
    const rawFirst = newline >= 0 ? oldTail.slice(0, newline) : oldTail;
    let drop = findVisualDropOnLine(line, excess);
    let sourceDrop: number | null = null;
    if (drop === null) {
      const text = line.plain;
      const node = lineNodes[line.key];
      const rects = node && typeof node.getClientRects === "function" ? node.getClientRects().length : 0;
      if (newline >= 0 && rects <= 1) {
        sourceDrop = rawFirst.length + 1;
      } else {
        let cut = Math.max(1, Math.min(excess, Math.max(0, text.length - 1)));
        while (cut < text.length && /\S/.test(text[cut] ?? "")) cut += 1;
        while (cut < text.length && /\s/.test(text[cut] ?? "")) cut += 1;
        if (cut > 0 && cut < text.length) drop = cut;
        else drop = Math.max(1, Math.min(excess, Math.max(0, text.length - 1)));
      }
    }
    if (sourceDrop === null) {
      const renderedDrop = drop ?? Math.max(1, excess);
      if (rawFirst === line.plain) sourceDrop = renderedDrop;
      else {
        const surviving = line.plain.slice(renderedDrop);
        const word = surviving.match(/\S+/)?.[0] ?? "";
        const found = word ? rawFirst.indexOf(word, Math.max(0, renderedDrop - 1)) : -1;
        sourceDrop = found >= 0 ? found : renderedDrop;
      }
    }
    let nextStart = start + sourceDrop;
    if (nextStart < start + excess) nextStart = start + excess;
    if (end - nextStart > REASONING_TAIL_CHARS) nextStart = end - REASONING_TAIL_CHARS;
    if (nextStart > start) {
      const code = source.charCodeAt(nextStart);
      if (code >= 0xdc00 && code <= 0xdfff) nextStart += 1;
    }
    if (nextStart <= start || nextStart >= end) return reasoningTailRange(source, end).start;
    return nextStart;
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
      reveal.tick(time);
      stepSlide(time);
      bumpRevision();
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
      resizeTick += 1;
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

  // Якорь старого слова измеряется до обновления DOM и переиспользует тот же узел после него.
  $effect.pre(() => {
    const view = live;
    const win = windowEl;
    const tail = tailEl;
    const windowShown = shown === 'live';
    const isHidden = hidden;
    const anchor = view.previousAnchor;
    if (
      !windowShown ||
      isHidden ||
      !win ||
      !tail ||
      anchor === null ||
      view.plain === geometryVisible
    ) {
      pendingAnchor = null;
      return;
    }
    const lineNodeEl = lineNodes[anchor.lineKey];
    const node = lineNodeEl?.children[anchor.spanIndex] as HTMLElement | undefined;
    if (!node || !node.isConnected || !tail.contains(node)) {
      pendingAnchor = null;
      return;
    }
    pendingAnchor = {
      view,
      node,
      top: node.getBoundingClientRect().top - win.getBoundingClientRect().top
    };
  });

  $effect(() => {
    const view = live;
    const source = block.text;
    const visible = view.plain;
    const windowShown = shown === 'live';
    const isHidden = hidden;
    const resize = resizeTick;
    // Высоты от ResizeObserver тоже перезапускают замер: смена размера сбрасывает перенос.
    void windowHeight;
    void tailHeight;
    const instantPref = isHidden || prefersReducedMotion() || motionScale() === 0;
    const win = windowEl;
    const tail = tailEl;
    const anchor = pendingAnchor && pendingAnchor.view === view ? pendingAnchor : null;
    pendingAnchor = null;
    if (!windowShown || !win || !tail) {
      snapSlide();
      seenWindowNode = undefined;
      seenTailNode = undefined;
      return;
    }
    if (win !== seenWindowNode || tail !== seenTailNode || block !== geometryModel) {
      snapSlide();
      seenWindowNode = win;
      seenTailNode = tail;
      geometryModel = block;
      geometrySource = source;
      geometryAppend = false;
      geometryVisible = visible;
      geometryResize = resize;
      geometryWidth = win.getBoundingClientRect().width;
      geometryWindowHeight = win.getBoundingClientRect().height;
      geometryTailHeight = tail.getBoundingClientRect().height;
      return;
    }
    const sourceChanged = source !== geometrySource;
    if (sourceChanged) {
      geometryAppend = source.startsWith(geometrySource) && source.length > geometrySource.length;
      geometrySource = source;
    }
    const visibleChanged = visible !== geometryVisible;
    const resized = resize !== geometryResize;
    const windowRect = win.getBoundingClientRect();
    const tailRect = tail.getBoundingClientRect();
    const newWindowHeight = windowRect.height;
    const newTailHeight = tailRect.height;
    const newWidth = windowRect.width;
    const layoutChanged =
      Math.abs(newTailHeight - geometryTailHeight) > 0.5 ||
      Math.abs(newWindowHeight - geometryWindowHeight) > 0.5;
    const oldSlideOffset = slideOffset;
    if (
      Math.abs(newWidth - geometryWidth) > 0.5 ||
      resized ||
      (!sourceChanged && !visibleChanged && layoutChanged)
    ) {
      snapSlide();
      geometryResize = resize;
      geometryWidth = newWidth;
      geometryWindowHeight = newWindowHeight;
      geometryTailHeight = newTailHeight;
      geometryVisible = visible;
      return;
    }
    geometryResize = resize;
    geometryWidth = newWidth;
    geometryVisible = visible;
    geometryWindowHeight = newWindowHeight;
    geometryTailHeight = newTailHeight;
    if (!geometryAppend || instantPref) {
      snapSlide();
      return;
    }
    if (!visibleChanged) return;
    if (!anchor || !anchor.node.isConnected || !tail.contains(anchor.node)) {
      snapSlide();
      return;
    }
    const anchorRect = anchor.node.getBoundingClientRect();
    const newTop = anchorRect.top - windowRect.top;
    const delta = anchor.top - newTop;
    if (Math.abs(delta) <= 0.5) return;
    let next = oldSlideOffset + delta;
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
    const scale = motionScale();
    let duration = baseDuration;
    if (scale > 0 && scale < 1) {
      const computedLineHeight =
        typeof getComputedStyle === "function" && tailEl
          ? parseFloat(getComputedStyle(tailEl).lineHeight)
          : Number.NaN;
      const lineHeight =
        Number.isFinite(computedLineHeight) && computedLineHeight > 0
          ? computedLineHeight
          : anchorRect.height > 0
            ? anchorRect.height
            : newWindowHeight > 0
              ? newWindowHeight / 6
              : next;
      const outstanding = Math.max(1, next / Math.max(1, lineHeight));
      duration = baseDuration * Math.min(1.5, outstanding);
    }
    slideFrom = next;
    slideStart = wallNow();
    slideDuration = duration;
    slideEase = easing('--ease-expand');
    applySlide(next);
    slideActive = true;
    ensureFrame();
  });

  onDestroy(() => {
    if (frame) cancelAnimationFrame(frame);
    frame = 0;
    if (tailEl) tailEl.style.transform = '';
    slideActive = false;
  });
</script>

<div class="reasoning" data-open={shown !== 'collapsed' ? '' : undefined} data-presentation={shown}>
  <button type="button" class="toggle" aria-expanded={shown !== 'collapsed'} onclick={toggle}>
    <span class="chevron"><Icon name="chevron" /></span>
    <span class="label">{streaming ? 'Рассуждает' : 'Рассуждение'}</span>
    {#if preview}
      <span class="sep" aria-hidden="true">·</span>
      <span class="preview">{preview}</span>
    {/if}
    {#if duration && shown === 'live'}
      <span class="sep" aria-hidden="true">·</span>
      <span class="duration live">{duration}</span>
    {:else if duration}
      <span class="duration">{duration}</span>
    {/if}
  </button>
  {#if shown !== 'collapsed'}
    <div class="fold" transition:blockFold>
      {#if shown === 'live'}
        <!-- Поток идёт дешёвой разметкой: заголовки и жирный текст без сырых знаков, но без полного Markdown. -->
        <div class="window" data-role="reasoning-window" aria-live="off" data-clipped={tailClipped ? '' : undefined} use:watchWindow bind:this={windowEl}><div class="tail" use:watchTail bind:this={tailEl} onanimationend={liveAnimationEnd}>{#each live.lines as line, lineIndex (line.key)}<span class="live-line" data-heading={line.heading ? '' : undefined} use:lineNode={line.key}>{#each line.spans as span (span.key)}<span class:bold={span.style === 'bold'} class:code={span.style === 'code'} class:reveal-word={span.reveal}>{span.text}</span>{/each}</span>{#if lineIndex < live.lines.length - 1}<br />{/if}{/each}</div></div>
      {:else}
        <div class="body"><TextBlock {block} /></div>
      {/if}
    </div>
  {/if}
</div>

<style>
  .reasoning { display: flex; flex-direction: column; min-width: 0; margin-block: calc(var(--s2) * -1); color: var(--secondary); transition: margin-block-end var(--duration-expand) var(--ease-expand); }
  /* Отрицательные поля ставят строку вровень с соседями, а у раскрытого блока нижнее из них
     отнимает место у последней строки: тело и живое окно заканчиваются под шапкой следующей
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
  /* В живом окне часы стоят рядом со словом, как в строке хода: «Рассуждает · 12 с». */
  .duration.live { margin-inline-start: var(--s0); }
  /* Колонка сетки не берёт ширину содержимого: строка кода и таблица шире карточки
     прокручиваются внутри себя, а не растягивают тело рассуждения и всю ленту вбок. */
  .fold { display: grid; grid-template-rows: 1fr; grid-template-columns: minmax(0, 1fr); }
  /* clip, а не hidden: иначе тело прокручиваемо, и ссылка внутри уезжает из-под пальца посреди раскрытия. */
  .body { min-height: 0; overflow: clip; font-size: var(--fs-meta); }
  /* Окно растёт по содержимому до шести строк: короткая мысль начинается сразу под шапкой,
     без пустоты, а длинная прижимается к низу и срезает только ранние строки. */
  .window {
    display: flex;
    flex-direction: column;
    justify-content: flex-end;
    min-height: 0;
    max-height: calc(var(--fs-meta) * var(--lh-body) * 6);
    overflow: clip;
    padding-inline: var(--s4);
    color: var(--secondary);
    font-size: var(--fs-meta);
    line-height: var(--lh-body);
  }
  /* Тень сверху только у срезанного хвоста: пока все строки влезли, она не нужна. */
  .window[data-clipped] {
    -webkit-mask-image: linear-gradient(to bottom, transparent, currentColor var(--s10));
    mask-image: linear-gradient(to bottom, transparent, currentColor var(--s10));
  }
  /* Хвост прижат к низу: новые строки появляются внизу, старые уезжают вверх под градиент. */
  .tail { flex: none; min-width: 0; white-space: pre-wrap; overflow-wrap: anywhere; }
  /* Лёгкая разметка потока: знаки Markdown не видны, но текст не превращается в HTML. */
  .live-line[data-heading] { color: var(--text); font-weight: var(--weight-semibold); }
  .bold { color: var(--text); font-weight: var(--weight-semibold); }
  .code { font-family: var(--font-mono); color: var(--text); }
</style>
