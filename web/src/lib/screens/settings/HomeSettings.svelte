<script lang="ts">
  import { onMount } from 'svelte';
  import { ApiError } from '#lib/api/http.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { putLimitDisplay, type LimitDisplay, type LimitViewKind } from '#lib/limits/api.js';
  import { moveSubscription, orderedSubscriptions, setHidden, setName } from '#lib/limits/display.js';
  import { detectedName, displayName, NAME_MAX_CHARS, subscriptionPlan } from '#lib/limits/names.js';
  import { NOTE_DAY_RANGE, noteDays } from '#lib/limits/registry.js';
  import { limitDisplay, loadLimitDisplay, setDisplay } from '#lib/limits/store.svelte.js';
  import { buildOverview } from '#lib/limits/subscriptions.js';
  import SubscriptionLogo from '#lib/limits/SubscriptionLogo.svelte';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import { connectionStale } from '#lib/sync/stale.svelte.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import Icon from '#lib/ui/Icon.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';

  let ready = $state(false);
  let error = $state('');
  let runtime = $state<Runtime | null>(null);
  let dragging = $state('');
  /** Отказ хаба по названиям встаёт у поля, которое правили последним. */
  let renamed = '';
  let nameError = $state<{ id: string; text: string } | null>(null);

  const display = $derived(limitDisplay.display);
  const subscriptions = $derived(orderedSubscriptions(limitDisplay.registry, display));
  const now = $derived.by(() => { void ticker.second; return connectionStale.now(); });
  const limits = $derived(runtime?.list.limits ?? []);
  const withData = $derived(new Set(
    buildOverview({ registry: limitDisplay.registry, limits, billing: null, thresholds: limitThresholds, display, now })
      .pairs.filter((pair) => pair.hasData).map((pair) => pair.id)
  ));

  async function load() {
    error = '';
    ready = await loadLimitDisplay();
    if (!ready) error = 'Не удалось загрузить настройки главного экрана. Повторите при восстановлении связи';
  }
  onMount(() => {
    void load();
    void browserRuntime().then((value) => { runtime = value; }).catch(() => undefined);
    return ticker.retain();
  });

  /** Хаб получает настройку целиком; пока идёт запрос, следующая правка ждёт и уходит самой свежей. */
  let confirmed: LimitDisplay | null = null;
  let queued: LimitDisplay | null = null;
  let sending = false;

  async function save(next: LimitDisplay) {
    confirmed ??= limitDisplay.display;
    setDisplay(next);
    queued = next;
    if (sending) return;
    sending = true;
    error = '';
    nameError = null;
    try {
      while (queued) {
        const body: LimitDisplay = queued;
        queued = null;
        const answer = await putLimitDisplay(body, crypto.randomUUID());
        confirmed = answer;
        // Ответ хаба нормализован; более новую правку он не перетирает.
        if (!queued) setDisplay(answer);
      }
    } catch (err) {
      queued = null;
      // Неудачная правка не должна оставаться на экране: возвращаем последнее сохранённое.
      setDisplay(confirmed ?? limitDisplay.display);
      if (err instanceof ApiError && err.details?.field === 'names' && renamed) nameError = { id: renamed, text: err.message };
      else error = err instanceof ApiError && err.status === 404
        ? 'Хаб ещё не умеет сохранять эти настройки: обновите его'
        : err instanceof ApiError ? err.message : 'Не удалось сохранить настройку. Повторите при восстановлении связи';
    } finally {
      sending = false;
      confirmed = null;
    }
  }

  function rename(id: string, input: HTMLInputElement) {
    input.value = input.value.trim();
    if (input.value === (display.names?.[id] ?? '')) return;
    renamed = id;
    void save(setName(display, id, input.value));
  }

  function note<K extends keyof LimitDisplay['notes']>(kind: K, change: Partial<LimitDisplay['notes'][K]>) {
    void save({ ...display, notes: { ...display.notes, [kind]: { ...display.notes[kind], ...change } } });
  }

  function days(kind: 'payment' | 'login', input: HTMLInputElement) {
    const value = noteDays(kind, Number(input.value));
    if (input.value.trim() === '' || value === null) {
      input.value = String(display.notes[kind].days);
      const { min, max } = NOTE_DAY_RANGE[kind];
      error = `Введите целое число дней от ${min} до ${max}`;
      return;
    }
    if (value !== display.notes[kind].days) note(kind, { days: value });
  }

  // Перетаскивание: порядок меняется на ходу, сохраняется один раз по отпусканию.
  function dragStart(event: PointerEvent, id: string) {
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    confirmed ??= display;
    dragging = id;
  }
  function dragMove(event: PointerEvent) {
    if (!dragging) return;
    const over = document.elementFromPoint(event.clientX, event.clientY)?.closest<HTMLElement>('[data-subscription]')?.dataset.subscription;
    if (!over || over === dragging) return;
    const ids = subscriptions.map((item) => item.id);
    setDisplay(moveSubscription(limitDisplay.registry, display, dragging, ids.indexOf(over) - ids.indexOf(dragging)));
  }
  function dragEnd() {
    if (!dragging) return;
    dragging = '';
    void save(limitDisplay.display);
  }
</script>

