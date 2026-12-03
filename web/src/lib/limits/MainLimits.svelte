<script lang="ts">
  import { onMount } from 'svelte';
  import { providerBilling, refreshProviderBilling } from '#lib/stores/providerBilling.svelte.js';
  import type { LimitThresholds, ProviderLimits } from '#lib/stores/limits.js';
  import LimitsCards from './LimitsCards.svelte';
  import LimitsIcons from './LimitsIcons.svelte';
  import LimitsLine from './LimitsLine.svelte';
  import SubscriptionSheet from './SubscriptionSheet.svelte';
  import { limitDisplay, loadLimitDisplay } from './store.svelte.js';
  import { buildOverview } from './subscriptions.js';

  let { providers, now, thresholds }: { providers: ProviderLimits[]; now: number; thresholds: LimitThresholds } = $props();

  /** Ключ открытой пары; `all` — список всех подписок; пусто — лист закрыт. */
  let open = $state('');

  const view = $derived(buildOverview({
    registry: limitDisplay.registry,
    limits: providers,
    billing: providerBilling.view,
    thresholds,
    display: limitDisplay.display,
    now
  }));
  const kind = $derived(limitDisplay.display.view);
  const sheetPairs = $derived(open === 'all' ? view.pairs : view.pairs.filter((pair) => pair.key === open));
  const show = (key: string) => { open = key; };

  onMount(() => { void loadLimitDisplay(); });
  // Дни до оплаты хаб считает на момент ответа: кэш обновляется раз в час по ходу `now`.
  $effect(() => { void refreshProviderBilling(now); });
</script>

<!-- До первого ответа о настройке вид неизвестен: чужой вид не мелькает. -->
{#if limitDisplay.loaded && kind !== 'hidden'}
  {#if kind === 'line'}
    {#if view.summary}<LimitsLine pairs={view.main} summary={view.summary} onopen={() => show('all')} />{/if}
  {:else if kind === 'cards'}
    {#if view.main.length || view.orphanNotes.length}<LimitsCards pairs={view.main} orphans={view.orphanNotes.slice(0, 1)} onopen={show} />{/if}
  {:else if view.main.length || view.note}
    <LimitsIcons pairs={view.main} note={view.note} onopen={show} />
  {/if}
  {#if open && sheetPairs.length}
    <SubscriptionSheet pairs={sheetPairs} single={open !== 'all'} updated={view.updated} updatedAt={view.updatedAt} onclose={() => { open = ''; }} />
  {/if}
{/if}
