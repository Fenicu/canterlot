<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import type { GoAccountView } from './types.js';

  let { account, now }: { account: GoAccountView; now: number } = $props();
  const labels = [['five_hour', '5 часов'], ['weekly', 'Неделя'], ['monthly', 'Месяц']] as const;
</script>

{#if account.lifecycle.mode === 'legacy' && account.evidence === 'trial' && account.windows}
  <section data-go-trial={account.account} aria-label={`Пробный остаток Go · ${account.account}`}>
    <strong>Осталось по пробному замеру</strong>
    {#each labels as [key, label] (key)}
      {@const reading = account.windows[key]}
      {@const reset = Date.parse(reading?.resets_at ?? '')}
      <div>
        <span>{label}</span>
        <b>{reading ? (1000 - reading.used_permille) / 10 + '%' : '—'}</b>
        <span class="detail">
          {#if reading?.status === 'rate_limited'}<span class="warning">Лимит исчерпан</span>{/if}
          {#if Number.isFinite(reset)}
            {reset > now ? 'Сброс' : 'Срок сброса прошёл'} {fmt.whenTime(reset, now)}
          {/if}
        </span>
      </div>
    {/each}
  </section>
{/if}

<style>
  section { display: grid; gap: var(--s2); font-size: var(--fs-meta); }
  div { display: grid; grid-template-columns: 1fr 1fr 2fr; gap: var(--s2); }
  b { font-variant-numeric: tabular-nums; }
  .detail { color: var(--secondary); text-align: end; }
  .warning { display: block; color: var(--warning); }
</style>
