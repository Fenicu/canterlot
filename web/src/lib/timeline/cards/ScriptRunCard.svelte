<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { CardProps } from './types';
  import type { ScriptData } from './defs/script';

  let { call, line, link, word, grows, quiet, env }: CardProps<ScriptData> = $props();
</script>

<!-- Скрипт Pi (codemode) без вызовов остаётся обычным блоком; с вызовами лента показывает их сами,
     а эту строку оставляет только на ошибку самого скрипта. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="детали">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
</CardShell>
