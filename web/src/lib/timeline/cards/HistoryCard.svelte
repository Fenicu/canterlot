<script lang="ts">
  import { resolve } from '$app/paths';
  import { fmt } from '#lib/format/ru.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { HistoryData } from './defs/history';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<HistoryData> = $props();
</script>

<!-- Поиск по истории: строка называет запрос и число находок, раскрытие — сами находки со ссылкой в сессию. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="находки">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if data.error}<p class="danger" data-role="history-error">{data.error}</p>{/if}
  {#snippet fold()}
    {#if data.hits.length > 0}
      <ul class="rows" data-role="history-rows">
        {#each data.hits as hit, index (index)}
          <li>
            <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
            <a class="row" href={resolve(`/c/${hit.sessionId}` as '/')} data-history-row={hit.sessionId}>
              <span class="title">
                <span class="name">{hit.title}</span>
                {#if hit.archived}<span class="archived">в архиве</span>{/if}
                {#if hit.createdAt !== null}<span class="date">{fmt.shortDate(hit.createdAt)}</span>{/if}
              </span>
              {#if hit.snippet}<span class="snippet">{hit.snippet}</span>{/if}
            </a>
          </li>
        {/each}
      </ul>
    {:else}
      <p class="none">{data.error ? line : 'Совпадений нет'}</p>
    {/if}
  {/snippet}
</CardShell>

<style>
  .rows { display: flex; flex-direction: column; margin: var(--s0); padding: var(--s0); list-style: none; }
  .row { display: flex; flex-direction: column; justify-content: center; gap: var(--s1); min-height: var(--target); min-width: 0; padding-block: var(--s2); color: inherit; text-decoration: none; }
  .title { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s0) var(--s3); min-width: 0; }
  .name { min-width: 0; color: var(--text); overflow-wrap: anywhere; }
  .archived, .date { color: var(--muted); font-size: var(--fs-sm); white-space: nowrap; }
  .snippet { min-width: 0; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .row:hover .name, .row:focus-visible .name { text-decoration: underline; text-underline-offset: var(--s1); }
  .none { margin: var(--s0); color: var(--muted); }
  .danger { margin: var(--s0); color: var(--danger); overflow-wrap: anywhere; }
</style>
