<script lang="ts">
  import Button from '#lib/ui/Button.svelte';
  import Select from '#lib/ui/Select.svelte';
  import { nativeReason, selectable, type NativeSelection } from './native.js';
  import type { GoNativeChoice } from './types.js';

  let { rows, selected, disabled, loading, unavailable, refresh, choose }: {
    rows: GoNativeChoice[];
    selected: NativeSelection | null;
    disabled: boolean;
    loading: boolean;
    unavailable: boolean;
    refresh: () => void;
    choose: (value: NativeSelection | null) => void;
  } = $props();

  const options = $derived([
    { value: '', label: 'Без профиля' },
    ...rows.map((row, index) => ({
      value: selectable(row) ? row.revision : `blocked:${index}`,
      label: row.label,
      disabled: !selectable(row)
    }))
  ]);

  function change(value: string) {
    if (disabled || loading || unavailable) return;
    if (!value) return choose(null);
    const row = rows.find((item) => item.revision === value);
    if (row && selectable(row)) choose(row);
  }
</script>

<div class="native">
  <Select
    label="Профиль Go"
    {options}
    value={selected?.revision ?? ''}
    disabled={disabled || loading || unavailable || !rows.some(selectable)}
    onchange={(event) => change(event.currentTarget.value)}
    hint="Только просмотр. Замер не гарантирует запуск. Хаб ещё должен проверить права, цену и запас лимитов."
  />
  {#if unavailable}
    <p role="status">Не удалось обновить профили. Повторите запрос.</p>
  {:else}
    {#each rows as row (row.label)}
      {#if !selectable(row)}<p>{row.label} · {nativeReason(row)}</p>{/if}
    {/each}
  {/if}
  <Button variant="text" busy={loading} onclick={refresh}>Обновить профили</Button>
</div>

<style>
  .native { display: grid; min-width: 0; gap: var(--s2); }
  p { margin: 0; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
