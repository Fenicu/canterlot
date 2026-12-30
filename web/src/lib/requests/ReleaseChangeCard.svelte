<script lang="ts">
  import type { RequestItem } from '#lib/stores/requests.svelte.js';
  import type { DecisionBody } from '#lib/api/client.js';
  import { releaseChangeView, releaseOutcome } from './releaseChangeView';

  let {
    request,
    onDecision,
    disabled = false
  }: {
    request: RequestItem;
    onDecision: (d: DecisionBody) => Promise<void>;
    disabled?: boolean;
  } = $props();

  const view = $derived(releaseChangeView(request.payload));
  const outcome = $derived(releaseOutcome(request.closedReason));
  const isDisabled = $derived(disabled || request.state !== 'open');
  const canApprove = $derived(!isDisabled && view.complete);
  const isTerminal = $derived(
    request.state === 'applied' ||
      request.state === 'closed' ||
      request.state === 'not_applied' ||
      request.state === 'unconfirmed'
  );

  function disableIf(node: HTMLButtonElement, val: boolean) {
    node.disabled = val;
    return {
      update(v: boolean) {
        node.disabled = v;
      }
    };
  }

  async function handleAllow() {
    if (!canApprove) return;
    await onDecision({ kind: 'permission', behavior: 'allow' });
  }

  async function handleDeny() {
    if (isDisabled) return;
    await onDecision({ kind: 'permission', behavior: 'deny' });
  }
</script>

<div
  class="release-card"
  data-release-change
  data-operation={view.operation}
  data-disabled={isDisabled ? '' : undefined}
