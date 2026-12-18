<script lang="ts">
  import { effortName } from '#lib/routing/decision.js';
  import GoTraceView from '#lib/routing/GoTraceView.svelte';
  import { detailText, reasonText } from '#lib/routing/reasons.js';
  import { goCandidateReasonText, goCandidateVerdictText } from '#lib/routing/goText.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { RoutePreviewData } from './defs/sessions';
  import { executorText, runtimeModelTitles, shortLine } from './sessionProfile';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<RoutePreviewData> = $props();

  const titles = $derived(runtimeModelTitles());
  const chosen = $derived(
    data.chosen ? executorText(data.chosen.harness, data.chosen.model, data.chosen.effort, titles) : ''
  );
  const alternatives = $derived(data.candidates.filter((entry) => entry.verdict !== 'chosen'));
  const guardText = $derived.by(() => {
    const guard = data.guard;
    if (!guard) return '';
    // Свежесть старше порогов: устаревший страж не превращается в свежее нарушение.
    if (guard.stale) return 'метрики устарели, пороги не проверены';
    if (!guard.blocked) return '';
    const violations = guard.violations
      .map((item) => shortLine(reasonText(item, env.now), 200))
      .filter(Boolean)
      .slice(0, 20);
    if (violations.length > 0) return violations.join('; ');
    const detail = guard.detail ? shortLine(detailText(guard.detail, env.now), 240) : '';
    return detail || 'порог нарушен';
  });
  const hasTaskBody = $derived(
    (data.task !== '' || data.direct || data.go !== null) &&
      (chosen !== '' || alternatives.length > 0 || data.level !== '' || data.machineStale || guardText !== '' || data.go !== null)
  );
</script>

<CardShell
  {call}
  {env}
  {line}
  {grows}
  {quiet}
  status={word?.word ?? ''}
  tone={word?.tone ?? 'muted'}
  live={word?.live === true}
>
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if data.error}
    <div class="route" data-role="route-preview">
      <p class="meta danger" data-role="route-error">{data.error.text}</p>
    </div>
  {:else if !data.task && data.types.length > 0}
    <div class="route" data-role="route-preview">
      <ul class="types" data-role="route-types">
        {#each data.types as item, index (`${item.key}:${index}`)}
          <li data-role="route-type">{item.title || item.key}</li>
        {/each}
      </ul>
      {#if data.typesCount > data.types.length}<p class="meta">ещё {data.typesCount - data.types.length}</p>{/if}
    </div>
  {:else if hasTaskBody}
    <div class="route" data-role="route-preview">
      <p class="meta task" data-role="route-task">
        {#if data.task}Задача «{data.task}»{:else}Прямой выбор модели{/if}{data.level ? ` · уровень ${effortName(data.level)}` : ''}
      </p>
      {#if chosen}<p class="chosen" data-role="route-chosen">Выберет: {chosen}</p>{/if}
      <GoTraceView trace={data.go} {titles} />
      {#if alternatives.length > 0}
        <ul class="alternatives" data-role="route-alternatives">
          {#each alternatives as entry, index (`${entry.harness}:${entry.model}:${index}`)}
            {@const pair = executorText(entry.harness, entry.model, '', titles)}
            <li data-role="route-candidate" data-verdict={entry.verdict}>
              <span class="pair">{pair}</span>
              <span class="verdict">{goCandidateVerdictText(entry.verdict)}</span>
              {#if goCandidateReasonText(entry.reason)}<span class="why">{shortLine(goCandidateReasonText(entry.reason), 200)}</span>{/if}
            </li>
          {/each}
        </ul>
      {/if}
      {#if data.machineStale}<p class="meta warn" data-role="route-machine-stale">Метрики машины устарели</p>{/if}
      {#if guardText}<p class="meta warn" data-role="route-guard">Страж: {guardText}</p>{/if}
      <p class="meta note" data-role="route-note">Только прогноз: сессия не запускается и согласие владельца не запрашивается.</p>
    </div>
  {/if}
</CardShell>

<style>
  .route { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .meta { color: var(--secondary); }
  .task { color: var(--text); }
  .chosen { color: var(--text); }
  .warn { color: var(--warning); }
  .danger { color: var(--danger); }
  .note { color: var(--muted); }
  .types, .alternatives { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-inline-start: var(--s6); min-width: 0; }
  li { overflow-wrap: anywhere; }
  .alternatives li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; }
  .pair { color: var(--text); }
  .verdict { color: var(--secondary); }
  li[data-verdict='chosen'] .verdict { color: var(--success); }
  .why { flex-basis: 100%; color: var(--secondary); }
</style>
