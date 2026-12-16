<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import { createGroup, deleteGroup, patchGroup } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { intents } from '#lib/ops/intent.js';
  import { fmt } from '#lib/format/ru.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import IconPicker from './IconPicker.svelte';
  import { GROUP_ICONS, groupIcon, type GroupIcon } from './groupIcons';

  let {
    groups,
    counts = {},
    onclose
  }: {
    groups: { id: string; name: string; position: number; icon?: string | null }[];
    counts?: Record<string, number>;
    onclose: () => void;
  } = $props();

  let name = $state('');
  let icon = $state<GroupIcon>('folder');
  let confirmId = $state('');
  // Сетка значков раскрыта у одной группы или у новой (`new`).
  let picking = $state('');
  const iconLabel = (value: string | null | undefined) => GROUP_ICONS.find((entry) => entry.id === groupIcon(value))?.label ?? 'Папка';
  const ordered = $derived(groups.toSorted((a, b) => a.position - b.position));
  const sessions = (id: string) => {
    const count = counts[id] ?? 0;
    return `${count} ${fmt.plural(count, ['сессия', 'сессии', 'сессий'])}`;
  };

  let error = $state('');
  const creating = $derived(intents.busy(`group-create:${name.trim()}`));

  async function guarded(fallback: string, call: () => Promise<unknown>): Promise<boolean> {
    error = '';
    try {
      await call();
      return true;
    } catch (err) {
      error = errorText(err, fallback);
      return false;
    }
  }

  async function add() {
    const next = name.trim();
    if (!next) return;
    const body = { name: next, icon: icon === 'folder' ? null : icon };
    if (await guarded('Не удалось создать группу', () => intents.run(`group-create:${next}`, (key) => createGroup(body, key)))) {
      name = '';
      icon = 'folder';
      if (picking === 'new') picking = '';
    }
  }

  async function setIcon(id: string, next: GroupIcon) {
    const body = { icon: next === 'folder' ? null : next };
    await guarded('Не удалось сменить значок', () => intents.run(`group-patch:${id}:${JSON.stringify(body)}`, (key) => patchGroup(id, body, key)));
  }

  type Rename = { value: string; saved: string; error: string; flight?: Promise<void> };
  const edits = $state<Record<string, Rename>>({});
  let manager: HTMLElement;
  let finishing = $state.raw<Promise<void[]> | null>(null);
  let dismissed = false;

  function edit(id: string, saved: string, value: string) {
    edits[id] ??= { value: saved, saved, error: '' };
    const draft = edits[id];
    draft.value = value;
    draft.error = '';
  }

  // Снимок групп может прийти позже ответа. До него держим подтверждённое имя отдельно от черновика.
  $effect(() => {
    for (const [id, draft] of Object.entries(edits)) {
      const group = groups.find((item) => item.id === id);
      if (!group || (!draft.flight && group.name === draft.saved && draft.value === draft.saved)) delete edits[id];
    }
  });

  async function rename(id: string, retry = false): Promise<void> {
    const draft = edits[id];
    if (!draft) return;
    const next = draft.value.trim();
    if (retry) draft.error = '';
    // Enter, потеря фокуса и «Готово» ждут одну запись. Другое имя уходит только после неё.
    while (draft.flight) await draft.flight;
    if (dismissed || edits[id] !== draft || draft.value.trim() !== next || draft.error) return;
    if (!next || next === draft.saved) {
      draft.value = draft.saved;
      return;
    }
    const body = { name: next };
    draft.flight = intents.run(`group-patch:${id}:${JSON.stringify(body)}`, (key) => patchGroup(id, body, key))
      .then(() => {
        draft.saved = next;
        if (draft.value.trim() === next) draft.value = next;
      })
      .catch((err: unknown) => {
        if (draft.value.trim() === next) draft.error = errorText(err, 'Не удалось переименовать группу');
      })
      .finally(() => { draft.flight = undefined; });
    await draft.flight;
  }

  function dismiss() {
    finishing = null;
    dismissed = true;
    onclose();
  }
  onDestroy(() => { dismissed = true; });

  async function finish() {
    if (finishing) return;
    // Новая правка отменяет только закрытие, не прерывая уже начатую запись.
    const attempt = Promise.all(groups.map((group) => rename(group.id)));
    finishing = attempt;
    await attempt;
    if (dismissed || finishing !== attempt) return;
    finishing = null;
    if (!groups.some((group) => edits[group.id]?.error)) {
      dismiss();
      return;
    }
    await tick();
    manager?.querySelector<HTMLButtonElement>('.rename-error button')?.focus();
  }

  async function move(index: number, dir: number) {
    const other = ordered[index + dir];
    const current = ordered[index];
    if (!other || !current) return;
    const place = (id: string, position: number) => intents.run(`group-patch:${id}:${position}`, (key) => patchGroup(id, { position }, key));
    await guarded('Не удалось изменить порядок', async () => {
      await place(current.id, other.position);
      try {
        await place(other.id, current.position);
      } catch (err) {
        // Вторая половина обмена не дошла: первую возвращаем, иначе у двух групп одна позиция.
        await place(current.id, current.position).catch(() => undefined);
        throw err;
      }
    });
  }

  async function remove(id: string) {
    if (await guarded('Не удалось удалить группу', () => intents.run(`group-delete:${id}`, (key) => deleteGroup(id, key)))) confirmId = '';
  }
</script>