>
  <h3 class="title">{view.title}{view.version ? ` · ${view.version}` : ''}</h3>
  {#if view.baseRevision !== null}
    <p class="meta">Редакция {view.baseRevision}</p>
  {/if}
  {#if view.reason}
    <p class="meta">Причина</p>
    <p class="reason">{view.reason}</p>
  {/if}

  {#if !view.complete}
    <p class="warning" role="alert" data-release-incomplete>
      {view.problem} Подтвердить обещание нельзя; отклонить решение можно.
    </p>
  {/if}

  {#if view.after}
    <section class="promise" data-release-promise aria-label="Обещание выпуска">
      <p class="meta">Обещание</p>
      <dl class="facts">
        <dt>Версия</dt>
        <dd data-release-version>{view.after?.version ?? ''}</dd>
        <dt>Цель</dt>
        <dd data-release-goal>{view.after?.goal ?? ''}</dd>
      </dl>
      <ul class="members">
        {#each view.after?.tasks ?? [] as member, index (index)}
          <li class="member" data-release-task>
            <strong class="member-title">{member.title}</strong>
            {#if member.acceptance}
              <span class="member-line" data-release-acceptance>Критерии: {member.acceptance}</span>
            {/if}
            {#if member.task_id}
              <span class="member-line" data-release-task-id>
                Задача {member.task_id}{member.revision ? ` · ревизия ${member.revision}` : ''}
              </span>
            {:else}
              <span class="member-line">Вручную</span>
            {/if}
          </li>
        {/each}
      </ul>
    </section>
  {/if}

  {#if view.lines.length}
    <p class="meta">Что изменится</p>
    <!-- Прокручиваемая область берёт фокус, иначе длинную разницу не прочесть с клавиатуры. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="diff" role="region" aria-label="Разница обещания выпуска" tabindex="0" data-release-diff>
      {#each view.lines as line, index (index)}
        <div class="diff-line" data-mark={line.mark}>{line.text}</div>
      {/each}
    </div>
  {/if}
  {#if view.unchanged > 0}
    <p class="unchanged">Без изменений: {view.unchanged}</p>
  {/if}

  {#if isTerminal}
    <p class="outcome" data-outcome={outcome.word} data-tone={outcome.tone}>{outcome.word}</p>
    {#if outcome.note}<p class="note">{outcome.note}</p>{/if}
  {/if}

  <div class="actions">
    <button
      type="button"
      class="btn btn-allow"
      data-action="allow"
      use:disableIf={!canApprove}
      onclick={handleAllow}
    >
      {view.operation === 'freeze' ? 'Зафиксировать' : 'Разрешить'}
    </button>
    <button
      type="button"
      class="btn btn-deny"
      data-action="deny"
      use:disableIf={isDisabled}
      onclick={handleDeny}
    >
      Отклонить
    </button>
  </div>
</div>

<style>
  .release-card {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    color: var(--text);
  }

  .title {
    margin: var(--s0);
    font-size: var(--fs-title);
    font-weight: var(--weight-semibold);
    line-height: var(--lh-tight);
    overflow-wrap: anywhere;
  }

  .meta {
    margin: var(--s0);
    font-size: var(--fs-meta);
    color: var(--muted);
  }

  .reason {
    margin: var(--s0);
    font-size: var(--fs-body);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .warning {
    margin: var(--s0);
    padding: var(--s2) var(--s3);
    border-radius: var(--radius-sm);
    background: var(--warning-soft);
    color: var(--text);
    font-size: var(--fs-meta);
  }

  .promise {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
  }

  .facts {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: var(--s2) var(--s6);
    margin: var(--s0);
    padding: var(--s3);
    border-radius: var(--radius-sm);
    background: var(--code);
  }

  dt {
    color: var(--muted);
    font-size: var(--fs-meta);
  }

  dd {
    margin: var(--s0);
    min-width: 0;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .members {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    margin: var(--s0);
    padding: var(--s0);
    list-style: none;
  }

  .member {
    display: flex;
    flex-direction: column;
    gap: var(--s1);
    padding: var(--s2) var(--s3);
    border-radius: var(--radius-sm);
    background: var(--code);
    min-width: 0;
  }

  .member-title,
  .member-line {
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .member-line {
    font-size: var(--fs-meta);
    color: var(--muted);
  }

  .diff {
    margin: var(--s0);
    padding: var(--s3);
    border-radius: var(--radius-sm);
    background: var(--code);
    max-height: calc(var(--fs-sm) * var(--lh-body) * 12);
    overflow: auto;
  }

  .diff:focus-visible {
    outline: var(--focus-width) solid var(--accent);
  }

  .diff-line {
    font-family: var(--font-mono);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .diff-line[data-mark='added'] {
    color: var(--success);
  }

  .diff-line[data-mark='removed'] {
    color: var(--danger);
  }

  .diff-line[data-mark='changed'] {
    color: var(--warning);
  }

  .diff-line[data-mark='context'] {
    color: var(--muted);
  }

  .unchanged,
  .note {
    margin: var(--s0);
    font-size: var(--fs-meta);
    color: var(--muted);
  }

  .outcome {
    margin: var(--s0);
    font-size: var(--fs-body);
    font-weight: var(--weight-medium);
    overflow-wrap: anywhere;
  }

  .outcome[data-tone='done'] {
    color: var(--success);
  }

  .outcome[data-tone='warning'] {
    color: var(--warning);
  }

  .outcome[data-tone='danger'] {
    color: var(--danger);
  }

  .outcome[data-tone='quiet'] {
    color: var(--muted);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--s3);
    margin-top: var(--s2);
  }

  .btn {
    white-space: nowrap;
    flex: 1 1 auto;
    min-width: 0;
    max-width: 100%;
    min-height: var(--target);
    padding: var(--s2) var(--s6);
    border-radius: var(--radius-pill);
    font-size: var(--fs-body);
    font-weight: var(--weight-medium);
    cursor: pointer;
    transition: background var(--duration-fast) var(--ease);
  }

  .btn:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }

  .btn:disabled {
    cursor: not-allowed;
  }

  .btn-allow {
    background: var(--accent);
    color: var(--accent-ink);
  }

  .btn-deny {
    background: var(--raised);
    color: var(--danger);
  }

  .btn-allow:disabled {
    background: var(--accent-soft);
    color: var(--muted);
  }

  .btn-deny:disabled {
    background: var(--raised);
    color: var(--muted);
  }

  .btn-deny:not(:disabled):hover {
    background: var(--danger-soft);
  }
</style>
