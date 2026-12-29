<script lang="ts">
  import { blockEndLabel } from '#lib/format/labels.js';
  import { fmt } from '#lib/format/ru.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import { cacheHintText, costLine, costMoney } from '#lib/format/cost.js';
  import type { RunCost } from '#lib/stores/chat.svelte.js';
  import type { BlockModel, BlockPage } from '#lib/stores/blocks.js';
  import RequestCard from '#lib/requests/RequestCard.svelte';
  import type { TimelineEntry } from '#lib/stores/timeline.js';
  import type { FeedFolds } from '#lib/timeline/folds.js';
  import { agentTitle, cardLiveLine, handBackText, isMainAgent, type LiveTurnLine } from '#lib/timeline/present.js';
  import { liveLineQuiet } from '#lib/timeline/reasoning.js';
  import { apiErrorView } from '#lib/timeline/system.js';
  import { scriptCalls, shownInCard, type BlockLinks } from '#lib/timeline/rows.js';
  import { foldSteps, type CardItem } from '#lib/timeline/steps.js';
  import { toolError } from '#lib/timeline/present.js';
  import { toolId } from '#lib/timeline/cards/toolId.js';
  import LiveLine from '#lib/timeline/LiveLine.svelte';
  import type { InterruptControl } from '#lib/composer/interrupt.svelte.js';
  import type { LeaseWait } from '#lib/format/lease.js';
  import NoticeBlock from '#lib/timeline/NoticeBlock.svelte';
  import ReasoningBlock from '#lib/timeline/ReasoningBlock.svelte';
  import StepGroupRow from '#lib/timeline/StepGroupRow.svelte';
  import ToolCard from '#lib/timeline/cards/ToolCard.svelte';
  import { cardFold, cardLabel, cardNoise, cardYieldsToRequest } from '#lib/timeline/cards/registry.js';
  import TextBlock from '#lib/timeline/TextBlock.svelte';
  import DilAnswer from '#lib/timeline/DilAnswer.svelte';
  import type { InlineProjection } from '#lib/composer/inlineSuggestion.js';
  import IconButton from '#lib/ui/IconButton.svelte';
  import { timeTip } from '#lib/ui/time-tip.js';
  import type { ConversationBookmarks } from '#lib/bookmarks/store.svelte.js';
  import { bookmarkAnchor } from '#lib/bookmarks/model.js';

  let {
    cardKey,
    laneRoot,
    entries,
    folds,
    links,
    harness,
    activeRun = null,
    turnLine = null,
    settled = false,
    notLast = false,
    conversationId,
    now,
    onInfo,
    costs = null,
    load,
    interrupt = null,
    leaseWait = null,
    bookmarks = null,
    markable = true,
    dilEnabled = false,
    suggestions = null,
    liveSuggestionBlock = null
  }: {
    cardKey: string;
    laneRoot?: string;
    entries: TimelineEntry[];
    folds: FeedFolds;
    links: BlockLinks;
    harness?: { title?: string; provider?: string } | null;
    /** Ход, который идёт сейчас: вызов без результата в нём ещё работает. */
    activeRun?: string | null;
    /** Что агент делает сейчас по активности хаба; есть только у основной ленты, пока ход идёт. */
    turnLine?: LiveTurnLine | null;
    /** Ход идёт дальше в более поздней карточке (его разрезало сжатие): здесь живой строки нет. */
    settled?: boolean;
    notLast?: boolean;
    conversationId: string;
    now: number;
    onInfo?: (runId: string) => void;
    /** Расход ходов разговора: строка цены под законченным ответом. */
    costs?: ReadonlyMap<string, RunCost> | null;
    load: (blockId: string, offset: number) => Promise<BlockPage>;
    interrupt?: InterruptControl | null;
    /** Процесс текущего хода ждёт очереди тяжёлых задач машины. */
    leaseWait?: LeaseWait | null;
    /** Закладки открытого разговора: карточка держит одну отметку на верхнем блоке. */
    bookmarks?: ConversationBookmarks | null;
    markable?: boolean;
    /** Карточкам DIL разрешена только основная лента нормального чата; ставит Timeline, ветка запрещает сама. */
    dilEnabled?: boolean;
    /** Проверенные исторические подсказки по блоку. */
    suggestions?: ReadonlyMap<string, InlineProjection> | null;
    /** Блок, у которого композер уже показывает ту же фразу: подпись не дублируется. */
    liveSuggestionBlock?: string | null;
  } = $props();
  const today = $derived(ticker.day);

  const all = $derived(entries.flatMap((entry) => (entry.kind === 'block' ? [entry.block] : [])));  // Текст рассуждения читается здесь один раз: токен меняет строку только тогда, когда пустое рассуждение обретает текст.
  const hollow = $derived(entries.filter((entry) => entry.kind === 'block' && !shownInCard(entry.block)).map((entry) => entry.key).join(' '));
  const blocks = $derived.by(() => {
    const empty = new Set(hollow.split(' '));
    const list = entries.filter((entry) => !empty.has(entry.key));
    // Вопрос и ответ показывает его запрос, строка вызова их только повторяла бы.
    return list.filter((entry, index) => !(entry.kind === 'block' && cardYieldsToRequest(entry.block) && list[index + 1]?.kind === 'request'));
  });
  const head = $derived(all[0]);
  // Сведения хаб отдаёт по ходу; у карточки без хода (носитель файла прежних версий) их нет.
  const run = $derived(all.find((block) => block.inputCommandId)?.inputCommandId ?? null);
  const streaming = $derived(!settled && all.some((block) => block.state === 'streaming'));
  const active = $derived(all.findLast((block) => block.state === 'streaming'));
  const agent = $derived(agentTitle(head?.agent ?? '', harness));
  const working = $derived(!settled && activeRun !== null && head?.inputCommandId === activeRun);
  const live = $derived(working || streaming);
  // Чем агент занят сейчас: у карточки, которая держит ход, — по активности хаба, как в шапке.
  const line = $derived(cardLiveLine({ blocks: all, links, turn: working ? turnLine : null, lane: !!laneRoot, now }));
  const phase = $derived(line.phase);
  const cost = $derived(run && !live && !notLast ? costs?.get(run) : undefined);
  const costText = $derived(cost ? costLine(cost.usage, cost.limit) : '');
  // В подписи помещается сумма всех моделей. Неизвестная часть делает её нижней границей.
  const price = $derived.by(() => {
    if (!cost) return '';
    const known = cost.usage.filter(item => item.cost_micro_usd != null);
    const total = known.reduce((sum, item) => sum + (item.cost_micro_usd ?? 0), 0);
    const complete = known.length === cost.usage.length && known.every(item => item.cost_complete !== false);
    return costMoney(known.length ? total : null, complete);
  });
  const hintText = $derived(cost ? cacheHintText(cost.cache_hint) : null);
  // Рассуждение само показывает «Рассуждает» с часами: строка хода не повторяет текст, но остаётся с «Прервать».
  const ownReasoning = $derived(active?.kind === 'reasoning' && shownInCard(active));
  const quietLiveLine = $derived(liveLineQuiet(phase, ownReasoning));
  const report = (block: BlockModel) => block.parentId === laneRoot && block.kind === 'tool_result' && isMainAgent(block.agent);
  const scriptRunWithCalls = (block: BlockModel): boolean =>
    block.kind === 'tool_call' && toolId(block.toolName) === 'script.run' && scriptCalls(block, links).length > 0;
  // Итог ветки и скрипт со своими вызовами стоят на виду всегда; что свернуть в строку сводки, решает реестр (`cardNoise`).
  const fold = (list: TimelineEntry[]): CardItem[] =>
    foldSteps(list, { links, working, folds, stays: (block) => report(block) || scriptCalls(block, links).length > 0, noise: (block) => cardNoise(block, links.result(block.id)), label: cardLabel, fold: cardFold });
  const items = $derived(fold(blocks));
  const view = $derived(folds.view(cardKey, items, live));
  const topBlocks = $derived(all.filter((block) => block.parentId === null));
  const anchor = $derived(bookmarkAnchor(topBlocks));
  // Отмеченным карточка считается по любому верхнему блоку, а снимает все такие отметки.
  const markedIds = $derived(topBlocks.filter((block) => bookmarks?.has('block', block.id) ?? false).map((block) => block.id));
  const marked = $derived(markedIds.length > 0);
