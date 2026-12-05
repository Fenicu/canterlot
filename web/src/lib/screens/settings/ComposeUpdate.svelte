<script lang="ts">
  import { onDestroy } from 'svelte';
  import type { components } from '#lib/api/generated/openapi.js';
  import { COPY_DONE, COPY_FAILED } from '#lib/render/copy.js';
  import { composeUpdateCommand, releaseNumber, RELEASES_URL } from '#lib/updates/compose.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';

  // Хаб не знает о новых выпусках: номер владелец берёт из списка выпусков сам.
  let { deployment, current }: { deployment: components['schemas']['ConfigView']['deployment']; current: string } = $props();
  let wanted = $state('');
  let copied = $state('');
  let timer: ReturnType<typeof setTimeout> | null = null;
  const target = $derived(releaseNumber(wanted));
  const command = $derived(composeUpdateCommand(current, target));

  async function copy() {
    try {
      if (!navigator.clipboard?.writeText) throw new Error('clipboard_unavailable');
      await navigator.clipboard.writeText(command);
      copied = COPY_DONE;
    } catch {
      copied = COPY_FAILED;
    }
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => { copied = ''; timer = null; }, 2000);
  }
  onDestroy(() => { if (timer) clearTimeout(timer); });
</script>

{#if deployment === 'compose'}
  <h3 class="title">Обновление установки в Docker</h3>
  <div class="card">
    <p>Выполните команды на хосте в каталоге с <code>compose.yaml</code>. Прежние файлы останутся с окончанием <code>.prev</code>, настройки в <code>.env</code> не меняются. Перед изменением базы создаётся проверенный дамп.</p>
    <Field label="Новая версия" hint="Номер из списка выпусков, например 2.0.0">
      {#snippet children({ id, describedby })}
        <input {id} aria-describedby={describedby} bind:value={wanted} inputmode="decimal" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="X.Y.Z" />
      {/snippet}
    </Field>
    <p><a href={RELEASES_URL} target="_blank" rel="external noreferrer">Список выпусков</a></p>
    <pre data-update-command>{command}</pre>
    <div class="line">
      {#if target}
        <Button onclick={() => void copy()}>Копировать</Button>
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
  pre { overflow-x: auto; margin: var(--s4) var(--s0); padding: var(--s4); border-radius: var(--radius-sm); background: var(--raised); color: var(--text); font-family: var(--font-mono); font-size: var(--fs-sm); }
  .line { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); }
  .status { color: var(--secondary); font-size: var(--fs-sm); }
</style>
