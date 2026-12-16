<script lang="ts">
  import { resolve } from '$app/paths';
  import { isTerminal, jobHref } from '#lib/jobs/model.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import CodeLines from './CodeLines.svelte';
  import ExecutionSummary from './ExecutionSummary.svelte';
  import { nativeEvidenceIncomplete, parseExecutionSummaries } from './executionSummary';
  import type { JobLogData } from './defs/jobs';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, env }: CardProps<JobLogData> = $props();
  const SHOWN = 30;
  const all = $derived(data.text.replace(/\n$/, '').split('\n'));
  const lines = $derived(all.slice(-SHOWN).map((text) => ({ text })));

  function bytesOf(text: string): number {
    return typeof TextEncoder === 'undefined' ? text.length : new TextEncoder().encode(text).length;
  }

  const failedJob = $derived(data.state === 'failed' || data.state === 'timed_out' || data.state === 'lost');
  const succeededJob = $derived(data.state === 'succeeded');
  // Хвост, неполная страница, расхождение границ или удалённый полный журнал — фрагмент, а не полный итог задачи.
  const nativeIncomplete = $derived(
    nativeEvidenceIncomplete({
      block: call.block,
      result: call.result,
      partial: call.partial,
      interrupted: call.state === 'interrupted'
    })
  );
  const outputIncomplete = $derived(
    nativeIncomplete ||
      !isTerminal(data.state) ||
      data.expired ||
      data.source !== 'log' ||
      !data.eof ||
      data.offset !== 0 ||
      data.totalBytes === null ||
      data.nextOffset === null ||
      (data.totalBytes !== null && bytesOf(data.text) !== data.totalBytes) ||
      (data.nextOffset !== null && data.nextOffset !== data.totalBytes)
  );
  const summaries = $derived(
    data.refusal === null
      ? parseExecutionSummaries(data.text, { failed: failedJob, succeeded: succeededJob, incomplete: outputIncomplete })
      : []
  );
</script>

<!-- Кусок журнала задачи: раскрытие показывает конец прочитанного, лист задачи — журнал целиком. -->
<CardShell {call} {env} {line} {grows} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} live={word?.live === true} dot={word?.live === true} reveal="журнал">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if data.expired}<p class="note" data-role="job-log-expired">Полный журнал удалён по сроку, остался хвост</p>{/if}
  {#each summaries as summary, index (index)}
    <ExecutionSummary {summary} />
  {/each}
  {#snippet fold()}
    {#if data.text}
      {#if all.length > lines.length}<p class="note">Последние {lines.length} из {all.length} строк</p>{/if}
      <CodeLines {lines} lang={null} label="Журнал задачи" />
    {:else}
      <p class="note">В этом куске журнала пусто</p>
    {/if}
    {#if data.jobId && data.refusal === null}<a class="open" href={resolve(jobHref(data.jobId) as '/')}>Открыть задачу</a>{/if}
  {/snippet}
</CardShell>

<style>
  .note { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .open { align-self: flex-start; display: inline-flex; align-items: center; min-height: var(--target); color: var(--accent-link); text-decoration: none; }
  .open:hover, .open:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
</style>
