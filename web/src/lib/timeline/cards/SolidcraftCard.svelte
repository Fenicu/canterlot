<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardMedia from './CardMedia.svelte';
  import CardShell from './CardShell.svelte';
  import RawDetails from './RawDetails.svelte';
  import type { SolidcraftData } from './defs/solidcraft';
  import { plural } from './defs/mcpText';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<SolidcraftData> = $props();
  const STEP_STATUS: Record<string, string> = {
    ok: 'выполнено',
    done: 'выполнено',
    completed: 'выполнено',
    success: 'выполнено',
    succeeded: 'выполнено',
    error: 'ошибка',
    failed: 'ошибка',
    failure: 'ошибка',
    skipped: 'пропущено',
    cancelled: 'отменено',
    canceled: 'отменено',
    not_run: 'не запускалось',
    pending: 'ожидает',
    running: 'выполняется',
    queued: 'в очереди',
    waiting: 'ожидает'
  };
  function stepStatusText(status: string): string {
    return Object.hasOwn(STEP_STATUS, status) ? STEP_STATUS[status]! : status;
  }
  const shots = $derived([...call.block.media, ...(call.result?.media ?? [])]);
  const visibleCommands = $derived(data.commands.slice(0, 8));
  const commandsMore = $derived(Math.max(0, (data.count ?? data.commands.length) - visibleCommands.length));
  const visibleSteps = $derived(data.steps.slice(0, 12));
  const stepsMore = $derived(Math.max(0, Math.max(data.total ?? 0, data.steps.length) - visibleSteps.length));
  const visibleBodies = $derived(data.bodyRows.slice(0, 8));
  const bodiesMore = $derived(Math.max(0, (data.bodies ?? data.bodyRows.length) - visibleBodies.length));
  const visibleMeasurements = $derived(data.measurements.slice(0, 8));
  const measurementsMore = $derived(Math.max(0, data.measurements.length - visibleMeasurements.length));
  const visiblePending = $derived(data.pending.slice(0, 8));
  const pendingMore = $derived(Math.max(0, (data.count ?? data.pending.length) - visiblePending.length));
  const details = $derived.by(() => {
    const rows: { label: string; value: string }[] = [];
    if (data.op === 'call_command') {
      if (data.commandId) rows.push({ label: 'Команда', value: data.commandId });
      if (data.params) rows.push({ label: 'Параметры', value: data.params });
    }
    if (data.op === 'batch') {
      rows.push({ label: 'Запрошено', value: `${data.requested} ${plural(data.requested, ['команда', 'команды', 'команд'])}` });
      if (data.dryRun) rows.push({ label: 'Режим', value: 'проверка без изменений' });
      if (data.rolledBack === true) rows.push({ label: 'Откат', value: 'выполнен' });
      else if (data.rollbackRequested === true) rows.push({ label: 'Откат', value: 'запрошен' });
    }
    if (data.op === 'inspect_design') {
      if (data.document) rows.push({ label: 'Документ', value: data.document });
      if (data.joints !== null) rows.push({ label: 'Соединения', value: `${data.joints} ${plural(data.joints, ['соединение', 'соединения', 'соединений'])}` });
    }
    if (data.op === 'body_topology' && data.commandId) rows.push({ label: 'Тело', value: data.commandId });
    if (data.op === 'screenshot') {
      if (data.document) rows.push({ label: 'Документ', value: data.document });
      if (data.view) rows.push({ label: 'Вид', value: data.view });
    }
    if (data.op === 'skill_reference') {
      if (data.skill) rows.push({ label: 'Навык', value: data.skill });
      if (data.file) rows.push({ label: 'Файл', value: data.file });
    }
    return rows;
  });
</script>

