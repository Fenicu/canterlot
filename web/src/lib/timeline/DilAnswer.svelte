<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { edgeFade } from '#lib/render/edgeFade.js';
  import { highlightWithin } from '#lib/render/highlight.js';
  import { mermaidWithin } from '#lib/render/mermaidBlock.js';
  import Html from '#lib/render/Html.svelte';
  import { tryDilDocument, type DilDocument, type DilRejectReason } from '#lib/render/dil/index.js';
  import { hasDilCandidate } from '#lib/render/dil/parser.js';
  import DilCardView from '#lib/render/dil/DilCardView.svelte';
  import { liveArrival } from '#lib/timeline/arrival.js';
  import { dilSession } from '#lib/timeline/dilContext.js';
  import { dilBlockEligible } from '#lib/timeline/dilGate.js';
  import { theme } from '#lib/theme.js';
  import type { BlockModel } from '#lib/stores/blocks.js';
  import type { InlineProjection } from '#lib/composer/inlineSuggestion.js';
  import TextBlock from '#lib/timeline/TextBlock.svelte';

  let {
    block,
    contextOk = false,
    suggestion = null,
    hideSuggestion = false
  }: {
    block: BlockModel;
    /** Контекст ставит Timeline: только основная лента нормального чата, без ветки, подачи и боковой копии. */
    contextOk?: boolean;
    /** Проверенная историческая фраза закрытого ответа: показывается отдельной подписью. */
    suggestion?: InlineProjection | null;
    /** Композер уже показывает эту фразу у поля: историческая подпись не дублируется. */
    hideSuggestion?: boolean;
  } = $props();

  // Сеанс ставит экран открытого чата; поток и чужие экраны его не получают и остаются предпросмотром.
  const session = dilSession();
  const arrival = liveArrival();
  // Служебная строка снята только после проверки ответа хаба и настоящего разбора;
  // ревизия блока сверяется ещё раз, чтобы старый ответ не описывал новый текст.
  const shownSuggestion = $derived(
    suggestion && block.state === 'final' && suggestion.rev === block.rev ? suggestion : null
  );
  const text = $derived(shownSuggestion ? shownSuggestion.display : block.text);

  /** Разбор потока не чаще этого интервала: дельты объединяются, а не разбираются по одной. */
  const STREAM_PARSE_MS = 200;

  /**
   * Допуск к карточкам определяется происхождением и контекстом, а не разметкой:
   * явный признак основного текста, видимый верхний текст главного агента без
   * промежуточного состояния, пропуска, отсечения и отката.
   */
  function eligibleNow(): boolean {
    return dilBlockEligible(block, contextOk);
  }

  const eligible = $derived(eligibleNow());
  const themeKey = $derived(`${theme.effective}:${theme.palette}`);

  const LONG_LITERAL_CHARS = 600;
  const LITERAL_REASONS: Readonly<Record<DilRejectReason, string>> = {
    'too-many-cards': 'Слишком много карточек в ответе',
    'too-many-nodes': 'Слишком много элементов в карточке',
    'too-deep': 'Слишком глубокая вложенность',
    'too-many-attributes': 'Слишком много атрибутов',
    'too-many-fields': 'Слишком много полей',
    'too-many-points': 'Слишком много точек в схеме',
    'unknown-tag': 'Неизвестный элемент карточки',
    'unknown-attribute': 'Неизвестный атрибут карточки',
    'invalid-attribute': 'Недопустимое значение атрибута',
    'duplicate-attribute': 'Повторяющийся атрибут',
    'duplicate-name': 'Повторяющееся имя поля',
    'duplicate-value': 'Повторяющееся значение выбора',
    'unknown-condition': 'Неподдерживаемое условие',
    'invalid-declaration': 'Не удалось разобрать объявление формы',
    'invalid-tree': 'Нарушена структура карточки',
    unclosed: 'Карточка не закрыта',
    unexpected: 'Не удалось разобрать участок карточки',
    'compatibility-control': 'Совместимый синтаксис не поддерживается в формах и условиях',
    'incomplete-diagram': 'В схеме не хватает обязательных размеров или точек'
  };
  const AMBIGUOUS_LITERAL_REASONS = new Set<DilRejectReason>([
    'too-many-cards',
    'unclosed',
    'unexpected'
  ]);

  const CARD_ROOT_RE = /^<(box|row|col|grid)(?=[\s>/])/;

  function isClosedStandaloneCardSource(source: string): boolean {
    const trimmed = source.trim();
    const match = CARD_ROOT_RE.exec(trimmed);
    if (!match) return false;
    const close = `</${match[1]!}>`;
    return trimmed.endsWith(close) && trimmed.indexOf(close) === trimmed.length - close.length;
  }

  function boundedLiteralPreview(reason: DilRejectReason, source: string): boolean {
    return (
      source.length > LONG_LITERAL_CHARS &&
      !AMBIGUOUS_LITERAL_REASONS.has(reason) &&
      isClosedStandaloneCardSource(source)
    );
  }

  // Первый разбор — синхронно при появлении: уже готовый ответ не мигает обычным Markdown.
  let doc = $state<DilDocument | null>(
    untrack(() => (eligibleNow() ? tryDilDocument(text, block.state === 'final') : null))
  );
  let lastParseAt = Date.now();
  let timer: ReturnType<typeof setTimeout> | null = null;
  let destroyed = false;
  // Просмотренный кандидатами хвост потока: обычная проза проверяется только по новому суффиксу.
  let prevText = untrack(() => text);
  let scannedUpTo = prevText.length;
  let prevEligible = untrack(() => eligibleNow());
  // Ключ раскрытия — блок, смещение и точный текст именно этой карточки или участка:
  // замена документа с другим источником на том же месте состояние не переносит.
  const openSources = new SvelteSet<string>();
  const openLiterals = new SvelteSet<string>();

  function toggleKey(set: SvelteSet<string>, key: string): void {
    if (set.has(key)) set.delete(key);
    else set.add(key);
  }

  function pruneDisclosures(current: DilDocument | null): void {
    const valid: string[] = [];
    if (current) {
      for (const part of current.parts) {
        if (part.kind !== 'card' && part.kind !== 'literal') continue;
        const src = current.source.slice(part.start, part.end);
        valid.push(`${block.id}\u0000${part.start}\u0000${src}`);
      }
    }
    for (const key of [...openSources]) {
      if (!valid.includes(key)) openSources.delete(key);
    }
    for (const key of [...openLiterals]) {
      if (!valid.includes(key)) openLiterals.delete(key);
    }
  }

  function clearDisclosures(): void {
    openSources.clear();
    openLiterals.clear();
  }

  function cancelTimer(): void {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  $effect(() => {
    const ok = eligibleNow();
    const currentText = text;
    const state = block.state;
    void block.rev;
    if (!ok) {
      // Потеря доверия (откат, пробел, отсечение, смена контекста) отзывает
      // локальное состояние блока, даже если строка затем виртуализируется.
      prevEligible = false;
      if (session) untrack(() => session.revokeBlock(block.id));
      cancelTimer();
      doc = null;
      untrack(() => clearDisclosures());
      return;
    }
    const recovered = !prevEligible;
    prevEligible = true;
    if (state === 'final') {
      // Канонический снимок разбирается сразу — даже той же длины, что промежуточный.
      cancelTimer();
      const parsed = tryDilDocument(currentText, true);
      doc = parsed;
      // Финал: удержанное состояние сверяется с текущим разбором блока сразу —
      // исчезнувшие и переехавшие карточки своих правок и предпросмотров не сохраняют.
      if (session) {
        const current = new Set(
          parsed
            ? parsed.parts
                .filter((part) => part.kind === 'card')
                .map((part) => session.keyFor(block.id, part.start, parsed.source.slice(part.start, part.end)))
            : []
        );
        untrack(() => session.reconcileBlock(block.id, current));
      }
      untrack(() => pruneDisclosures(parsed));
      lastParseAt = Date.now();
      prevText = currentText;
      scannedUpTo = currentText.length;
      return;
    }
    // Поток после финала: прежнее согласие и правки отзываются в момент перехода,
    // даже пока снимок карточки ещё не пересобран.
    if (session) untrack(() => session.revokeBlock(block.id));
    if (recovered) {
      // Возврат доверия при том же длинном тексте: сбрасываем просмотренный суффикс
      // и один раз оцениваем текущее содержимое заново.
      cancelTimer();
      prevText = currentText;
      scannedUpTo = currentText.length;
      doc = hasDilCandidate(currentText) ? tryDilDocument(currentText, false) : null;
      untrack(() => pruneDisclosures(doc));
      lastParseAt = Date.now();
      return;
    }
    // Поток: кандидата ищем только в новом суффиксе (с заходом на границу дельт),
    // обычного текста разбора не навязываем вовсе.
    const appended = currentText.startsWith(prevText);
    if (!appended) {
      // Замена снимка: старый таймер и раскрытия к новому тексту не относятся.
      cancelTimer();
      untrack(() => clearDisclosures());
    }
    const from = appended ? Math.max(0, scannedUpTo - 8) : 0;
    const found = hasDilCandidate(currentText.slice(from));
    prevText = currentText;
    scannedUpTo = currentText.length;
    if (!appended && !found) {
      // Замена снимка убрала кандидата: прежний документ больше не описывает текст.
      cancelTimer();
      doc = null;
      return;
    }
    if (found && doc === null) {
      // Первая встреча кандидата: разбираем сейчас, иначе TextBlock успеет показать сырые теги;
      // дальнейшие обновления идут укрупнённо ниже.
      cancelTimer();
      doc = tryDilDocument(currentText, false);
      untrack(() => pruneDisclosures(doc));
      lastParseAt = Date.now();
      return;
    }
    if (!found && doc === null) return;
    if (timer !== null) return;
    const delay = Math.max(0, STREAM_PARSE_MS - (Date.now() - lastParseAt));
    timer = setTimeout(() => {
      timer = null;
      if (destroyed) return;
      untrack(() => {
        // Отложенный разбор сверяется с текущим снимком: устаревший не публикуется.
        if (!eligibleNow() || block.state !== 'streaming') return;
        const current = text;
        doc = tryDilDocument(current, false);
        pruneDisclosures(doc);
        lastParseAt = Date.now();
        prevText = current;
        scannedUpTo = current.length;
      });
    }, delay);
  });

  onDestroy(() => {
    destroyed = true;
    cancelTimer();
  });

  function toggleSource(key: string): void {
    toggleKey(openSources, key);
  }

  function toggleLiteral(key: string): void {
    toggleKey(openLiterals, key);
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
  <TextBlock {block} text={text} />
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
        {@const src = doc.source.slice(part.start, part.end)}
        {@const srcKey = `${block.id}\u0000${part.start}\u0000${src}`}
        <div class="dil-part">
          <DilCardView
            card={part.card}
            session={doc.final && block.state === 'final' && session ? session : null}
            cardKey={doc.final && block.state === 'final' && session ? session.keyFor(block.id, part.start, src) : null}
            claim={() => arrival ? arrival.take(`dil:${block.id}:${part.start}`, () => arrival.freshBlock(block.id)) : false}
          />
          <button
            type="button"
            class="dil-source-toggle"
            aria-expanded={openSources.has(srcKey)}
            onclick={() => toggleSource(srcKey)}
          >Исходник</button>
          {#if openSources.has(srcKey)}
            <pre class="dil-source" data-dil="source"><code>{src}</code></pre>
          {/if}
        </div>
      {:else if part.kind === 'literal'}
        {@const src = doc.source.slice(part.start, part.end)}
        {@const srcKey = `${block.id}\u0000${part.start}\u0000${src}`}
        {@const bounded = boundedLiteralPreview(part.reason, src)}
        {@const expanded = openLiterals.has(srcKey)}
        <div class="dil-literal" data-dil="literal" data-reason={part.reason}>
          <p class="dil-literal-reason" data-dil="literal-reason">{LITERAL_REASONS[part.reason]}</p>
          {#if bounded}
            <!-- Длинный исходник прокручивается и должен листаться с клавиатуры. -->
            <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
            <div
              class="dil-literal-preview"
              class:expanded
              data-dil="literal-preview"
              role="region"
              aria-label="Исходник карточки"
              tabindex="0"
            >
              <pre><code>{src}</code></pre>
            </div>
            <button
              type="button"
              class="dil-literal-toggle"
              data-dil="literal-toggle"
              aria-expanded={expanded}
              onclick={() => toggleLiteral(srcKey)}
            >{expanded ? 'Свернуть исходник' : 'Показать весь исходник'}</button>
          {:else}
            <pre class="dil-literal-source" data-dil="literal-source"><code>{src}</code></pre>
          {/if}
        </div>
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

{#if shownSuggestion && !hideSuggestion}
  <aside class="next-suggestion" data-next-suggestion aria-label="Подсказка следующего сообщения">
    <p class="next-suggestion-caption">Следующее сообщение</p>
    <p class="next-suggestion-text" data-next-suggestion-text>{shownSuggestion.text}</p>
  </aside>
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
  .dil-source, .dil-literal-source, .dil-literal-preview pre {
    width: 100%;
    box-sizing: border-box;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .dil-literal {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
    max-width: 100%;
  }
  .dil-literal-reason {
    margin: 0;
    color: var(--muted);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
  .dil-literal-preview {
    width: 100%;
    max-width: 100%;
    max-height: var(--preview-height);
    overflow: auto;
    box-sizing: border-box;
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--code);
  }
  .dil-literal-preview.expanded { max-height: none; }
  .dil-literal-preview:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  .dil-literal-preview pre {
    margin: 0;
    background: var(--transparent);
  }
  .dil-literal-source { margin: 0; }
  .dil-literal-toggle {
    align-self: flex-start;
    min-height: var(--target);
    padding-inline: var(--s6);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--secondary);
    font: inherit;
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
    cursor: pointer;
  }
  .dil-literal-toggle:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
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
  /* Отделённая фраза — обычный неактивный текст: не ссылка, не разметка, не кнопка. */
  .next-suggestion {
    display: flex;
    flex-direction: column;
    gap: var(--s1);
    margin-top: var(--s4);
    padding: var(--s3) var(--s4);
    border-left: var(--hairline) solid var(--line);
    min-width: 0;
  }
  .next-suggestion-caption {
    margin: 0;
    color: var(--muted);
    font-size: var(--fs-sm);
  }
  .next-suggestion-text {
    margin: 0;
    color: var(--secondary);
    font-size: var(--fs-body);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
</style>
