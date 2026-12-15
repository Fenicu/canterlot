<script lang="ts">
  import Icon from './Icon.svelte';
  import { motionInView } from './in-view';

  let { tool = false }: { tool?: boolean } = $props();
  // След пера — траектория движения, общая для подложки, чернил и кончика.
  const stroke = 'M1.5 11 C5 9 8 1 9 2.5 S4 16 7.5 13 S14 4 13 8 S11 14 14 12 L18.5 8';
</script>

<span class="write" use:motionInView aria-hidden="true">
  {#if tool}
    <span class="wrench-mark"><Icon name="wrench" /></span>
  {:else}
    <svg viewBox="0 0 20 16" focusable="false">
      <path d={stroke} class="trace" />
      <path d={stroke} class="ink" pathLength="100" />
      <path d={stroke} class="tip" pathLength="100" />
    </svg>
  {/if}
</span>

<style>
  .write {
    flex: none;
    display: inline-grid;
    place-items: center;
    width: var(--work-write-width);
    height: var(--icon-small);
    color: var(--accent-link);
    pointer-events: none;
  }
  svg { display: block; width: 100%; fill: none; stroke: currentColor; stroke-width: var(--focus-width); }
  .trace { opacity: var(--opacity-stage-halo); }
  /* До первой отметки видимости остаётся только подложка, без вспышки целого штриха. */
  .write:not(:global([data-in-view])) .ink { opacity: 0; }
  .tip { opacity: 0; stroke-width: calc(var(--focus-width) * 1.5); stroke-dasharray: 1 110; }
  .wrench-mark { transform-origin: 30% 70%; }
  .wrench-mark :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  .write:global([data-in-view]) .wrench-mark { animation: tighten var(--duration-work-write) var(--ease-ink) infinite; }
  .write:global([data-in-view]) .ink, .write:global([data-in-view]) .tip {
    animation: write var(--duration-work-write) var(--ease-work-write) infinite;
  }
  .write:global([data-in-view]) .ink { stroke-dasharray: 100 110; }
  .write:global([data-in-view]) .tip { animation-name: nib; }
  .write:global([data-in-view]) :is(.ink, .tip, .wrench-mark) { animation-play-state: var(--loop-state, running); }
  /* Кончик и чернила проходят один и тот же путь; след виден и между росчерками. */
  @keyframes write {
    from { stroke-dashoffset: 100; }
    60%, 73% { stroke-dashoffset: 0; }
    97%, to { stroke-dashoffset: -105; }
  }
  @keyframes nib {
    from { stroke-dashoffset: 0; opacity: 0; }
    60% { stroke-dashoffset: -100; opacity: 1; }
    72%, to { stroke-dashoffset: -100; opacity: 0; }
  }
  @keyframes tighten {
    0%, 74%, 100% { transform: none; }
    22% { transform: rotate(-26deg); }
    40% { transform: rotate(8deg); }
    56% { transform: rotate(-12deg); }
  }
  :global([data-stale]) .write { color: var(--muted); }
  :global([data-stale]) .write:global([data-in-view]) :is(.ink, .tip, .wrench-mark) { animation: none; }
</style>