<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="подробности">
  {#snippet head()}<CardLine {line} {link} />{/snippet}

  {#if data.error}<p class="danger" data-role="solidcraft-error">{data.error}</p>{/if}
  {#if data.partial}<p class="note" data-role="solidcraft-partial">{call.state === 'running' ? 'Ответ ещё не пришёл' : 'Вызов оборван в истории'}</p>{/if}
  {#if data.conflict}<p class="note" data-role="solidcraft-conflict">Данные шагов не сходятся</p>{/if}
  {#if data.op === 'screenshot'}<CardMedia {shots} title="Снимок SolidCraft" />{/if}

  {#if data.op === 'call_command' && (data.operationName || data.operationBodies !== null)}
    <div class="facts" data-role="solidcraft-operation">
      {#if data.operationName}<span class="name">{data.operationName}</span>{/if}
      {#if data.operationBodies !== null}<span>{data.operationBodies} {plural(data.operationBodies, ['тело', 'тела', 'тел'])}</span>{/if}
    </div>
  {/if}

  {#if data.op === 'batch'}
    {#if data.dryRun}<p class="note" data-role="solidcraft-dry-run">Проверка без изменений</p>{/if}
    {#if data.rolledBack === true}<p class="note" data-role="solidcraft-rollback">Откат выполнен</p>{:else if data.rollbackRequested === true}<p class="note" data-role="solidcraft-rollback-requested">Откат запрошен</p>{/if}
    {#if data.steps.length > 0}
      <ol class="rows" data-role="solidcraft-steps">
        {#each visibleSteps as step, index (`${step.id}-${index}`)}
          <li data-tone={step.tone}>
            <span class="name">{step.name}</span>
            {#if step.status}<span class="muted">{stepStatusText(step.status)}</span>{/if}
            {#if step.error}<span class="danger">{step.error}</span>{/if}
          </li>
        {/each}
      </ol>
      {#if stepsMore > 0}<p class="note" data-role="solidcraft-steps-more">и ещё {stepsMore}</p>{/if}
    {/if}
  {/if}

  {#if data.op === 'inspect_design' && (data.bodyRows.length > 0 || data.joints !== null)}
    <div class="facts" data-role="solidcraft-design">
      {#if data.joints !== null}<span>{data.joints} {plural(data.joints, ['соединение', 'соединения', 'соединений'])}</span>{/if}
      {#each visibleBodies as body, index (`${body.name}-${index}`)}
        <div class="body-row">
          <span class="name">{body.name}</span>
          {#if body.dimensions}<span class="mono">{body.dimensions}</span>{/if}
          {#if body.volume}<span>{body.volume}</span>{/if}
        </div>
      {/each}
      {#if bodiesMore > 0}<span class="muted">и ещё {bodiesMore}</span>{/if}
    </div>
  {/if}

  {#if data.op === 'measure' && data.measurements.length > 0}
    <ul class="rows" data-role="solidcraft-measurements">
      {#each visibleMeasurements as item, index (`${item.label}-${index}`)}
        <li><span class="name">{item.label}</span><span class="mono">{item.value}</span></li>
      {/each}
      {#if measurementsMore > 0}<li class="muted">и ещё {measurementsMore}</li>{/if}
    </ul>
  {/if}

  {#if data.op === 'body_topology' && (data.topo.faces || data.topo.edges || data.topo.vertices)}
    <div class="facts" data-role="solidcraft-topology">
      {#if data.topo.faces}<span>граней {data.topo.faces}</span>{/if}
      {#if data.topo.edges}<span>рёбер {data.topo.edges}</span>{/if}
      {#if data.topo.vertices}<span>вершин {data.topo.vertices}</span>{/if}
    </div>
  {/if}

  {#snippet fold()}
    {#if data.op === 'find_commands' && data.commands.length > 0}
      <ul class="rows" data-role="solidcraft-commands">
        {#each visibleCommands as command, index (`${command.id}-${index}`)}
          <li>
            <span class="name">{command.name}</span>
            {#if command.id && command.id !== command.name}<span class="mono">{command.id}</span>{/if}
            {#if command.summary}<span class="muted">{command.summary}</span>{/if}
          </li>
        {/each}
        {#if commandsMore > 0}<li class="muted">и ещё {commandsMore}</li>{/if}
      </ul>
    {/if}
    {#if data.op === 'pending' && data.pending.length > 0}
      <ul class="rows" data-role="solidcraft-pending">
        {#each visiblePending as item, index (`${item.name}-${index}`)}
          <li><span class="name">{item.name}</span>{#if item.status}<span class="muted">{item.status}</span>{/if}</li>
        {/each}
        {#if pendingMore > 0}<li class="muted">и ещё {pendingMore}</li>{/if}
      </ul>
    {/if}
    {#if data.op === 'skill_reference' && data.file}
      <p class="note" data-role="solidcraft-reference">Справка · {data.file}</p>
    {/if}
    {#if details.length > 0}
      <dl class="details" data-role="solidcraft-details">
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
  .rows { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); padding: var(--s0); list-style: none; color: var(--secondary); font-size: var(--fs-sm); }
  .rows li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; }
  .facts { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .body-row { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; }
  .name { color: var(--text); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .mono { min-width: 0; font-family: var(--font-mono); overflow-wrap: anywhere; }
  .muted { color: var(--muted); overflow-wrap: anywhere; }
  .details { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .details div { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s3); min-width: 0; }
  .details dt { flex: none; color: var(--muted); }
  .details dd { min-width: 0; margin: var(--s0); color: var(--text); overflow-wrap: anywhere; }
</style>