<section data-home-settings>
  {#if error}<p class="error" role="alert">{error}</p>{#if !ready}<button type="button" onclick={load}>Повторить</button>{/if}{/if}
  {#if ready}
    <h3 class="title">Лимиты на главном</h3>
    <Segmented name="limit-view" label="Лимиты на главном" options={[{ value: 'icons', label: 'Значки' }, { value: 'line', label: 'Строка' }, { value: 'cards', label: 'Карточки' }, { value: 'hidden', label: 'Скрыть' }]} bind:value={() => display.view, (value) => void save({ ...display, view: value as LimitViewKind })} />

    <h3 class="title">Подписки</h3>
    <p class="note">Порядок меняется перетаскиванием или кнопками</p>
    <ul class="card">
      {#each subscriptions as item, index (item.id)}
        {@const plan = subscriptionPlan(limits, item.id)}
        {@const title = displayName(item, display.names, plan)}
        <li data-subscription={item.id} class:dragging={dragging === item.id}>
          <div class="head">
            <button type="button" class="grip" aria-label="Перетащить {title}" title="Перетащить" onpointerdown={(event) => dragStart(event, item.id)} onpointermove={dragMove} onpointerup={dragEnd} onpointercancel={dragEnd}><Icon name="grip" /></button>
            <SubscriptionLogo vendor={item.vendor} name={title} size="small" />
            <span class="name">
              <span>{title}</span>
              {#if !withData.has(item.id)}<small>сейчас нет данных, на главном не видна</small>{/if}
            </span>
            <span class="moves">
              {#if index > 0}<IconButton icon="up" label="Выше: {title}" onclick={() => void save(moveSubscription(limitDisplay.registry, display, item.id, -1))} />{:else}<IconButton icon="up" label="{title} уже первая" inert />{/if}
              {#if index < subscriptions.length - 1}<IconButton icon="down" label="Ниже: {title}" onclick={() => void save(moveSubscription(limitDisplay.registry, display, item.id, 1))} />{:else}<IconButton icon="down" label="{title} уже последняя" inert />{/if}
            </span>
            <Toggle label="Показывать {title}" hideLabel bind:checked={() => !display.hidden.includes(item.id), (value) => void save(setHidden(display, item.id, !value))} />
          </div>
          <label class="field">
            <span>Название</span>
            <input type="text" maxlength={NAME_MAX_CHARS} autocomplete="off" aria-label="Название подписки {item.label}" aria-invalid={nameError?.id === item.id ? 'true' : undefined}
              placeholder={detectedName(item, plan)} value={display.names?.[item.id] ?? ''} onchange={(event) => rename(item.id, event.currentTarget)} />
          </label>
          {#if nameError?.id === item.id}<p class="error" role="alert">{nameError.text}</p>{/if}
        </li>
      {/each}
    </ul>

    <h3 class="title">Строки под лимитами</h3>
    <div class="card">
      {#each [{ kind: 'payment' as const, title: 'Оплата подписки', field: 'За сколько дней до оплаты' }, { kind: 'login' as const, title: 'Конец входа', field: 'За сколько дней до конца входа' }] as row (row.kind)}
        <div class="setting" data-note-setting={row.kind}>
          <Toggle block label={row.title} bind:checked={() => display.notes[row.kind].enabled, (value) => note(row.kind, { enabled: value })} />
          {#if display.notes[row.kind].enabled}
            <label class="days">
              <span>{row.field}</span>
              <input type="number" min={NOTE_DAY_RANGE[row.kind].min} max={NOTE_DAY_RANGE[row.kind].max} step="1" inputmode="numeric" value={display.notes[row.kind].days} onchange={(event) => days(row.kind, event.currentTarget)} />
            </label>
          {/if}
        </div>
      {/each}
      <div class="setting" data-note-setting="credits">
        <Toggle block label="Сбросы лимитов Codex" bind:checked={() => display.notes.credits.enabled, (value) => note('credits', { enabled: value })} />
      </div>
    </div>
  {:else if !error}
    <p>Загружаю настройки главного экрана…</p>
  {/if}
</section>

<style>
  .title { margin: var(--s8) var(--s6) var(--s4); color: var(--secondary); font-size: var(--fs-sm); font-weight: var(--weight-semibold); }
  .title:first-of-type { margin-top: var(--s0); }
  .note { margin: var(--s0) var(--s6) var(--s4); color: var(--muted); font-size: var(--fs-sm); }
  .card { margin: var(--s0); padding: var(--s2) var(--s6); border-radius: var(--radius-card); background: var(--surface); list-style: none; }
  li { padding: var(--s3) var(--s0); }
  .head { display: flex; align-items: center; gap: var(--s4); }
  li + li, .setting + .setting { border-top: var(--hairline) solid var(--line); }
  li.dragging { background: var(--selected); }
  .grip { display: inline-flex; flex: none; align-items: center; justify-content: center; min-width: var(--target); min-height: var(--target); margin-inline-start: calc(var(--s6) * -1); padding: var(--s0); border: 0; background: var(--transparent); color: var(--muted); cursor: grab; touch-action: none; }
  .name { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: var(--s1); overflow-wrap: anywhere; }
  small { color: var(--muted); font-size: var(--fs-sm); }
  .moves { display: flex; flex: none; }
  .setting { padding: var(--s4) var(--s2); }
  .days { display: flex; align-items: center; justify-content: space-between; gap: var(--s4); color: var(--secondary); font-size: var(--fs-meta); }
  .days input { width: calc(var(--target) * 2); box-sizing: border-box; min-height: var(--target); padding: var(--s5) var(--s6); border: 0; border-radius: var(--radius); background: var(--raised); color: inherit; font-size: var(--fs-input); }
  .field { display: flex; align-items: center; gap: var(--s4); padding-block-end: var(--s3); color: var(--secondary); font-size: var(--fs-meta); }
  .field input { flex: 1; min-width: 0; box-sizing: border-box; min-height: var(--target); padding: var(--s5) var(--s6); border: 0; border-radius: var(--radius); background: var(--raised); color: var(--text); font-size: var(--fs-input); }
  .field input[aria-invalid='true'] { outline: var(--focus-width) solid var(--danger); }
  li .error { margin: var(--s0) var(--s0) var(--s3); }
</style>
