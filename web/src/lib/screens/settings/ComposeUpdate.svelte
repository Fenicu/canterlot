<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import type { components } from '#lib/api/generated/openapi.js';
  import { errorText } from '#lib/api/errors.js';
  import { NetworkError } from '#lib/api/http.js';
  import { COPY_DONE, COPY_FAILED } from '#lib/render/copy.js';
  import { composeUpdateCommand, releaseNumber, RELEASES_URL } from '#lib/updates/compose.js';
  import {
    applyConfirmation,
    disableUpdaterCommand,
    dismissVersion,
    enableUpdaterCommand,
    hubReleaseApi,
    isUpdateNewer,
    runOf,
    runSettled,
    unavailableReasonText,
    updateCommand,
    type HubReleaseApi,
    type UpdatesView
  } from '#lib/updates/updatesStore.js';
  import { notesBlocks } from '#lib/updates/notesMarkdown.js';
  import {
    clearPendingApply,
    readPendingApply,
    writePendingApply,
    type PendingApply,
    type PendingStorage
  } from '#lib/updates/pendingApply.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import UpdateRun from './UpdateRun.svelte';

  type Props = {
    deployment: components['schemas']['ConfigView']['deployment'];
    current: string;
    updates?: UpdatesView | null;
    api?: HubReleaseApi | null;
    storage?: PendingStorage | null;
    onapplied?: (pending: PendingApply) => void;
    ondismiss?: (version: string) => void;
    onrefresh?: () => void | Promise<void>;
  };

  let {
    deployment,
    current,
    updates = null,
    api = null,
    storage = null,
    onapplied,
    ondismiss,
    onrefresh
  }: Props = $props();

  const client = $derived(api ?? hubReleaseApi());
  const store = $derived<PendingStorage | null>(
    storage ?? (typeof localStorage === 'undefined' ? null : localStorage)
  );

  const latest = $derived(updates?.latest ?? null);
  const newer = $derived(isUpdateNewer(updates));
  const updater = $derived(updates?.updater ?? null);
  const run = $derived(runOf(updates));
  const notes = $derived(notesBlocks(latest?.notes_markdown ?? ''));
  const reason = $derived(updater && !updater.available ? unavailableReasonText(updater.reason) : '');
  const enableCommand = $derived(enableUpdaterCommand(current));
  const disableCommand = $derived(disableUpdaterCommand());

  let wanted = $state('');
  let copied = $state('');
  let noticeCopied = $state('');
  let enableCopied = $state('');
  let timer: ReturnType<typeof setTimeout> | null = null;
  let confirming = $state(false);
  let applying = $state(false);
  let actionError = $state('');
  let pending = $state<PendingApply | null>(null);
  let now = $state(Date.now());
  let poll = 0;

  const target = $derived(releaseNumber(wanted));
  const manualCommand = $derived(composeUpdateCommand(current, target));
  const latestCommand = $derived(updateCommand(updates));

  function expireCopied(): void {
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => {
      copied = '';
      noticeCopied = '';
      enableCopied = '';
      timer = null;
    }, 2000);
  }

  async function copy(text: string, into: 'manual' | 'notice' | 'enable'): Promise<void> {
    try {
      if (!navigator.clipboard?.writeText) throw new Error('clipboard_unavailable');
      await navigator.clipboard.writeText(text);
      if (into === 'manual') copied = COPY_DONE;
      else if (into === 'notice') noticeCopied = COPY_DONE;
      else enableCopied = COPY_DONE;
    } catch {
      if (into === 'manual') copied = COPY_FAILED;
      else if (into === 'notice') noticeCopied = COPY_FAILED;
      else enableCopied = COPY_FAILED;
    }
    expireCopied();
  }

  function dismiss(): void {
    if (!latest || !store) return;
    dismissVersion(store, latest.version);
    ondismiss?.(latest.version);
  }

  /** Пока хаб перезапускается, GET повторяется с растущей паузой; местная заявка ведёт экран. */
  function pollOutcome(delay = 2_000): void {
    if (!onrefresh) return;
    const token = ++poll;
    setTimeout(async () => {
      if (token !== poll) return;
      try {
        await onrefresh();
      } catch {
        // Следующая попытка придёт по таймеру.
      }
      if (token === poll && pending) pollOutcome(Math.min(delay * 2, 30_000));
    }, delay);
  }

  async function startApply(): Promise<void> {
    if (!latest || applying) return;
    applying = true;
    actionError = '';
    // Повтор той же заявки идёт с прежним ключом: хаб вернёт тот же ход, а не заведёт второй.
    const retry = pending && pending.version === latest.version ? pending : null;
    const next: PendingApply = retry ?? {
      version: latest.version,
      started_at: new Date().toISOString(),
      idempotency_key: crypto.randomUUID()
    };
    if (store) writePendingApply(store, next);
    pending = next;
    try {
      await client.apply(latest.version, next.idempotency_key);
      confirming = false;
      onapplied?.(next);
      pollOutcome();
    } catch (err) {
      actionError = errorText(err, 'Не удалось запустить обновление');
      if (err instanceof NetworkError) {
        // Связь пропала, но заявка могла дойти: ключ остаётся, ход читается дальше.
        pollOutcome();
      } else {
        if (store) clearPendingApply(store);
        pending = null;
      }
    } finally {
      applying = false;
    }
  }

  onMount(() => {
    if (store) pending = readPendingApply(store);
    if (pending) pollOutcome();
    const tick = setInterval(() => {
      now = Date.now();
    }, 30_000);
    return () => clearInterval(tick);
  });

  // Хаб вернулся и принёс итог этого выпуска: местная заявка больше не нужна.
  $effect(() => {
    if (!store || !pending || !run) return;
    const sameRun =
      run.target === pending.version &&
      !!run.started_at &&
      run.started_at >= pending.started_at &&
      runSettled(run);
    if (!sameRun) return;
    clearPendingApply(store);
    pending = null;
    poll += 1;
  });

  onDestroy(() => {
    poll += 1;
    if (timer) clearTimeout(timer);
  });
