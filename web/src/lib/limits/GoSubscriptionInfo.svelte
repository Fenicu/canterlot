<script lang="ts">
  import type { GoSubscriptionView } from './goSubscription.js';

  let { details, compact = false, showHarnesses = true }: {
    details: GoSubscriptionView;
    compact?: boolean;
    showHarnesses?: boolean;
  } = $props();
</script>

<span class="reading" class:compact>
  {#if showHarnesses && details.harnesses.length}<span>{details.harnesses.join(' · ')}</span>{/if}
  {#if details.pending}<span>Обновляем показания…</span>{/if}
  {#if details.unavailable}
    <span class="failure">Источник лимитов недоступен</span>
  {:else if !compact && details.source}
    <span>{details.source}</span>
  {/if}
  {#if details.failure}<span class="failure">{details.failure}</span>{/if}
  {#if details.observed}
    <span>{details.retained ? 'Сохранён последний замер' : compact ? 'Замер' : 'Последний замер'} · {details.observed}</span>
  {:else if !details.pending && !details.failure && !details.unavailable}
    <span>Замеров пока нет</span>
  {/if}
  {#if !compact}<span>Доступ к запуску проверяется отдельно.</span>{/if}
</span>

<style>
  .reading { display: grid; gap: var(--s1); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .compact { margin-top: auto; padding-top: var(--s2); }
  .failure { color: var(--warning); }
</style>
