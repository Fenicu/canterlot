<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import CodeLines from './CodeLines.svelte';
  import ToolOutput from '#lib/timeline/ToolOutput.svelte';
  import type { CardProps } from './types';
  import { lookupPreview, type ScriptData } from './defs/script';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<ScriptData> = $props();
  const SEP = ' · ';
  const lookup = $derived(data.lookup);
  const preview = $derived(lookupPreview(lookup?.names ?? []));
  const bounded = $derived(preview.hidden > 0 || preview.items.some((item) => item.text !== item.full));
  const rows = $derived(lookup ? lookup.code.split('\n').map((text) => ({ text })) : []);
  const storedRows = $derived(data.stored ? data.stored.code.split('\n').map((text) => ({ text })) : []);
</script>

<!-- Скрипт Pi (codemode): чистый поиск инструментов показывает имена компактно, а код и ответ
     держит в раскрытии; с вызовами лента показывает их сами, а эту строку оставляет на ошибку. -->
{#if lookup}
  <CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="код и ответ">
    {#snippet head()}<CardLine {line} {link} />{/snippet}
    <p class="names" data-role="script-lookups">{#each preview.items as item, index (index)}{#if index > 0}<span class="sep">{SEP}</span>{/if}<span class="name" title={item.full} data-cut={item.text !== item.full ? '' : undefined}>{item.text}</span>{/each}{#if preview.hidden > 0}<span class="sep">{SEP}</span><span class="more" data-role="script-lookups-more">и ещё {preview.hidden}</span>{/if}</p>
    {#snippet fold()}
      <CodeLines lines={rows} lang="javascript" label="Скрипт" />
      {#if call.result}
        <ToolOutput block={call.result} caption="Ответ" running={call.state === 'running'} load={env.load} />
      {:else if call.state === 'running'}
        <p class="note">Ответ ещё не пришёл</p>
      {/if}
      {#if bounded}
        <ul class="all" data-role="script-lookup-all" aria-label="Инструменты">{#each lookup.names as name, index (index)}<li>{name}</li>{/each}</ul>
      {/if}
    {/snippet}
  </CardShell>
{:else if data.stored}
  <CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="код и ответ">
    {#snippet head()}<CardLine {line} {link} />{/snippet}
    {#snippet fold()}
      <CodeLines lines={storedRows} lang="javascript" label="Скрипт" />
      {#if call.result}
        <ToolOutput block={call.result} caption="Ответ" running={call.state === 'running'} load={env.load} />
      {:else if call.state === 'running'}
        <p class="note">Ответ ещё не пришёл</p>
      {/if}
    {/snippet}
  </CardShell>
{:else}
  <CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="детали">
    {#snippet head()}<CardLine {line} {link} />{/snippet}
  </CardShell>
{/if}

<style>
  .names { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) 0; min-width: 0; margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .name { min-width: 0; overflow-wrap: anywhere; }
  .sep { color: var(--muted); white-space: pre; }
  .more { color: var(--muted); white-space: pre; }
  .all { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); padding: var(--s0); color: var(--secondary); font-size: var(--fs-sm); list-style: none; overflow-wrap: anywhere; }
  .all li { min-width: 0; overflow-wrap: anywhere; }
  .note { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
</style>
