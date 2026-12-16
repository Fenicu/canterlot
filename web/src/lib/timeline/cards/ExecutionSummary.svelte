<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import { segmentLabel, type ExecutionSummary } from './executionSummary';

  let { summary }: { summary: ExecutionSummary } = $props();
</script>

<!-- Компактная сводка реального результата: счётчики, доли только с честным знаменателем,
     короткие имена падений, причина и измеренные этапы. Подробный вывод остаётся в раскрытии. -->
<div
  class="summary"
  data-role="execution-summary"
  data-kind={summary.kind}
  data-verdict={summary.verdict}
  data-tone={summary.tone}
  data-incomplete={summary.incomplete ? '' : undefined}
>
  <div class="head">
    <span class="title" data-role="execution-title">{summary.title}</span>
    {#if summary.incomplete}<span class="mark" data-role="execution-incomplete">по фрагменту</span>{/if}
    {#if summary.timingMs !== null}<span class="timing" data-role="execution-timing">Время: {fmt.duration(summary.timingMs)}</span>{/if}
  </div>
  {#if summary.counts.length > 0}
    <ul class="counts" data-role="execution-counts">
      {#each summary.counts as item (item.key)}
        <li data-role="execution-count" data-key={item.key} data-label={item.label}>{item.label}: {fmt.number(item.value)}</li>
      {/each}
    </ul>
  {/if}
  {#if summary.segments.length > 0}
    <div class="bar" role="img" aria-label={segmentLabel(summary.segments)} data-role="execution-segments">
      {#each summary.segments as part (part.key)}
        <span class={`part ${part.key}`} data-role="execution-segment" data-key={part.key} data-value={part.value} style:flex-grow={String(part.value)}></span>
      {/each}
    </div>
  {/if}
  {#if summary.failures.length > 0}
    <ul class="fails" data-role="execution-failures">
      {#each summary.failures as item, index (index)}
        <li data-role="execution-failure">{item}</li>
      {/each}
    </ul>
  {/if}
  {#if summary.cause}
    <p class="cause" data-role="execution-cause">{summary.cause}</p>
  {/if}
  {#if summary.stages.length > 0}
    <ol class="stages" data-role="execution-stages">
      {#each summary.stages as stage, index (index)}
        <li data-role="execution-stage" data-state={stage.state}>
          <span class="stage-name" data-role="execution-stage-name">{stage.name}</span>
          {#if stage.durationMs !== null}<span class="stage-time" data-role="execution-stage-duration"> · {fmt.duration(stage.durationMs)}</span>{/if}
        </li>
      {/each}
    </ol>
  {/if}
</div>

<style>
  .summary { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; padding: var(--s3) var(--s4); border-inline-start: var(--hairline) solid var(--line); border-radius: var(--radius-sm); background: var(--surface); color: var(--secondary); font-size: var(--fs-sm); }
  .summary[data-tone='danger'] { border-inline-start-color: var(--danger); }
  .summary[data-tone='success'] { border-inline-start-color: var(--success); }
  .head { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s2) var(--s4); min-width: 0; }
  .title { color: var(--text); font-weight: var(--weight-medium); }
  .mark { color: var(--warning); }
  .timing { margin-inline-start: auto; color: var(--muted); }
  .counts, .fails, .stages { display: flex; flex-wrap: wrap; gap: var(--s2) var(--s5); min-width: 0; margin: var(--s0); padding: var(--s0); list-style: none; }
  .counts li, .fails li, .stages li { min-width: 0; overflow-wrap: anywhere; }
  .bar { display: flex; gap: var(--hairline); height: var(--s2); overflow: hidden; border-radius: var(--radius-sm); background: var(--line); }
  .part { flex-basis: var(--s0); min-width: var(--s1); background: var(--muted); }
  .part.passed, .part.insertions { background: var(--success); }
  .part.failed, .part.deletions, .part.errors { background: var(--danger); }
  .part.skipped, .part.ignored { background: var(--warning); }
  .fails { flex-direction: column; gap: var(--s1); }
  .fails li { color: var(--danger); }
  .cause { margin: var(--s0); color: var(--text); overflow-wrap: anywhere; }
  .stages { flex-direction: column; gap: var(--s1); }
  .stages li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1); }
  .stages li[data-state='done'] .stage-name { color: var(--text); }
  .stages li[data-state='failed'] { color: var(--danger); }
  .stages li[data-state='pending'] { color: var(--muted); }
  .stage-name { min-width: 0; overflow-wrap: anywhere; }
  .stage-time { color: var(--muted); }
</style>
