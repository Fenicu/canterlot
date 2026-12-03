<script lang="ts">
  import Icon from '#lib/ui/Icon.svelte';
  import SubscriptionLogo from './SubscriptionLogo.svelte';
  import type { Pair, Summary } from './subscriptions.js';

  let { pairs, summary, onopen }: { pairs: Pair[]; summary: Summary; onopen: () => void } = $props();
  // Знак на подписку: две учётные записи не удваивают стопку.
  const logos = $derived(pairs.filter((pair, index) => pairs.findIndex((other) => other.id === pair.id) === index));
</script>

<button type="button" class="line" data-limits-view="line" data-tone={summary.tone} onclick={onopen}>
  {#if logos.length}
    <span class="logos" aria-hidden="true">{#each logos as pair (pair.id)}<span class="logo"><SubscriptionLogo vendor={pair.vendor} name={pair.name} size="small" /></span>{/each}</span>
  {/if}
  <span class="text">{summary.text}</span>
  <span class="chevron" aria-hidden="true"><Icon name="chevron" /></span>
</button>

<style>
  .line { display: flex; align-items: center; gap: var(--s6); width: calc(100% - var(--gutter) * 2); min-height: var(--target); margin: var(--s0) var(--gutter) var(--s3); padding: var(--s4) var(--s6); border: 0; border-radius: var(--radius-card); background: var(--surface); color: var(--secondary); font: inherit; font-size: var(--fs-meta); text-align: start; cursor: pointer; }
  .logos { display: flex; flex: none; padding-inline-start: var(--s4); }
  .logo { display: inline-flex; margin-inline-start: calc(var(--s4) * -1); }
  .text { flex: 1; min-width: 0; overflow-wrap: anywhere; line-height: var(--lh-tight); }
  [data-tone='warning'] .text { color: var(--warning); }
  [data-tone='danger'] .text { color: var(--danger); }
  .chevron { display: inline-flex; color: var(--muted); }
</style>
