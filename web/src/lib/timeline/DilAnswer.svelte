<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { edgeFade } from '#lib/render/edgeFade.js';
  import { highlightWithin } from '#lib/render/highlight.js';
  import { mermaidWithin } from '#lib/render/mermaidBlock.js';
  import Html from '#lib/render/Html.svelte';
  import { tryDilDocument, type DilDocument } from '#lib/render/dil/index.js';
  import { hasDilCandidate } from '#lib/render/dil/parser.js';
  import DilCardView from '#lib/render/dil/DilCardView.svelte';
  import { dilSession } from '#lib/timeline/dilContext.js';
  import { theme } from '#lib/theme.js';
  import { isMainAgent } from '#lib/timeline/present.js';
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
    return (
      contextOk &&
      block.mainAssistantText === true &&
      block.kind === 'text' &&
      block.parentId === null &&
      isMainAgent(block.agent) &&
      !block.provisional &&
      !block.truncated &&
      !block.sawGap &&
      !block.revisionGap &&
      block.rewoundBy === null &&
      // Закрытый список: любое состояние кроме подтверждённого потока/финала карточку не показывает.
      (block.state === 'streaming' || block.state === 'final')
    );
  }

  const eligible = $derived(eligibleNow());
  const themeKey = $derived(`${theme.effective}:${theme.palette}`);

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
      if (session) untrack(() => session.revokeBlock(block.id));
      cancelTimer();
      doc = null;
      return;
    }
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
      lastParseAt = Date.now();
      prevText = currentText;
      scannedUpTo = currentText.length;
      return;
    }
    // Поток после финала: прежнее согласие и правки отзываются в момент перехода,
    // даже пока снимок карточки ещё не пересобран.
    if (session) untrack(() => session.revokeBlock(block.id));
    // Поток: кандидата ищем только в новом суффиксе (с заходом на границу дельт),
    // обычного текста разбора не навязываем вовсе.
    const appended = currentText.startsWith(prevText);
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

  // Ключ раскрытия — блок, смещение и точный текст именно этой карточки:
  // замена документа с другой карточкой на том же месте состояние молча не переносит.
  const openSources = new SvelteSet<string>();
  function toggleSource(key: string): void {
    if (openSources.has(key)) openSources.delete(key);
    else openSources.add(key);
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
