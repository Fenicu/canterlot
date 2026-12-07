<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { SecretData } from './defs/secret';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<SecretData> = $props();
</script>

<!-- Запрос секрета: имя и зачем он нужен; значение хаб агенту не отдаёт и карточка его не показывает. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'}>
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  <p class="purpose" data-role="secret-purpose">{data.purpose || 'Назначение не указано'}</p>
</CardShell>

<style>
  .purpose { margin: var(--s0); color: var(--secondary); overflow-wrap: anywhere; }
</style>
