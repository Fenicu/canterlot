<script lang="ts">
  import type { PipelineStageView } from './pipeline';
  import { safeHttpUrl } from './safeUrl';

  let { stages }: { stages: PipelineStageView[] } = $props();
</script>

<!-- Статусы стадий и заданий: цветное слово, имя со ссылкой только на http(s), длительность. -->
<!-- Внешние ссылки заданий открываются в новой вкладке. -->
<div class="pipeline" data-role="pipeline">
  {#each stages as stage, index (index)}
    <section class="stage" data-role="pipeline-stage" data-status={stage.status} data-incomplete={stage.incomplete ? '' : undefined}>
      <div class="stage-head">
        <span class="name" data-role="pipeline-stage-name">{stage.name}</span>
        <span class="status" data-tone={stage.tone} data-role="pipeline-stage-status">{stage.word || (stage.incomplete ? 'неполно' : '—')}</span>
        {#if stage.took}<span class="took" data-role="pipeline-stage-took">{stage.took}</span>{/if}
        {#if safeHttpUrl(stage.url)}
          <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
          <a class="stage-link" href={safeHttpUrl(stage.url)} target="_blank" rel="noopener noreferrer" aria-label="Открыть стадию">открыть</a>
        {/if}
      </div>
      {#if stage.incomplete && stage.note}
        <p class="partial" data-role="pipeline-stage-partial">{stage.note}</p>
      {/if}
      {#if stage.jobs.length > 0}
        <ul class="jobs">
          {#each stage.jobs as job, jobIndex (jobIndex)}
            <li class="job" data-role="pipeline-job" data-status={job.status}>
              <span class="status" data-tone={job.tone} data-role="pipeline-job-status">{job.word || job.raw || '—'}</span>
              <span class="name" data-role="pipeline-job-name">
                {#if safeHttpUrl(job.url)}
                  <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
                  <a href={safeHttpUrl(job.url)} target="_blank" rel="noopener noreferrer">{job.name}{#if job.number}&nbsp;{job.number}{/if}</a>
                {:else}{job.name}{#if job.number}&nbsp;{job.number}{/if}{/if}
              </span>
              {#if job.took}<span class="took" data-role="pipeline-job-took">{job.took}</span>{/if}
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  {/each}
</div>

<style>
  .pipeline { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; margin: var(--s0); }
  .stage { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; padding: var(--s3) var(--s4); border-radius: var(--radius-sm); background: var(--surface); }
  .stage-head, .job { display: flex; align-items: baseline; gap: var(--s2) var(--s3); min-width: 0; }
  .jobs { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding: var(--s0); list-style: none; min-width: 0; }
  .job { padding-inline-start: var(--s3); }
  .name { flex: 0 1 auto; min-width: 0; overflow: hidden; color: var(--text); text-overflow: ellipsis; white-space: nowrap; }
  .stage-head .name { font-weight: var(--weight-medium); }
  .name a { color: var(--accent-link); text-decoration: none; }
  .name a:hover, .name a:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
  .status { flex: none; color: var(--secondary); }
  .status[data-tone='success'] { color: var(--success); }
  .status[data-tone='danger'] { color: var(--danger); }
  .status[data-tone='accent'] { color: var(--accent-link); }
  .status[data-tone='warning'] { color: var(--warning); }
  .status[data-tone='muted'] { color: var(--muted); }
  .took, .stage-link { flex: none; margin-inline-start: auto; color: var(--secondary); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; white-space: nowrap; }
  .stage-link { color: var(--accent-link); text-decoration: none; }
  .stage-link:hover, .stage-link:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
  .partial { margin: var(--s0); color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
