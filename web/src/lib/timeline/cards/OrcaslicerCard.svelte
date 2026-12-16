<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardMedia from './CardMedia.svelte';
  import CardShell from './CardShell.svelte';
  import RawDetails from './RawDetails.svelte';
  import type { OrcaData } from './defs/orcaslicer';
  import { baseName, durationSeconds, formatWeight, numberText } from './defs/mcpText';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<OrcaData> = $props();
  const SEP = ' · ';
  const SPACE = ' ';
  const shots = $derived([...call.block.media, ...(call.result?.media ?? [])]);
  const sliceFacts = $derived.by(() => {
    const rows: { key: string; label: string; value: string }[] = [];
    if (data.estimateSec !== null) rows.push({ key: 'estimate', label: 'оценка', value: durationSeconds(data.estimateSec) });
    if (data.actualSec !== null) rows.push({ key: 'actual', label: 'факт', value: durationSeconds(data.actualSec) });
    if (data.weightG !== null) rows.push({ key: 'weight', label: '', value: formatWeight(data.weightG) });
    if (data.layerHeightMm !== null) rows.push({ key: 'layer', label: 'толщина слоя', value: `${numberText(data.layerHeightMm)} мм` });
    if (data.profile) rows.push({ key: 'profile', label: 'профиль', value: data.profile });
    return rows;
  });
  const visibleWarnings = $derived(data.warnings.slice(0, 8));
  const warningsMore = $derived(Math.max(0, data.warnings.length - visibleWarnings.length));
  const visibleBreakdown = $derived(data.breakdown.slice(0, 8));
  const breakdownMore = $derived(Math.max(0, (data.breakdownCount ?? data.breakdown.length) - visibleBreakdown.length));
  const details = $derived.by(() => {
    const rows: { label: string; value: string }[] = [];
    if (data.jobId) rows.push({ label: 'Задание', value: data.jobId });
    if (data.savedPath) rows.push({ label: data.saved ? 'Сохранено' : 'Файл', value: baseName(data.savedPath) });
    if (data.gcodeFilename) rows.push({ label: 'Файл G-code', value: data.gcodeFilename });
    if (data.gcodeLines !== null) rows.push({ label: 'Строк G-code', value: String(data.gcodeLines) });
    if (data.printer) rows.push({ label: 'Принтер', value: data.printer });
    if (data.op === 'remember') {
      const scope = typeof call.input.scope === 'string' ? call.input.scope.trim() : '';
      if (scope) rows.push({ label: 'Область', value: scope });
    }
    return rows;
  });
</script>