<Sheet open title="Группы" subtitle="Порядок здесь совпадает с порядком в списке сессий." onclose={dismiss} onrevive={() => { dismissed = false; }}>
  <div class="manager" bind:this={manager} oninput={() => finishing = null}>
    {#each ordered as group, index (group.id)}
      <div class="group">
        <button type="button" class="icon-toggle" aria-label={`Значок группы ${group.name}: ${iconLabel(group.icon)}`} aria-expanded={picking === group.id} onclick={() => (picking = picking === group.id ? '' : group.id)}><Icon name={groupIcon(group.icon)} /></button>
        <input
          aria-label={`Название ${group.name}`}
          aria-invalid={edits[group.id]?.error ? 'true' : undefined}
          value={edits[group.id]?.value ?? group.name}
          oninput={(event) => edit(group.id, group.name, event.currentTarget.value)}
          onkeydown={(event) => {
            if (event.key === 'Enter' && !event.isComposing) {
              event.preventDefault();
              void rename(group.id, true);
            }
          }}
          onblur={() => void rename(group.id)}
        />
        <div class="controls">
          <span class="count">{sessions(group.id)}</span>
          <IconButton filled icon="up" label="Выше" inert={index === 0} onclick={() => void move(index, -1)} />
          <IconButton filled icon="down" label="Ниже" inert={index === ordered.length - 1} onclick={() => void move(index, 1)} />
          <IconButton filled icon="trash" label="Удалить" onclick={() => (confirmId = group.id)} />
        </div>
        {#if edits[group.id]?.error}
          <div class="rename-error">
            <p class="error" role="alert">{edits[group.id]?.error}</p>
            <Button onclick={() => void rename(group.id, true)}>Повторить</Button>
          </div>
        {/if}
        {#if picking === group.id}
          <IconPicker value={group.icon} label={`Значок группы ${group.name}`} onpick={(next) => void setIcon(group.id, next)} />
        {/if}
        {#if confirmId === group.id}
          <div class="confirm" role="alert">
            <p>Удалить группу «{group.name}»? Сессии останутся в списке</p>
            <div class="actions">
              <span class="danger"><Button variant="primary" onclick={() => void remove(group.id)}>Подтвердить удаление</Button></span>
              <Button onclick={() => (confirmId = '')}>Отмена</Button>
            </div>
          </div>
        {/if}
      </div>
    {/each}
    <p class="note">Название сохраняется по Enter или когда фокус уходит из поля.</p>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    <form onsubmit={(event) => { event.preventDefault(); void add(); }}>
      <button type="button" class="icon-toggle" aria-label={`Значок новой группы: ${iconLabel(icon)}`} aria-expanded={picking === 'new'} onclick={() => (picking = picking === 'new' ? '' : 'new')}><Icon name={icon} /></button>
      <Field label="Новая группа">
        {#snippet children({ id })}<input {id} bind:value={name} aria-label="Название группы" placeholder="Название группы" />{/snippet}
      </Field>
      {#if creating}
        <Button disabled={true} reason="Группа создаётся">Создаю…</Button>
      {:else}
        <Button type="submit">Создать</Button>
      {/if}
      {#if picking === 'new'}
        <IconPicker value={icon} label="Значок новой группы" onpick={(next) => (icon = next)} />
      {/if}
    </form>
    <div class="done"><Button variant="primary" busy={finishing !== null} onclick={finish}>Готово</Button></div>
  </div>
</Sheet>

<style>
  .manager { display: flex; flex-direction: column; gap: var(--s4); }
  .group { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s3); padding: var(--s3); border-radius: var(--radius-card); background: var(--raised); }
  .group > input { flex: 1 1 calc(var(--gauge-width) * 2); min-width: 0; min-height: var(--target); padding: var(--s4) var(--s8); border: var(--s0); border-radius: var(--radius-pill); background: var(--chat-bg); color: var(--text); font-size: var(--fs-input); }
  .rename-error { display: flex; flex: 1 1 100%; gap: var(--s3); flex-wrap: wrap; align-items: center; }
  .controls { display: flex; flex: 1 1 auto; align-items: center; justify-content: flex-end; gap: var(--s2); }
  .count { flex: 1; color: var(--muted); font-size: var(--fs-sm); white-space: nowrap; }
  .confirm { display: flex; flex: 1 1 100%; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--s4); padding: var(--s4) var(--s6); border-radius: var(--radius-card); background: var(--danger-soft); }
  .confirm p { margin: 0; flex: 1 1 calc(var(--gauge-width) * 2); overflow-wrap: anywhere; font-size: var(--fs-meta); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s3); }
  .danger { --accent: var(--danger); --accent-ink: var(--bg); display: contents; }
  .note { margin: 0; color: var(--muted); font-size: var(--fs-sm); }
  .error { margin: 0; color: var(--danger); font-size: var(--fs-sm); }
  form { display: flex; flex-wrap: wrap; align-items: flex-end; gap: var(--s3); }
  .icon-toggle { flex: none; display: inline-flex; align-items: center; justify-content: center; width: var(--target); height: var(--target); border: var(--s0); border-radius: var(--radius-round); background: var(--chat-bg); color: var(--secondary); }
  .icon-toggle[aria-expanded='true'] { background: var(--accent); color: var(--accent-ink); }
  @media (hover: hover) and (pointer: fine) { .icon-toggle:not([aria-expanded='true']):hover { background: var(--hover); } }
  form > :global(.field) { flex: 1; }
  .done { display: flex; justify-content: flex-end; }
</style>