</script>

{#if deployment === 'compose'}
  <h3 class="title">Обновление установки в Docker</h3>

  {#if newer && latest}
    <div class="card notice" data-release-notice>
      <p class="lead">Доступна <strong>{latest.version}</strong></p>
      {#if notes.length > 0}
        <div class="notes">
          {#each notes as block, index (index)}
            {#if block.kind === 'heading'}
              <h4>{block.text}</h4>
            {:else if block.kind === 'bullet'}
              <ul><li>{block.text}</li></ul>
            {:else if block.kind === 'code'}
              <pre>{block.text}</pre>
            {:else}
              <p>{block.text}</p>
            {/if}
          {/each}
        </div>
      {/if}

      {#if updater?.available}
        {#if confirming}
          <p class="warning" role="alert" data-confirmation>{applyConfirmation(updates?.running_sessions ?? 0)}</p>
          <div class="line">
            <Button variant="primary" busy={applying} onclick={() => void startApply()}>Продолжить</Button>
            <Button onclick={() => (confirming = false)}>Отмена</Button>
          </div>
        {:else}
          <Button variant="primary" onclick={() => (confirming = true)}>Обновить установку</Button>
        {/if}
      {:else}
        <p class="note" data-unavailable>{reason}</p>
        {#if updater?.reason === 'not_enabled'}
          <p class="note">Включите обновление кнопкой командой на хосте в каталоге с <code>compose.yaml</code>. Она скачает файл обновлялки вашей установленной версии и сверит его с её же контрольными суммами.</p>
          <pre data-enable-command>{enableCommand}</pre>
          <div class="line">
            <Button onclick={() => void copy(enableCommand, 'enable')}>Копировать команду включения</Button>
            {#if enableCopied}<span class="status" role="status">{enableCopied}</span>{/if}
          </div>
          <details class="off">
            <summary>Выключить обновление кнопкой</summary>
            <pre>{disableCommand}</pre>
          </details>
        {/if}
        <p class="note">Либо обновите вручную командой:</p>
        <pre data-update-command>{latestCommand}</pre>
        <div class="line">
          <Button onclick={() => void copy(latestCommand, 'notice')}>Копировать</Button>
          {#if noticeCopied}<span class="status" role="status">{noticeCopied}</span>{/if}
        </div>
      {/if}

      {#if actionError}<p class="error" role="alert">{actionError}</p>{/if}
      {#if ondismiss}<Button variant="text" onclick={dismiss}>Скрыть для этой версии</Button>{/if}
    </div>

    {#if run || pending}
      <UpdateRun {run} {pending} {now} />
    {/if}
  {/if}

  <div class="card manual">
    <p>Выполните команды на хосте в каталоге с <code>compose.yaml</code>. Прежние файлы останутся с окончанием <code>.prev</code>, настройки в <code>.env</code> не меняются. Перед изменением базы создаётся проверенный дамп.</p>
    <Field label="Новая версия" hint="Номер из списка выпусков, например 2.0.0">
      {#snippet children({ id, describedby })}
        <input {id} aria-describedby={describedby} bind:value={wanted} inputmode="decimal" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="X.Y.Z" />
      {/snippet}
    </Field>
    <p><a href={RELEASES_URL} target="_blank" rel="external noreferrer">Список выпусков</a></p>
    <pre data-update-command>{manualCommand}</pre>
    <div class="line">
      {#if target}
        <Button onclick={() => void copy(manualCommand, 'manual')}>Копировать</Button>
      {:else}
        <Button disabled reason="Впишите номер новой версии">Копировать</Button>
      {/if}
      {#if copied}<span class="status" role="status">{copied}</span>{/if}
    </div>
  </div>
{/if}

<style>
  .title { margin: var(--s10) var(--s6) var(--s4); color: var(--secondary); font-size: var(--fs-sm); font-weight: var(--weight-semibold); }
  .card { margin-bottom: var(--s6); padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--surface); }
  .notice .lead { margin: var(--s0) var(--s0) var(--s4); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .notes { display: flex; flex-direction: column; gap: var(--s3); margin: var(--s0) var(--s0) var(--s6); }
  .notes h4 { margin: var(--s4) var(--s0) var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .notes p { margin: var(--s0); }
  .notes ul { margin: var(--s0); padding-left: var(--s8); }
  .note { margin: var(--s4) var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .warning { margin: var(--s4) var(--s0); color: var(--danger); }
  .error { margin: var(--s4) var(--s0); color: var(--danger); }
  pre { overflow-x: auto; margin: var(--s4) var(--s0); padding: var(--s4); border-radius: var(--radius-sm); background: var(--raised); color: var(--text); font-family: var(--font-mono); font-size: var(--fs-sm); }
  .line { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); }
  .status { color: var(--secondary); font-size: var(--fs-sm); }
  .off { margin-top: var(--s4); color: var(--secondary); font-size: var(--fs-sm); }
  .off summary { cursor: pointer; }
</style>