<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="подробности">
  {#snippet head()}<CardLine {line} {link} />{/snippet}

  {#if data.error}<p class="danger" data-role="orcaslicer-error">{data.error}</p>{/if}
  {#if data.partial}<p class="note" data-role="orcaslicer-partial">{call.state === 'running' ? 'Ответ ещё не пришёл' : 'Вызов оборван в истории'}</p>{/if}
  {#if data.op === 'render_plate'}<CardMedia {shots} title="Снимок стола" />{/if}

  {#if sliceFacts.length > 0}
    <div class="facts" data-role="orcaslicer-slice-facts">
      {#each sliceFacts as fact, index (`${fact.key}-${fact.value}`)}
        <span class="fact-group">{#if index > 0}<span class="sep">{SEP}</span>{/if}<span class="fact" data-fact={fact.key}>{#if fact.label}<span class="muted">{fact.label}</span>{SPACE}{/if}{fact.value}</span></span>
      {/each}
    </div>
  {/if}

  {#if data.warnings.length > 0 || data.warningUnknown > 0 || data.warningMore > 0}
    <ul class="rows" data-role="orcaslicer-warnings">
      {#each visibleWarnings as warning, index (`${warning}-${index}`)}
        <li class="warning">{warning}</li>
      {/each}
      {#if warningsMore > 0}<li class="muted">и ещё {warningsMore}</li>{/if}
      {#if data.warningUnknown > 0}<li class="muted">{data.warnings.length === 0 ? '' : 'Ещё '}{data.warningUnknown} без текста</li>{/if}
      {#if data.warningMore > 0}<li class="muted">и ещё {data.warningMore}</li>{/if}
    </ul>
  {/if}

  {#if data.breakdown.length > 0}
    <ul class="rows" data-role="orcaslicer-breakdown">
      {#each visibleBreakdown as row, index (`${row.label}-${index}`)}
        <li>
          <span class="name">{row.label}</span>
          {#if row.weight}<span>{row.weight}</span>{/if}
          {#if row.time}<span class="muted">{row.time}</span>{/if}
        </li>
      {/each}
      {#if breakdownMore > 0}<li class="muted">и ещё {breakdownMore}</li>{/if}
    </ul>
  {/if}

  {#if data.comparison}
    {@const comparison = data.comparison}
    {#if !comparison.baselineFound}
      <p class="note" data-role="orcaslicer-compare">{comparison.problem === 'invalid' ? 'Сравнение недоступно' : 'Указанная база не найдена'}</p>
      <ul class="rows">
        {#each comparison.variants as variant, index (`${variant.name}-${index}`)}
          <li><span class="name">{variant.name}</span>{#if variant.time}<span>{variant.time}</span>{/if}{#if variant.weight}<span>{variant.weight}</span>{/if}{#if variant.layer}<span>{variant.layer}</span>{/if}</li>
        {/each}
      </ul>
    {:else}
      <ul class="rows" data-role="orcaslicer-compare">
        {#each comparison.variants as variant, index (`${variant.name}-${index}`)}
          <li>
            <span class="name">{variant.name}</span>
            {#if variant.baseline}<span class="badge">база</span>{/if}
            {#if variant.time}<span>{variant.time}</span>{/if}
            {#if variant.weight}<span>{variant.weight}</span>{/if}
            {#if variant.layer}<span>{variant.layer}</span>{/if}
            {#if variant.timeDelta}<span class="delta">{variant.timeDelta}</span>{/if}
            {#if variant.weightDelta}<span class="delta">{variant.weightDelta}</span>{/if}
            {#if variant.layerDelta}<span class="delta">{variant.layerDelta}</span>{/if}
          </li>
        {/each}
      </ul>
    {/if}
  {/if}

  {#snippet fold()}
    {#if details.length > 0}
      <dl class="details" data-role="orcaslicer-details">
        {#each details as row (row.label)}
          <div><dt>{row.label}</dt><dd>{row.value}</dd></div>
        {/each}
      </dl>
    {/if}
    <RawDetails {call} load={env.load} />
  {/snippet}
</CardShell>

<style>
  .danger { margin: var(--s0); color: var(--danger); overflow-wrap: anywhere; }
  .note { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .facts { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) 0; min-width: 0; margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .fact-group { display: inline-flex; align-items: baseline; min-width: 0; max-width: 100%; }
  .fact { min-width: 0; overflow-wrap: anywhere; }
  .sep { flex: none; color: var(--muted); white-space: pre; }
  .rows { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); padding: var(--s0); list-style: none; color: var(--secondary); font-size: var(--fs-sm); }
  .rows li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; }
  .name { color: var(--text); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .muted { color: var(--muted); }
  .warning { color: var(--warning); overflow-wrap: anywhere; }
  .badge { padding: var(--s0) var(--s2); border-radius: var(--radius-pill); background: var(--surface); color: var(--secondary); font-size: var(--fs-xs); white-space: nowrap; }
  .delta { color: var(--accent-link); font-variant-numeric: tabular-nums; }
  .details { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .details div { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s3); min-width: 0; }
  .details dt { flex: none; color: var(--muted); }
  .details dd { min-width: 0; margin: var(--s0); color: var(--text); overflow-wrap: anywhere; }
</style>
