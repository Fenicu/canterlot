<script lang="ts">
  import { onMount } from 'svelte';
  import { useGoTrials } from '#lib/go/trials.svelte.js';
  import type { ListStore } from '#lib/stores/list.svelte.js';
  import { providerBilling, refreshProviderBilling } from '#lib/stores/providerBilling.svelte.js';
  import type { LimitThresholds, ProviderLimits } from '#lib/stores/limits.js';
  import LimitsCards from './LimitsCards.svelte';
  import LimitsIcons from './LimitsIcons.svelte';
  import LimitsLine from './LimitsLine.svelte';
  import LimitsWarnings from './LimitsWarnings.svelte';
  import type SubscriptionSheet from './SubscriptionSheet.svelte';
  import { loadLazy } from '#lib/pwa/lazy.js';
  import { limitDisplay, loadLimitDisplay } from './store.svelte.js';
  import { buildOverview, limitsSheet } from './subscriptions.js';
  import type { MachineCatalogSource } from './warnings.js';

  let {
    list,
    providers,
    now,
    thresholds,
    machines = []
  }: {
    list: Pick<ListStore, 'onLimitsHistoryChanged'>;
    providers: ProviderLimits[];
    now: number;
    thresholds: LimitThresholds;
    machines?: MachineCatalogSource[];
  } = $props();

  /** Ключ открытой пары; `all` — список всех подписок; пусто — лист закрыт. */
  let open = $state('');
  // Лист подробностей нужен только после клика: входной экран не держит его в себе.
  let Sheet = $state<typeof SubscriptionSheet | null>(null);

  const trials = useGoTrials(() =>
    limitDisplay.loaded && limitDisplay.display.view !== 'hidden' && !limitDisplay.display.hidden.includes('opencode')
      ? list : null);
  const view = $derived(buildOverview({
    registry: limitDisplay.registry,
    limits: providers,
    trials: trials.accounts,
    billing: providerBilling.view,
    thresholds,
    display: limitDisplay.display,
    now,
    machines
  }));
  const detailed = $derived(view.main.filter((pair) => pair.subscription || pair.reloadMessage));
  const legacy = $derived(view.main.filter((pair) => !pair.subscription && !pair.reloadMessage));
  const kind = $derived(limitDisplay.display.view);
  const sheet = $derived(limitsSheet(view, open));
  function show(key: string) {
    open = key;
    if (!Sheet) void loadLazy(() => import('./SubscriptionSheet.svelte'), (value) => { Sheet = value; });
  }

  onMount(() => { void loadLimitDisplay(); });
  // Дни до оплаты хаб считает на момент ответа: кэш обновляется раз в час по ходу `now`.
  $effect(() => { void refreshProviderBilling(now); });
</script>

<!-- До первого ответа о настройке вид неизвестен: чужой вид не мелькает. -->
{#if limitDisplay.loaded && kind !== 'hidden'}
  {#if view.warnings.length}
    <LimitsWarnings warnings={view.warnings} onopen={() => show('all')} />
  {/if}
  {#if kind !== 'cards' && detailed.length}
    <LimitsCards pairs={detailed} orphans={[]} onopen={show} />
  {/if}
  {#if kind === 'line'}
    {#if view.summary}<LimitsLine pairs={legacy} summary={view.summary} onopen={() => show('all')} />{/if}
  {:else if kind === 'cards'}
    {#if view.main.length || view.orphanNotes.length}<LimitsCards pairs={view.main} orphans={view.orphanNotes.slice(0, 1)} onopen={show} />{/if}
  {:else if legacy.length || view.note || view.warnings.length}
    <LimitsIcons pairs={legacy} note={view.note} onopen={show} />
  {/if}
  {#if open && Sheet && (sheet.pairs.length || sheet.warnings.length)}
    <Sheet {...sheet} onclose={() => { open = ''; }} />
  {/if}
{/if}
