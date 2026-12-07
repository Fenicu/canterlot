<script lang="ts">
  import {
    runOutcomeText,
    runSettled,
    runStateText,
    type UpdateRun
  } from '#lib/updates/updatesStore.js';
  import { HOST_INSTRUCTIONS, pendingPhase, UPDATE_DOCS_URL, type PendingApply } from '#lib/updates/pendingApply.js';

  // Ход обновления из хаба или местная заявка, пока хаб перезапускается.
  let { run = null, pending = null, now = Date.now() }: {
    run?: UpdateRun | null;
    pending?: PendingApply | null;
    now?: number;
  } = $props();

  const phase = $derived(pending ? pendingPhase(pending, now) : null);
  const finished = $derived(run !== null && runSettled(run));
  const steps = $derived(run?.steps ?? []);
</script>

{#if phase === 'host_instructions'}
  <div class="card" data-host-instructions>
    <h4>Обновление идёт дольше обычного</h4>
    <p>{HOST_INSTRUCTIONS}</p>
    <pre>docker compose logs updater</pre>
    <p><a href={UPDATE_DOCS_URL} target="_blank" rel="external noreferrer">Как читать итог обновления</a></p>
  </div>
{:else if pending}
  <div class="card" data-progress>
    <h4>Обновление идёт…</h4>
    <p>Стек перезапускается вместе с хабом. Страница вернётся к нему сама через несколько минут.</p>
  </div>
{/if}

{#if run}
  <div class="card" data-run>
    <h4>{runStateText(run)}</h4>
    {#if run.from && run.target}
      <p class="versions">{run.from} → {run.target}</p>
    {/if}
    {#if steps.length > 0}
      <ol class="steps">
        {#each steps as step, index (index)}
          <li>{step.text}</li>
        {/each}
      </ol>
    {/if}
    {#if finished}
      <p class="outcome" role="status">{runOutcomeText(run)}</p>
    {/if}
  </div>
{/if}

<style>
  .card { margin-bottom: var(--s6); padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--surface); }
  h4 { margin: var(--s0) var(--s0) var(--s4); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  p { margin: var(--s0) var(--s0) var(--s4); }
  p:last-child { margin-bottom: var(--s0); }
  .versions { color: var(--secondary); font-family: var(--font-mono); font-size: var(--fs-sm); }
  .steps { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding-left: var(--s8); color: var(--secondary); font-size: var(--fs-sm); }
  .outcome { color: var(--text); font-weight: var(--weight-medium); }
  pre { overflow-x: auto; margin: var(--s4) var(--s0); padding: var(--s4); border-radius: var(--radius-sm); background: var(--raised); color: var(--text); font-family: var(--font-mono); font-size: var(--fs-sm); }
</style>
