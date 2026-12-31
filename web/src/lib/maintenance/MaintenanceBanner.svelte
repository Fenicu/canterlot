<script lang="ts">
  import type { MaintenanceStore } from '#lib/stores/maintenance.svelte.js';
  import {
    MAINTENANCE_DRIFT_LINE,
    MAINTENANCE_KEEPS_WORKING,
    maintenanceNextAction,
    maintenanceQueueLine,
    maintenanceScopeLine,
    maintenanceStaleLine,
    maintenanceSummary,
    maintenanceTitle
  } from './status.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import Icon from '#lib/ui/Icon.svelte';

  let { store, context = 'chat' }: { store: MaintenanceStore; context?: 'chat' | 'list' } = $props();
  const headingId = $props.id();
  const status = $derived(store.active);
  const now = $derived.by(() => {
    void ticker.second;
    return store.now();
  });
  const stale = $derived(store.isStale(now));
</script>

{#if status}
  <section
    class="maintenance"
    data-maintenance-banner
    data-status={status.handoff_unknown ? 'check' : 'waiting'}
    data-context={context}
    data-stale={stale ? '' : undefined}
    role="status"
    aria-labelledby={headingId}
  >
    <div class="top">
      <span class="mark" aria-hidden="true"><Icon name={status.handoff_unknown ? 'warning' : 'info'} /></span>
      <div class="head">
        <h2 id={headingId}>{maintenanceTitle(status)}</h2>
        <p class="summary">{maintenanceSummary(status)}</p>
      </div>
    </div>
    {#if stale}
      <p class="stale" data-maintenance-stale>
        {maintenanceStaleLine(store.fetchedAt ?? now, now)}
      </p>
    {/if}
    <details class="details" data-maintenance-details>
      <summary>Подробности</summary>
      <div class="body">
        <p data-maintenance-scope>{maintenanceScopeLine(status)}</p>
        {#if status.scope_changed}
          <p data-maintenance-drift>{MAINTENANCE_DRIFT_LINE}</p>
        {/if}
        <p data-maintenance-queue>{maintenanceQueueLine(status)}</p>
        <p>{MAINTENANCE_KEEPS_WORKING}</p>
        <p>{maintenanceNextAction(status)}</p>
      </div>
    </details>
  </section>
{/if}

<style>
  .maintenance {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
    margin: var(--s0) var(--gutter) var(--s2);
    padding: var(--s4) var(--s6);
    border-radius: var(--radius-card);
    background: var(--warning-soft);
    color: var(--text);
    box-sizing: border-box;
  }
  .maintenance[data-status='check'] { background: var(--danger-soft); }
  .top { display: flex; align-items: flex-start; gap: var(--s4); min-width: 0; }
  .mark { flex: none; display: inline-flex; padding-block-start: var(--s1); color: var(--warning); }
  .maintenance[data-status='check'] .mark { color: var(--danger); }
  .head { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  h2 { margin: var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  .summary, .stale, .body p {
    margin: var(--s0);
    font-size: var(--fs-meta);
    overflow-wrap: anywhere;
  }
  .summary { color: var(--secondary); }
  .stale { color: var(--danger); font-weight: var(--weight-medium); }
  .details { min-width: 0; }
  .details summary {
    display: flex;
    align-items: center;
    min-height: var(--target);
    border-radius: var(--radius-sm);
    color: var(--accent-link);
    font-size: var(--fs-meta);
    overflow-wrap: anywhere;
    cursor: pointer;
  }
  .details summary:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
  .body { display: flex; flex-direction: column; gap: var(--s2); padding-block-end: var(--s2); color: var(--secondary); }
</style>
