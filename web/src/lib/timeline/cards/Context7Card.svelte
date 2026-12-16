<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import { CONTEXT7_MAX_EXAMPLES, CONTEXT7_MAX_SECTIONS, type DocsData } from './defs/tools';
  import { safeHttpUrl } from './safeUrl';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<DocsData> = $props();

  const examples = $derived(data.examples.slice(0, CONTEXT7_MAX_EXAMPLES));
  const sections = $derived(data.sections.slice(0, CONTEXT7_MAX_SECTIONS));
  const showExamples = $derived(data.examples.length > 0);
  const showVersion = $derived(Boolean(data.requestedVersion || data.servedVersion));
  const showCounts = $derived(data.snippetTotal !== null || (data.exampleTotal !== null && data.exampleTotal > 0));
  const showMeta = $derived(Boolean(data.reputation || data.benchmark));
  const external = (source: string): boolean => safeHttpUrl(source) !== '';
  const exampleNote = (example: DocsData['examples'][number]): string => {
    if (example.redacted && example.truncated) return 'Фрагмент сокращён и очищен; полный исходный текст — в раскрытии карточки.';
    if (example.redacted) return 'Фрагмент очищен; полный исходный текст — в раскрытии карточки.';
    return 'Фрагмент сокращён; полный исходный текст — в раскрытии карточки.';
  };
</script>

<!-- Документация Context7: кандидаты библиотеки, версии, разделы и ограниченный код; полный ответ — в раскрытии. -->
<!-- Внешние ссылки источников открываются в новой вкладке и приходят только как http(s). -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'}>
  {#snippet head()}<CardLine {line} {link} />{/snippet}

  {#if data.error}
    <p class="danger" data-role="context7-error">{data.error}</p>
  {/if}
  {#if data.incomplete}
    <p class="note" data-role="context7-incomplete">Ответ неполный: счётчики и фрагменты могут быть неточными.</p>
  {/if}

  {#if data.candidates.length > 0}
    <ul class="cards" data-role="context7-candidates">
      {#each data.candidates as candidate, index (index)}
        <li class="card" data-role="context7-candidate">
          <div class="head">
            {#if candidate.title}<span class="title" data-role="context7-candidate-title">{candidate.title}</span>{/if}
            {#if candidate.id}<code class="id" data-role="context7-candidate-id">{candidate.id}</code>{/if}
          </div>
          {#if candidate.description}<p class="description">{candidate.description}</p>{/if}
          <p class="facts" data-role="context7-candidate-facts">
            {#if candidate.snippets !== null}<span>сниппетов: {candidate.snippets}</span>{/if}
            {#if candidate.reputation}<span>репутация: {candidate.reputation}</span>{/if}
            {#if candidate.benchmark}<span>бенчмарк: {candidate.benchmark}</span>{/if}
            {#if candidate.relevance}<span>релевантность: {candidate.relevance}</span>{/if}
            {#if candidate.rank}<span>место: {candidate.rank}</span>{/if}
          </p>
        </li>
      {/each}
    </ul>
  {/if}

  {#if showVersion}
    <p class="meta" data-role="context7-version">
      {#if data.requestedVersion}<span>запрошена версия {data.requestedVersion}</span>{/if}
      {#if data.requestedVersion && data.servedVersion}<span class="sep"> · </span>{/if}
      {#if data.servedVersion}<span>отдана версия {data.servedVersion}</span>{/if}
    </p>
  {/if}

  {#if showCounts || showMeta}
    <p class="meta" data-role="context7-meta">
      {#if data.snippetTotal !== null}<span data-role="context7-snippet-total">сниппетов в библиотеке: {data.snippetTotal}</span>{/if}
      {#if data.exampleTotal !== null && data.exampleTotal > 0}
        {#if data.snippetTotal !== null}<span class="sep"> · </span>{/if}
        <span data-role="context7-example-count">примеров в ответе: {data.exampleTotal}</span>
      {/if}
      {#if data.reputation}<span data-role="context7-reputation">репутация: {data.reputation}</span>{/if}
      {#if data.benchmark}<span data-role="context7-benchmark">бенчмарк: {data.benchmark}</span>{/if}
    </p>
  {/if}

  {#if sections.length > 0}
    <ul class="sections" data-role="context7-sections">
      {#each sections as section, index (index)}
        <li data-role="context7-section"><span data-role="context7-section-title">{section.title}</span></li>
      {/each}
    </ul>
  {/if}

  {#if showExamples}
    <div class="examples" data-role="context7-examples">
      {#each examples as example, index (index)}
        <figure class="example" data-role="context7-example">
          <figcaption class="example-head">
            {#if example.lang}<span class="lang" data-role="context7-example-lang">{example.lang}</span>{/if}
            {#if example.source}
              <span class="source" data-role="context7-example-source">
                {#if external(example.source)}
                  <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
                  <a href={safeHttpUrl(example.source)} target="_blank" rel="noopener noreferrer">{example.source}</a>
                {:else}{example.source}{/if}
              </span>
            {/if}
          </figcaption>
          <pre class="code" data-role="context7-example-code"><code>{example.code}</code></pre>
          {#if example.redacted || example.truncated}
            <p class="note" data-role="context7-example-note">{exampleNote(example)}</p>
          {/if}
        </figure>
      {/each}
      {#if data.exampleTotal !== null && data.exampleTotal > examples.length}
        <p class="note" data-role="context7-more-examples">ещё {data.exampleTotal - examples.length} в полном ответе</p>
      {/if}
    </div>
  {/if}
</CardShell>

<style>
  p { margin: var(--s0); }
  .danger { color: var(--danger); overflow-wrap: anywhere; }
  .cards, .sections { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding: var(--s0); list-style: none; min-width: 0; }
  .card { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; padding: var(--s3) var(--s4); border-radius: var(--radius-sm); background: var(--surface); }
  .head { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s2) var(--s3); min-width: 0; }
  .title { color: var(--text); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .id { min-width: 0; color: var(--accent-link); font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .description { color: var(--secondary); overflow-wrap: anywhere; }
  .facts, .meta { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s3); min-width: 0; color: var(--secondary); font-size: var(--fs-sm); }
  .facts span, .meta span { overflow-wrap: anywhere; }
  .sep { color: var(--muted); }
  .sections { gap: var(--s1); color: var(--secondary); }
  .sections li { min-width: 0; overflow-wrap: anywhere; }
  .examples { display: flex; flex-direction: column; gap: var(--s3); min-width: 0; }
  .example { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); }
  .example-head { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; color: var(--secondary); font-size: var(--fs-sm); }
  .lang { color: var(--muted); font-family: var(--font-mono); }
  .source { min-width: 0; overflow-wrap: anywhere; }
  .source a { color: var(--accent-link); text-decoration: none; }
  .source a:hover, .source a:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
  .code { min-width: 0; max-width: 100%; margin: var(--s0); padding: var(--s4); overflow-x: auto; border-radius: var(--radius-sm); background: var(--code); color: var(--text); font-family: var(--font-mono); font-size: var(--fs-sm); line-height: var(--lh-code); white-space: pre; }
  .code code { font: inherit; }
  .note { color: var(--secondary); font-size: var(--fs-sm); }
</style>
