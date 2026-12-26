<script lang="ts">
  import type { GoSubscriptionView } from './goSubscription.js';

  let { details }: { details: GoSubscriptionView } = $props();
</script>

<span class="reading">
  {#if details.harnesses.length}<span>{details.harnesses.join(' · ')}</span>{/if}
  {#if details.pending}<span>Обновляем показания…</span>{/if}
  {#if details.source}<span>{details.source}</span>{/if}
  {#if details.failure}<span class="failure">{details.failure}</span>{/if}
  {#if details.observed}
    <span>{details.retained ? 'Сохранён последний замер' : 'Последний замер'} · {details.observed}</span>
  {/if}
</span>

<style>
  .reading { display: grid; gap: var(--s1); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .failure { color: var(--warning); }
</style>
