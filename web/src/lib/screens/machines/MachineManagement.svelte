<script lang="ts">
  import type { MachineRecord } from '#lib/stores/machines.svelte.js';
  import CopyButton from '#lib/timeline/cards/CopyButton.svelte';
  import Button from '#lib/ui/Button.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';

  let { machine, busy, onaction }: {
    machine: MachineRecord;
    busy: boolean;
    onaction: (target: MachineRecord, action: 'archive' | 'restore' | 'revoke') => void;
  } = $props();
  const card = $derived(machine.management);
  let confirming = $state(false);
  const pendingReason = 'Выполняю действие…';
</script>

<section data-machine-management aria-label="Доступ и архив">
  <div class="identity">
    <span>UUID <code>{machine.id}</code></span>
    <CopyButton text={machine.id} label="Скопировать UUID машины" />
  </div>
  {#if card && card.access !== 'pending'}
    <p>{card.access === 'active' ? 'Доступ разрешён' : 'Доступ отозван'}{card.archived ? ' · В архиве' : ''}</p>
    {#if card.access === 'active' && !card.revoke_supported}
      <p class="hint">Для несущей, раннера или встроенного воркера отзыв из приложения недоступен.</p>
    {/if}
    <p class="hint">{card.archived
      ? 'Возврат в список не меняет доступ.'
      : 'Архив скроет машину только из основного списка. Доступ, сессии и приём задач не изменятся.'}</p>
    <div class="actions">
      {#if card.archived}
        {#if busy}
          <Button disabled reason={pendingReason}>Восстановить из архива</Button>
        {:else}
          <Button onclick={() => onaction(machine, 'restore')}>Восстановить из архива</Button>
        {/if}
      {:else}
        {#if busy}
          <Button disabled reason={pendingReason}>Архивировать машину</Button>
        {:else}
          <Button onclick={() => onaction(machine, 'archive')}>Архивировать машину</Button>
        {/if}
      {/if}
      {#if card.access === 'active' && card.revoke_supported}
        <span class="danger">
          {#if busy}
            <Button disabled reason={pendingReason}>Отозвать доступ</Button>
          {:else}
            <Button onclick={() => (confirming = true)}>Отозвать доступ</Button>
          {/if}
        </span>
      {/if}
    </div>
  {/if}
</section>

{#if confirming}
  <Sheet open title="Отозвать доступ?" onclose={() => (confirming = false)}>
    <p><strong>{machine.name}</strong><br />UUID <code>{machine.id}</code></p>
    <p>Воркер отключится от хаба. Его токен перестанет действовать. Для повторного подключения понадобится новый токен.</p>
    <p>История сессий, место в списке и файлы на машине сохранятся. Если вы работаете на этой машине, сначала завершите работу.</p>
    <div class="actions">
      <Button onclick={() => (confirming = false)}>Отмена</Button>
      <span class="danger">
        {#if busy}
          <Button disabled reason={pendingReason}>Подтвердить отключение</Button>
        {:else}
          <Button onclick={() => {
            confirming = false;
            onaction(machine, 'revoke');
          }}>Подтвердить отключение</Button>
        {/if}
      </span>
    </div>
  </Sheet>
{/if}

<style>
  section { margin-block: var(--s4); padding: var(--s4) var(--s5); border-radius: var(--radius-card); background: var(--surface); font-size: var(--fs-meta); }
  .identity, .actions { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2) var(--s4); }
  .identity > span { min-width: 0; overflow-wrap: anywhere; }
  code { user-select: all; overflow-wrap: anywhere; }
  p { overflow-wrap: anywhere; }
  section p { margin: var(--s2) 0; }
  .hint { color: var(--muted); }
  .danger { color: var(--danger); display: contents; --button-bg: var(--danger-soft); }
</style>
