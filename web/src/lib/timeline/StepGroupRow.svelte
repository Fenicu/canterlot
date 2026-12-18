<script lang="ts">
  import { untrack } from 'svelte';
  import { blockFold } from '#lib/ui/fold.js';
  import type { Snippet } from 'svelte';
  import { fmt } from '#lib/format/ru.js';
  import type { TimelineEntry } from '#lib/stores/timeline.js';
  import type { FeedFolds } from '#lib/timeline/folds.js';
  import { isMainAgent, liveElapsed, toolLabel, toolTitle } from '#lib/timeline/present.js';
  import StepHead from '#lib/timeline/StepHead.svelte';
  import { stepName, type StepGroup } from '#lib/timeline/steps.js';
  import { liveArrival } from '#lib/timeline/arrival.js';
  import { enterCard } from '#lib/timeline/cardEnter.js';
  import { feedCards } from '#lib/timeline/cards/context.js';
  import { browserCounts, browserHead, browserTally } from '#lib/timeline/cards/defs/browser.js';
  import { exploreCounts, exploreHead, exploreTally } from '#lib/timeline/cards/defs/explore.js';
  import { cardLabel } from '#lib/timeline/cards/registry.js';

  let { group, folds, row, now = 0 }: { group: StepGroup; folds: FeedFolds; row: Snippet<[TimelineEntry]>; now?: number } = $props();
  const feed = feedCards();
  const arrival = liveArrival();
  const enters = untrack(() => arrival?.claimGroup(group.key, group.entries) ?? false);
  const open = $derived(folds.isOpen(group.key));
  const view = $derived(open ? folds.view(group.key, group.entries, false) : null);
  const current = $derived(group.current);
  const blocks = $derived(group.entries.flatMap((entry) => (entry.kind === 'block' && entry.block.kind === 'tool_call' ? [entry.block] : [])));
  // Свой оркестратор говорит о себе в женском роде, делегат и субагент безлично.
  const voice = $derived(feed.root && isMainAgent(blocks[0]?.agent ?? '') ? ('she' as const) : ('neutral' as const));
  const explore = $derived(group.explore ? exploreCounts(blocks) : null);
  const browser = $derived(group.browser ? browserCounts(blocks) : null);
  const name = $derived(browser ? browserHead() : explore ? exploreHead({ running: current !== null, voice }) : group.label);
  // Пока вызов внутри идёт, строка называет его: имя шага и аргумент, как у его собственной строки.
  const doing = $derived(current ? [stepName(current, { label: cardLabel }), toolLabel(toolTitle(current)).text].filter(Boolean).join(' ') : '');
  const detail = $derived(doing || (browser ? browserTally(browser) : explore ? exploreTally(explore.files, explore.searches) : group.tally));
  const status = $derived.by(() => {
    if (current) return fmt.duration(liveElapsed(now - (current.startedAt ?? current.createdAt)));
    if (group.failed > 0) return `Ошибка ${group.failed}`;
    return group.elapsed >= 1000 ? fmt.durationCoarse(group.elapsed) : '';
  });
</script>

<div class="steps" data-role="step-group" data-family={browser ? 'browser' : group.explore ? 'explore' : undefined} data-open={open ? '' : undefined} use:enterCard={enters}>
  <div class="surface">
    <StepHead {name} {detail} {status} state={current ? 'running' : group.failed > 0 ? 'error' : 'done'} {open} ontoggle={() => folds.toggle(group.key)}>
      {#snippet badge()}
        {#if current}<span class="spin" data-role="step-spin" aria-hidden="true"></span>{/if}
      {/snippet}
    </StepHead>
  </div>
  {#if view}
    <div class="fold" transition:blockFold>
      <div class="rows">
        {#each view.shown as entry (entry.key)}
          {#if entry.key === view.seam}
            <button type="button" class="more" onclick={() => folds.reveal(group.key)}>Показать ещё {view.hidden} {fmt.plural(view.hidden, ['шаг', 'шага', 'шагов'])}</button>
          {/if}
          <div data-key={entry.key}>{@render row(entry)}</div>
        {/each}
      </div>
    </div>
  {/if}
</div>

<style>
  .steps { display: flex; flex-direction: column; min-width: 0; }
  .surface { border-radius: var(--radius-card); background: var(--raised); }
  .fold { display: grid; grid-template-rows: 1fr; }
  .rows { display: flex; flex-direction: column; gap: var(--s2); min-height: 0; min-width: 0; overflow: hidden; padding-top: var(--s2); }
  .rows > div { min-width: 0; }
  .more { align-self: flex-start; min-height: var(--target); padding-inline: var(--s6); color: var(--accent-link); font-size: var(--fs-sm); }
  .spin {
    flex: none;
    width: var(--s5);
    height: var(--s5);
    border: var(--s1) solid var(--accent-soft);
    border-top-color: var(--accent);
    border-radius: var(--radius-round);
    animation: spin var(--duration-stage-spin) var(--ease-stage-spin) infinite;
    animation-play-state: var(--loop-state, running);
  }
  :global([data-stale]) .spin { animation: none; border-color: var(--muted); }
  @keyframes spin { to { transform: rotate(1turn); } }
  /* Под мышью закрытая группа без плашки, шаги раскрытой стоят вплотную, как строки карточки. */
  @media (hover: hover) and (pointer: fine) {
    .steps:not([data-open]) .surface { background: var(--transparent); }
    .rows { gap: var(--s0); }
    .more { min-height: var(--row); }
  }
  @media (prefers-reduced-motion: reduce) {
    .spin { animation: none; }
  }
</style>