</script>

{#snippet entryRow(entry: TimelineEntry)}
  {#if entry.kind === 'request'}
    <RequestCard request={entry.request} onDecision={async () => undefined} {now} open={folds.isOpen(entry.key)} onToggle={() => folds.toggle(entry.key)} />
  {:else if entry.kind === 'block'}
    {@const block = entry.block}
    {#if laneRoot && report(block)}
      <section class="report">
        <h3>Итог</h3>
        <TextBlock block={{ id: block.id, text: handBackText(block.text), state: 'final' }} />
      </section>
    {:else if block.kind === 'tool_call' || block.kind === 'tool_result'}
      {@const nested = scriptCalls(block, links)}
      {#if scriptRunWithCalls(block)}
        <!-- Скрипт Pi с вызовами: действия стоят как обычные строки ленты, без обёртки скрипта.
             Сам скрипт возвращается только на свою ошибку — и после действий, не вместо них.
             Стопка держит зазор строк карточки: без него соседние плашки слипались. -->
        <div class="script-rows">
          {#each nested as entry (entry.key)}
            {@render itemRow({ kind: 'entry', key: entry.key, entry })}
          {/each}
          {#if toolError(block, links.result(block.id))}
            <ToolCard {block} result={links.result(block.id)} background={links.background(block.id)} {working} {now} {load} {links} {folds} {conversationId} open={folds.isOpen(block.id)} onToggle={() => folds.toggle(block.id)} />
          {/if}
        </div>
      {:else}
        <ToolCard {block} result={links.result(block.id)} background={links.background(block.id)} {working} {now} {load} {links} {folds} {conversationId} open={folds.isOpen(block.id)} onToggle={() => folds.toggle(block.id)} />
        {#if nested.length > 0}
          <div class="nested">
            {#each fold(nested) as item (item.key)}
              {@render itemRow(item)}
            {/each}
          </div>
        {/if}
      {/if}
    {:else if block.kind === 'warning' || block.kind === 'error'}
      {#if !apiErrorView(block, harness)}<NoticeBlock {block} />{/if}
    {:else if block.kind === 'reasoning'}
      <ReasoningBlock {block} {folds} {now} />
    {:else}
      {#if block.state === 'incomplete'}<p class="incomplete">Неполный ответ</p>{/if}
      <DilAnswer
        {block}
        contextOk={dilEnabled && !laneRoot}
        suggestion={suggestions?.get(block.id) ?? null}
        hideSuggestion={liveSuggestionBlock === block.id}
      />
      {#if block.state === 'incomplete' && block.incompleteReason}<p class="incomplete">{blockEndLabel(block.incompleteReason)}</p>{/if}
    {/if}
  {/if}
{/snippet}

{#snippet itemRow(item: CardItem)}
  <div class="entry" data-key={item.key}>
    {#if item.kind === 'group'}
      <StepGroupRow group={item} {folds} {now} row={entryRow} />
    {:else}
      {@render entryRow(item.entry)}
    {/if}
  </div>
{/snippet}

<article class="card">
  {#each view.shown as item (item.key)}
    {#if item.key === view.seam}
      <button type="button" class="more" onclick={() => folds.reveal(cardKey)}>Показать ещё {view.hidden} {fmt.plural(view.hidden, ['шаг', 'шага', 'шагов'])}</button>
    {/if}
    {@render itemRow(item)}
  {/each}
  {#if head}
    <footer class="byline" class:signature={!live} data-role="answer-footer">
      {#if live}
        <LiveLine inFooter {phase} tool={line.tool} startedAt={line.startedAt} {now} {interrupt} waiting={working ? leaseWait : null} quiet={quietLiveLine} />
      {:else}
        <strong>{agent}</strong>
        <time class="tap-target" datetime={new Date(head.createdAt).toISOString()} use:timeTip={head.createdAt}>{fmt.messageTime(head.createdAt, today)}</time>
        {#if costText && run}
          <button type="button" class="cost" data-role="run-cost" title={costText} aria-label={`Расход за ход ${price}. ${costText}`} onclick={() => onInfo?.(run)}>{price}</button>
        {/if}
      {/if}
      <div class="footer-actions">
        {#if anchor && markable}
          <IconButton
            icon="bookmark"
            solid={marked}
            pressed={marked}
            active={marked}
            inert={!bookmarks}
            label={marked ? 'Убрать из избранного' : 'В избранное'}
            onclick={() => {
              if (!bookmarks) return;
              if (marked) {
                for (const id of markedIds) void bookmarks.remove('block', id);
              } else if (anchor) {
                void bookmarks.toggle('block', anchor.id);
              }
            }}
          />
        {/if}
        {#if run}
          <IconButton icon="info" label="Сведения о ходе" onclick={() => onInfo?.(run)} />
        {/if}
      </div>
    </footer>
    {#if costText && hintText}
      <span class="hint" data-role="cache-hint">{hintText}</span>
    {/if}
  {/if}
</article>

<style>
  .card {
    background: var(--surface);
    border-radius: var(--radius-card);
    padding: var(--s3) var(--s6) var(--s6);
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
  }
  /* Высота кнопки (i) и без неё: футер карточки без хода не ниже остальных. */
  .byline { display: flex; justify-content: space-between; align-items: center; gap: var(--s2); margin-top: var(--s2); margin-right: calc(var(--s3) * -1); min-height: var(--target); }
  /* В ветке у подписи нет кнопок: пустая полоса высотой с кнопку делала карточку перегруженной снизу. */
  .byline:not(:has(.footer-actions > *)), .byline:not(:has(.footer-actions > *)) time { min-height: var(--s0); }
  /* Длинное имя может занять всю ширину. Кнопки остаются вместе у правого края. */
  .signature { flex-wrap: wrap; justify-content: flex-start; row-gap: var(--s0); overflow-wrap: anywhere; }
  .signature .footer-actions { margin-left: auto; }
  .signature time { display: inline-flex; align-items: center; justify-content: center; min-width: var(--target); min-height: var(--target); }
  strong { font-weight: var(--weight-semibold); }
  time { color: var(--time); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; }
  .footer-actions :global(button) { color: var(--secondary); }
  .cost { min-width: var(--target); background: none; max-width: 100%; min-height: var(--target); padding: var(--s0); text-align: left; color: var(--time); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; overflow-wrap: anywhere; }
  /* Подсказка о кеше: своя строка под цифрами, на узком экране обрезается многоточием, а не ломает строку. */
  .hint { color: var(--time); font-size: var(--fs-sm); max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .footer-actions { display: flex; align-items: center; gap: var(--s1); }
  .entry { min-width: 0; }
  /* Строки, расплющенные из скрипта Pi: тот же зазор, что у строк карточки, без своей плашки. */
  .script-rows { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  /* Вызовы скрипта: обычные карточки с отступом, чтобы было видно, где скрипт кончился. */
  .nested { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; margin-top: var(--s2); padding-left: var(--s4); }
  .entry:has(> :global(.text)) { margin-block: var(--s2); }
  .report { display: flex; flex-direction: column; gap: var(--s2); margin-top: var(--s2); }
  h3 { margin: var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .incomplete { margin: 0; color: var(--warning); font-size: var(--fs-sm); }
  .more { align-self: flex-start; min-height: var(--target); padding-inline: var(--s6); color: var(--accent-link); font-size: var(--fs-sm); }
  /* Под мышью строки карточки стоят вплотную: без своих плашек зазор между ними не нужен.
     Абзацы держат свои поля, чтобы не слипаться со строками, подпись ниже цели касания. */
  @media (hover: hover) and (pointer: fine) {
    .card { gap: var(--s0); }
    .script-rows { gap: var(--s0); }
    .nested { gap: var(--s0); margin-top: var(--s0); }
    .entry:has(> :global(.text)) { margin-block: var(--s3); }
    .byline { min-height: var(--row-footer); margin-top: var(--s0); }
    .footer-actions :global(button), .signature time, .cost { min-width: var(--row-footer); min-height: var(--row-footer); }
    .more { min-height: var(--row); }
  }
</style>
