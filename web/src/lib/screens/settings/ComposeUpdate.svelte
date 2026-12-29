<script lang="ts">
  import { onDestroy, onMount, untrack } from 'svelte';
  import type { components } from '#lib/api/generated/openapi.js';
  import { COPY_DONE, COPY_FAILED } from '#lib/render/copy.js';
  import { composeUpdateCommand, releaseNumber, RELEASES_URL } from '#lib/updates/compose.js';
  import {
    applyConfirmation,
    disableUpdaterCommand,
    dismissVersion,
    enableUpdaterCommand,
    hubReleaseApi,
    isUpdateNewer,
    unavailableReasonText,
    updateCommand,
    type HubReleaseApi,
    type UpdatesView
  } from '#lib/updates/updatesStore.js';
  import { notesBlocks } from '#lib/updates/notesMarkdown.js';
  import { browserStorage, type PendingStorage } from '#lib/updates/pendingApply.js';
  import { UpdateFlow } from '#lib/updates/updateFlow.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import UpdateRun from './UpdateRun.svelte';

  type Props = {
    deployment: components['schemas']['ConfigView']['deployment'];
    current: string;
    updates?: UpdatesView | null;
    api?: HubReleaseApi | null;
    storage?: PendingStorage | null;
    recoveryOnly?: boolean;
    owner?: string;
    onview?: (view: UpdatesView) => void;
    onversion?: (version: string) => void;
    onreload?: () => void;
    ondismiss?: (version: string) => void;
  };

  let {
    deployment,
    current,
    updates: initial = null,
    api = null,
    storage = null,
    recoveryOnly = false,
    owner = '',
    onview,
    onversion,
    onreload,
    ondismiss
  }: Props = $props();

  const store = untrack(() => storage ?? browserStorage());
  const flow = untrack(() => new UpdateFlow(owner, api ?? hubReleaseApi(), store, initial, onview, onversion));
  const updates = $derived(flow.view);
  const status = $derived(flow.receipt || flow.installation || flow.legacy || flow.disconnected);
  const latest = $derived(updates?.latest ?? null);
  const newer = $derived(isUpdateNewer(updates));
  const updater = $derived(updates?.updater ?? null);
  const notes = $derived(notesBlocks(latest?.notes_markdown ?? ''));
  const reason = $derived(updater && !updater.available ? unavailableReasonText(updater.reason) : '');
  const enableCommand = $derived(enableUpdaterCommand(updates?.current ?? current));
  const disableCommand = $derived(disableUpdaterCommand());

  let wanted = $state('');
  let copied = $state('');
  let noticeCopied = $state('');
  let enableCopied = $state('');
  let timer: ReturnType<typeof setTimeout> | null = null;
  const target = $derived(releaseNumber(wanted));
  const manualCommand = $derived(composeUpdateCommand(updates?.current ?? current, target));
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

  onMount(() => deployment === 'compose' ? flow.start() : undefined);
  onDestroy(() => {
    if (timer) clearTimeout(timer);
  });
</script>

{#if deployment === 'compose'}
  <h3 class="title">Обновление установки в Docker</h3>
  <section class="card" aria-label="Обновление установки" data-release-notice>
    {#if status}<UpdateRun {flow} {onreload} />{/if}
    {#if flow.warning || flow.error}<p class="error" role="alert">{flow.warning || flow.error}</p>{/if}
    {#if !recoveryOnly && newer && latest}
      {#if !flow.blocked || (flow.receipt?.version ?? flow.installation?.target) !== latest.version}
        <p class="lead">Доступна новая версия · <strong>{updates?.current} → {latest.version}</strong></p>
      {/if}
      {#if notes.length > 0}
        <details class="notes"><summary>Что изменилось</summary>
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
        </details>
      {/if}

      {#if flow.offer}
        {#if flow.preview}
          <p>Обновятся службы этой установки Docker. Удалённые машины обновляются отдельно.</p>
          <p class="warning" role="alert" data-confirmation>{applyConfirmation(updates?.running_sessions ?? 0)}</p>
          <div class="line">
            <Button variant="primary" busy={flow.sending} onclick={() => void flow.send()}>Продолжить</Button>
            <Button onclick={() => flow.cancel()}>Отмена</Button>
          </div>
        {:else}
          <Button variant="primary" onclick={() => { flow.error = ''; flow.preview = flow.offer; }}>Обновить установку</Button>
        {/if}
      {:else if !flow.blocked && !updater?.available}
        <p class="note" data-unavailable>{reason}</p>
        {#if updater?.reason === 'not_enabled'}
          <details>
            <summary>Как включить обновление кнопкой</summary>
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
          </details>
        {/if}
        <details>
          <summary>Команда для обновления вручную</summary>
          <pre data-update-command>{latestCommand}</pre>
          <div class="line">
            <Button onclick={() => void copy(latestCommand, 'notice')}>Копировать</Button>
            {#if noticeCopied}<span class="status" role="status">{noticeCopied}</span>{/if}
          </div>
        </details>
      {/if}

      {#if ondismiss && !flow.blocked && !flow.preview}<Button variant="text" onclick={dismiss}>Скрыть для этой версии</Button>{/if}
    {:else if !status && updates}
      <p class="lead">Хаб {updates.current}</p>
      {#if updates.check === 'off'}<p class="note">Проверка выпусков выключена</p>
      {:else if updates.check_error}<p class="note">Не удалось проверить выпуски</p>{/if}
    {/if}
    {#if owner && !flow.preview}
      <Button busy={flow.reading} onclick={() => void flow.refresh()}>Проверить состояние</Button>
    {/if}
    {#if !recoveryOnly && !flow.blocked && !flow.preview}
      <details class="manual">
        <summary>Обновить вручную</summary>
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
      </details>
    {/if}
  </section>
{/if}

<style>
  .title { margin: var(--s10) var(--s6) var(--s4); color: var(--secondary); font-size: var(--fs-sm); font-weight: var(--weight-semibold); }
  .card { overflow-wrap: anywhere; min-width: 0; margin-bottom: var(--s6); padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--surface); }
  .lead { margin: var(--s0) var(--s0) var(--s4); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .notes[open] { margin-bottom: var(--s4); }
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
  summary { min-height: var(--target); align-content: center; cursor: pointer; color: var(--accent); }
</style>
