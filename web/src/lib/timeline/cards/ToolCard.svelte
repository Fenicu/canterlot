<script lang="ts">
  import { untrack } from 'svelte';
  import type { BackgroundFact } from '#lib/stores/background.svelte.js';
  import type { BlockModel, BlockPage } from '#lib/stores/blocks.js';
  import { liveArrival } from '#lib/timeline/arrival.js';
  import type { FeedFolds } from '#lib/timeline/folds.js';
  import { scriptCalls, type BlockLinks } from '#lib/timeline/rows.js';
  import ToolBlock from '#lib/timeline/ToolBlock.svelte';
  import { cardCall } from './call';
  import { feedCards } from './context';
  import { callTextWhole } from './defs/shell';
  import { resolveCard, cardMedia, cardResultMedia } from './registry';
  import type { CardEnv } from './types';
  import { str } from './json';

  let {
    block,
    result = null,
    background = null,
    working = false,
    now,
    open,
    onToggle,
    load,
    links,
    folds,
    conversationId
  }: {
    block: BlockModel;
    result?: BlockModel | null;
    background?: BackgroundFact | null;
    working?: boolean;
    now: number;
    open: boolean;
    onToggle: () => void;
    load: (blockId: string, offset: number) => Promise<BlockPage>;
    links: BlockLinks;
    folds: FeedFolds;
    conversationId: string;
  } = $props();

  const feed = feedCards();
  const arrival = liveArrival();
  const call = $derived(
    cardCall(block, result, {
      working,
      background,
      root: feed.root,
      harness: feed.harness,
      conversationId,
      session: feed.session,
      events: feed.events,
      previous: () => feed.previous(block),
      planBefore: (number) => feed.planBefore?.(block, number) ?? null,
      memorySubject: (id) => feed.memorySubject?.(block, id) ?? null,
      carrier: links.carrier(block.id),
      nested: scriptCalls(block, links).length
    })
  );
  // Блок с медиа показывает обычный инструмент: картинка не должна тонуть в бледной строке свёртки.
  // У Pi картинка лежит на блоке результата, у остальных — на вызове; учитываем оба места.
  // Исключение — карточка, которая показывает медиа сама (`media`/`resultMedia`), как «Картинка» или браузер.
  const callMedia = $derived(block.media.length > 0);
  const resultMedia = $derived((result?.media.length ?? 0) > 0);
  const card = $derived(
    block.kind === 'tool_call' &&
      (!callMedia || cardMedia(block)) &&
      (!resultMedia || cardMedia(block) || cardResultMedia(block))
      ? resolveCard(call, now)
      : null
  );
  // Команду этого вызова показывает открытая карточка разрешения: строка остаётся, команда уходит.
  // Начало, отданное историей, за команду не считаем: к разрешению оно не привязано.
  const requested = $derived(
    block.kind === 'tool_call' && callTextWhole(call) && feed.requestedCommands().has(str(call.input.command).trim())
  );
  // Растёт только карточка, пришедшая на глазах; прочитанная история стоит сразу.
  const grows = untrack(() => (card?.def.grows ? (arrival?.claimKey(`grow:${block.id}`, block.id) ?? false) : false));
  const env: CardEnv = $derived({ open, onToggle, load, now, working, links, background, conversationId, folds, icon: card?.icon ?? null, requested });
</script>

{#if card}
  <!-- Разметка приходит вместе со своими данными: пару «компонент — данные» собрал реестр. -->
  {@const Card = card.view.render}
  <!-- Сбой разметки карточки не оставляет пустого места: на его месте обычный блок инструмента. -->
  <svelte:boundary>
    <Card {call} data={card.view.data} line={card.line} link={card.link} word={card.word} {grows} quiet={card.def.quiet} {env} />
    {#snippet failed()}
      <ToolBlock {block} {result} {background} {working} {now} {load} {open} {onToggle} />
    {/snippet}
  </svelte:boundary>
{:else}
  <ToolBlock {block} {result} {background} {working} {now} {load} {open} {onToggle} />
{/if}
