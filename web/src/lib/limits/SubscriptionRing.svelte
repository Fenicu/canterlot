<script lang="ts">
  import Icon from '#lib/ui/Icon.svelte';
  import SubscriptionLogo from './SubscriptionLogo.svelte';
  import type { Pair } from './subscriptions.js';

  let { pair }: { pair: Pair } = $props();
  const fill = $derived(pair.tight?.meter.fill ?? 0);
</script>

<span class="ring" data-tone={pair.tone}>
  <svg viewBox="0 0 36 36" aria-hidden="true" focusable="false">
    <circle class="track" cx="18" cy="18" r="16.5" />
    {#if fill > 0}<circle class="value" cx="18" cy="18" r="16.5" pathLength="100" stroke-dasharray="{fill} 100" transform="rotate(-90 18 18)" />{/if}
  </svg>
  <SubscriptionLogo vendor={pair.vendor} name={pair.name} />
  {#if pair.status}<span class="badge status" data-status-tone={pair.status.tone} title="{pair.status.company}: {pair.status.text}"><svg viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M12 5v7" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" /><circle cx="12" cy="18.5" r="1.9" fill="currentColor" /></svg></span>{/if}
  {#if pair.reserve}<span class="badge reserve" title="Остаток недели в резерве"><Icon name="shield" /></span>{/if}
  {#if pair.estimated}<span class="badge estimated" title="Расход выведен из локальных журналов, а не получен от провайдера"><svg viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M5 9.25c2.33-2.5 4.67-2.5 7 0s4.67 2.5 7 0M5 14.75c2.33-2.5 4.67-2.5 7 0s4.67 2.5 7 0" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" /></svg></span>{/if}
</span>

<style>
  .ring { position: relative; display: inline-flex; align-items: center; justify-content: center; width: calc(var(--avatar) + var(--s6)); height: calc(var(--avatar) + var(--s6)); }
  .ring > svg { position: absolute; inset: 0; width: 100%; height: 100%; fill: none; stroke-width: 2; }
  .track { stroke: var(--line); }
  /* Здоровый остаток тихий, как у полосок: внимание достаётся тесному окну. */
  .value { stroke: var(--muted); stroke-linecap: round; }
  [data-tone='warning'] .value { stroke: var(--warning); }
  [data-tone='danger'] .value { stroke: var(--danger); }
  /* Метка лежит на кольце и на странице, близких к ней по тону: вырез цветом страницы отделяет
     её от кольца, а тонкая линия даёт границу и на светлой, и на тёмной странице. */
  .badge { position: absolute; display: inline-flex; align-items: center; justify-content: center; width: var(--icon-small); height: var(--icon-small); border-radius: var(--radius-round); background: var(--raised); box-shadow: 0 0 0 var(--s1) var(--bg), 0 0 0 calc(var(--s1) + var(--hairline)) var(--control-line); color: var(--text); }
  /* Знаки ! и ≈ — векторы в сетке 24: чернила обоих уже построены симметрично центру кружка,
     поэтому их ставит сам flex, без шрифтовых строк и ручных отступов. */
  .badge svg { display: block; flex: none; width: var(--s6); height: var(--s6); }
  .status { top: var(--s0); right: var(--s0); }
  .status[data-status-tone='warning'] { color: var(--warning); }
  .status[data-status-tone='danger'] { color: var(--danger); }
  .reserve { right: var(--s0); bottom: var(--s0); color: var(--warning); --icon: var(--s6); }
  .estimated { left: var(--s0); bottom: var(--s0); color: var(--muted); }
</style>
