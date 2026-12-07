<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import CodeLines from './CodeLines.svelte';
  import type { ExecuteData } from './defs/script';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<ExecuteData> = $props();
  const rows = $derived(data.code.split('\n').map((text) => ({ text })));
</script>

<!-- Скрипт OpenCode: строка молчит о подробностях, код открывается по шеврону. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="код">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#snippet fold()}
    <CodeLines lines={rows} lang="javascript" label="Скрипт" />
    {#if data.cut}<p class="cut">Код в истории оборван</p>{/if}
  {/snippet}
</CardShell>

<style>
  .cut { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); }
</style>
