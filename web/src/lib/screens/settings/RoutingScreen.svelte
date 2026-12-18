<script lang="ts">
  /** Встроен в раздел экрана настроек: без своей шапки и без `main`. */
  let { embedded = false, active = true, onpending, goEnabled = goControlsEnabled() }: {
    embedded?: boolean;
    active?: boolean;
    onpending?: (pending: boolean) => void;
    goEnabled?: boolean;
  } = $props();
  import { onMount, untrack } from 'svelte';
  import { flip } from 'svelte/animate';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { getRoutingPolicy, getSpawnWhitelist, listMachines, putRoutingPolicy } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import { effortLabel } from '#lib/format/labels.js';
  import { KIMI_DEFAULT_THRESHOLDS } from '#lib/limits/registry.js';
  import ModelPicker from '#lib/models/ModelPicker.svelte';
  import { limitDisplay, loadLimitDisplay } from '#lib/limits/store.svelte.js';
  import { durationMs, easing } from '#lib/motion.js';
  import { catalogTitles, pairName } from '#lib/routing/decision.js';
  import Button from '#lib/ui/Button.svelte';
  import ConfirmDialog from '#lib/ui/ConfirmDialog.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import Pill from '#lib/ui/Pill.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Select from '#lib/ui/Select.svelte';
  import ChipToggle from '#lib/ui/ChipToggle.svelte';
  import SecondaryHeader from '../SecondaryHeader.svelte';
  import RoutingPreview from './RoutingPreview.svelte';
  import GoSubscriptionPicker from '#lib/go/GoSubscriptionPicker.svelte';
  import { getGoAccounts, goAccountsUnavailable } from '#lib/go/api.js';
  import { goDeclaredModels } from '#lib/go/inventory.js';
  import { goControlsEnabled } from '#lib/go/release.js';
  import type { GoAccountsView, GoChoice } from '#lib/go/types.js';
  import { isGoRouteTarget, projectGoViewForRule } from '#lib/routing/goView.js';
  import { harnessOptions, mergeCatalog, modelOptions, type CatalogHarness, type WhitelistEntry } from './spawnWhitelist.js';
  import {
    EXPECTED_MINUTES, LEVELS, MAX_CANDIDATES, MAX_TASK_TYPES, NOT_IN_WHITELIST, addCandidate, addTask, allowedByWhitelist, fromPolicy, isDirty,
    issuesAt, moveCandidate, removeCandidate, removeTask, toPolicy, uid, validate, visibleWindows, type Draft, type DraftCandidate, type DraftTask, type Policy
  } from './routingPolicy.js';
  import '../secondary.css';

  type View = { policy?: Policy | null; revision: number; builtin: Policy };

  let runtime = $state<Runtime | null>(null);
  let view = $state<View | null>(null);
  let draft = $state<Draft | null>(null);
  let catalog = $state<CatalogHarness[]>([]);
  let machines = $state<{ harnesses: { id: string; models: { id: string; title: string }[] }[] }[]>([]);
  let whitelist = $state<WhitelistEntry[]>([]);
  let loadError = $state('');
  let saveError = $state('');
  let notice = $state('');
  let busy = $state(false);
  let conflict = $state(false);
  let confirmingReset = $state(false);
  let status = $state<HTMLParagraphElement>();
  let addErrors = $state<Record<string, string>>({});
  let picks = $state<Record<string, { harness: string; model: string }>>({});
  let excludeInput = $state<Record<string, string>>({});
  let unlimitedInput = $state('');
  let goView = $state<GoAccountsView | null>(null);
  let goLoading = $state(false);
  let goUnavailable = $state(false);
  let goLoaded = false;

  const saved = $derived(view ? (view.policy ?? view.builtin) : null);
  const builtinActive = $derived(view !== null && (view.policy ?? null) === null);
  const issues = $derived(draft ? validate(draft) : []);
  const dirty = $derived(draft !== null && saved !== null && isDirty(draft, saved));
  // Каталог правил дополняют объявления именованных пар Go: новая модель,
  // которой ещё нет в общем каталоге машин, выбирается на своём харнессе.
  const ruleCatalog = $derived.by(() => {
    const out = catalog.map((item) => ({ ...item, models: item.models.map((model) => ({ ...model })) }));
    if (!goView) return out;
    const byHarness: Record<string, CatalogHarness> = {};
    for (const item of out) byHarness[item.id] = item;
    const seen: Record<string, boolean> = {};
    for (const account of goView.accounts) {
      for (const consumer of account.consumers) {
        const key = `${consumer.machine_id}|${consumer.harness}`;
        if (seen[key]) continue;
        seen[key] = true;
        const declared = goDeclaredModels(goView, consumer.machine_id, consumer.harness);
        if (declared.length === 0) continue;
        let slot = byHarness[consumer.harness];
        if (!slot) {
          slot = { id: consumer.harness, title: consumer.harness, models: [] };
          out.push(slot);
          byHarness[consumer.harness] = slot;
        }
        for (const model of declared) {
          if (!slot.models.some((item) => item.id === model.model)) {
            slot.models.push({ id: model.model, title: model.model, free: null, benchmarks: null });
          }
        }
      }
    }
    return out;
  });
  const titles = $derived(catalogTitles(machines));
  const registry = $derived(limitDisplay.registry);
  const harnesses = $derived(harnessOptions(ruleCatalog));
  const firstPair = $derived({ harness: ruleCatalog[0]?.id ?? 'claude_code', model: 'default' });
  const pairOptions = $derived(
    draft
      ? [...new Set(draft.tasks.flatMap((task) => task.candidates.map((candidate) => `${candidate.harness}/${candidate.model}`)))]
      : []
  );

  function accept(next: View) {
    view = next;
    draft = fromPolicy(next.policy ?? next.builtin);
    conflict = false;
    saveError = '';
  }

  // При возврате обновляем и белый список, но не подменяем исходную ревизию правок.
  let loadId = 0;
  async function load(discard = false) {
    const id = ++loadId;
    loadError = '';
    try {
      const [policy, list, machineList] = await Promise.all([
        getRoutingPolicy(),
        getSpawnWhitelist(),
        listMachines(),
        // Подписи и окна подписок — из реестра; запасной реестр тоже годится.
        limitDisplay.loaded ? Promise.resolve() : loadLimitDisplay()
      ]);
      if (id !== loadId) return;
      catalog = mergeCatalog(machineList.data);
      machines = machineList.data;
      whitelist = list.data.entries;
      const next = policy.data as View;
      if (busy || (view && next.revision < view.revision)) return;
      if (dirty && !discard) {
        if (view && next.revision !== view.revision) conflict = true;
      } else accept(next);
    } catch {
      if (id !== loadId) return;
      loadError = 'Не удалось загрузить политику маршрутизации. Повторите при восстановлении связи';
    }
  }

  $effect(() => { onpending?.(dirty || busy); });
  $effect(() => {
    if (active && goEnabled && !goLoaded) {
      goLoaded = true;
      void loadGoAccounts();
    }
  });
  $effect(() => {
    if (active) untrack(() => void load());
    else confirmingReset = false;
  });

  onMount(() => {
    browserRuntime().then((rt) => (runtime = rt)).catch(() => undefined);
  });

  // Политику сохранили в другом окне: чистый черновик перечитывается, правки ждут решения владельца.
  $effect(() => {
    const revision = runtime?.list.routingRevision ?? null;
    if (!active || revision === null || !view || revision <= view.revision || busy) return;
    if (dirty) conflict = true;
    else void reloadQuietly();
  });

  async function loadGoAccounts() {
    if (!goEnabled) return;
    goLoading = true;
    try {
      goView = (await getGoAccounts()).data;
      goUnavailable = false;
    } catch (err) {
      goUnavailable = true;
      // Старый хаб отвечает 404/405: сохранённый выбор остаётся на месте.
      if (goAccountsUnavailable(err)) goView = null;
    } finally {
      goLoading = false;
    }
  }

  function showGoPicker(candidate: DraftCandidate): boolean {
    return goEnabled && isGoRouteTarget(candidate.harness, candidate.model);
  }

  function hasGoChoice(candidate: DraftCandidate): boolean {
    return candidate.goChoice.kind !== 'absent' || candidate.goRaw !== undefined;
  }

  function incompatibleGo(candidate: DraftCandidate): boolean {
    return hasGoChoice(candidate) && !isGoRouteTarget(candidate.harness, candidate.model);
  }

  function clearCandidateGo(candidate: DraftCandidate): void {
    candidate.goChoice = { kind: 'absent' };
    candidate.goRaw = undefined;
  }

  async function reloadQuietly() {
    try {
      const next = (await getRoutingPolicy()).data as View;
      if (!view || next.revision <= view.revision || busy) return;
      if (dirty) { conflict = true; return; }
      accept(next);
      notice = 'Политика обновлена из другого окна';
    } catch {
      // останется прежняя ревизия; сохранение ответит конфликтом
    }
  }

  function cancelEdits() {
    if (conflict) void load(true);
    else if (view) accept(view);
    // Кнопка отмены исчезнет вместе с панелью.
    status?.focus();
  }

  async function send(policy: Policy | null) {
    if (!view || busy || conflict) return;
    busy = true;
    saveError = '';
    notice = '';
    try {
      const answer = await putRoutingPolicy({ policy, revision: view.revision }, crypto.randomUUID());
      accept(answer.data as View);
      notice = policy === null ? 'Действует встроенная политика' : 'Политика сохранена';
    } catch (err) {
      if (err instanceof ApiError && err.code === 'routing_policy_conflict') conflict = true;
      else saveError = errorText(err, 'Не удалось сохранить политику. Повторите при восстановлении связи');
    } finally {
      busy = false;
    }
  }

  function update(next: Draft | string, at: string) {
    if (typeof next === 'string') addErrors = { ...addErrors, [at]: next };
    else {
      addErrors = { ...addErrors, [at]: '' };
      draft = next;
    }
  }

  function pickFor(task: DraftTask): { harness: string; model: string } {
    return picks[task.uid] ?? firstPair;
  }

  function firstModel(harness: string): string | undefined {
    return catalog.find((item) => item.id === harness)?.models[0]?.id;
  }

  function allowed(candidate: DraftCandidate): boolean {
    return allowedByWhitelist(whitelist, candidate.harness, candidate.model, firstModel(candidate.harness));
  }

  /** Опции с текущим значением, даже если каталог машин его не знает. */
  function withCurrent(options: { value: string; label: string }[], value: string): { value: string; label: string }[] {
    return options.some((item) => item.value === value) ? options : [...options, { value, label: value }];
  }

  const EFFORTS = ['', 'low', 'medium', 'high', 'xhigh', 'max'];
  const effortOptions = EFFORTS.map((value) => ({ value, label: value ? effortLabel(value) : 'По уровню или по умолчанию' }));

  // Перетаскивание: указатель ведёт кандидата по списку, соседи едут следом (flip).
  let dragging = $state<{ task: string; candidate: string } | null>(null);
  function dragStart(event: PointerEvent, task: DraftTask, candidate: DraftCandidate) {
    if (event.button !== 0) return;
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    dragging = { task: task.uid, candidate: candidate.uid };
    event.preventDefault();
  }
  function dragMove(event: PointerEvent) {
    if (!dragging || !draft) return;
    const task = draft.tasks.find((item) => item.uid === dragging!.task);
    if (!task) return;
    const rows = [...document.querySelectorAll<HTMLElement>(`[data-task="${task.uid}"] [data-candidate]`)];
    const from = task.candidates.findIndex((item) => item.uid === dragging!.candidate);
    let to = rows.findIndex((row) => {
      const box = row.getBoundingClientRect();
      return event.clientY < box.top + box.height / 2;
    });
    if (to < 0) to = rows.length - 1;
    else if (to > from) to -= 1;
    if (from >= 0 && to !== from) draft = moveCandidate(draft, task.uid, from, to);
  }
  function dragEnd() {
    dragging = null;
  }

  function addExclude(candidate: DraftCandidate) {
    const value = (excludeInput[candidate.uid] ?? '').trim();
    if (!value) return;
    if (!candidate.exclude.includes(value)) candidate.exclude = [...candidate.exclude, value];
    excludeInput = { ...excludeInput, [candidate.uid]: '' };
  }

  function addUnlimited() {
    const value = unlimitedInput.trim();
    if (!draft || !value) return;
    if (!draft.unlimited.includes(value)) draft.unlimited = [...draft.unlimited, value];
    unlimitedInput = '';
  }

  // Браузер может оставить видимой только часть кнопки. Прокручиваем и подпись,
  // в том числе когда панель появилась или перенеслась на дополнительную строку.
  function keepFocusVisible(body: HTMLElement) {
    function reveal() {
      const active = document.activeElement;
      if (!(active instanceof HTMLElement) || !body.contains(active) || !active.matches(':focus-visible')) return;
      const group = active.closest<HTMLElement>('.row, .field, label');
      const target = group && group.offsetHeight < body.clientHeight ? group : active;
      target.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
    }
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(reveal);
    observer?.observe(body);
    body.addEventListener('focusin', reveal);
    return {
      destroy() {
        observer?.disconnect();
        body.removeEventListener('focusin', reveal);
      }
    };
  }

  function numberOrNull(value: string): number | null {
    if (value.trim() === '') return null;
    const parsed = Number(value.replace(',', '.'));
    return Number.isFinite(parsed) ? parsed : Number.NaN;
  }

</script>

<svelte:element this={embedded ? 'div' : 'main'} id={embedded ? undefined : 'main'} tabindex={embedded ? undefined : -1} data-secondary-ready={!embedded && view ? '' : undefined} data-embedded={embedded ? '' : undefined} data-routing-editor>
  {#if !embedded}<SecondaryHeader title="Маршрутизация" subtitle="Делегирование" back={{ path: '/settings', label: 'К настройкам' }} />{/if}
  {#snippet policyActions()}
    <div class="actions" data-role="policy-actions">
      {#if saveError}<p class="error" role="alert">{saveError}</p>{/if}
      {#if notice && !dirty}<p class="note" role="status">{notice}</p>{/if}
      <span class="action">
        {#if busy}
          <Button variant="primary" disabled reason="Сохраняю…">Сохранить</Button>
        {:else if conflict}
          <Button variant="primary" disabled reason="Загрузите политику заново">Сохранить</Button>
        {:else if !dirty}
          <Button variant="primary" disabled reason="Нет изменений">Сохранить</Button>
        {:else if issues.length > 0}
          <Button variant="primary" disabled reason="Исправьте ошибки выше: {issues.length}">Сохранить</Button>
        {:else}
          <Button variant="primary" onclick={() => void send(toPolicy(draft!))}>Сохранить</Button>
        {/if}
      </span>
      {#if dirty && !busy}<span class="action"><Button onclick={cancelEdits}>Отменить правки</Button></span>{/if}
      <span class="action">
        {#if conflict && !builtinActive}
          <Button disabled reason="Загрузите политику заново">Сбросить к встроенной</Button>
        {:else if builtinActive}
          <Button disabled reason="Уже действует встроенная политика">Сбросить к встроенной</Button>
        {:else}
          <Button onclick={() => (confirmingReset = true)}>Сбросить к встроенной</Button>
        {/if}
      </span>
    </div>
  {/snippet}
  <div class="secondary-body" use:keepFocusVisible><div class="secondary-content">
    {#if loadError}<p class="error" role="alert">{loadError}</p><button type="button" onclick={() => void load()}>Повторить</button>{/if}
    {#if !draft && !loadError}<p>Загружаю политику…</p>{/if}
    {#if draft && view}
      <p class="lead">Какой исполнитель берёт задачу каждого типа. Хаб идёт по кандидатам сверху вниз и берёт первого, кому хватает лимитов и свободных мест.</p>
      <p class="status" data-role="policy-status" tabindex="-1" bind:this={status}>
        {#if builtinActive}<Pill color="accent">Действует встроенная политика</Pill> Правки сохранятся как своя политика{:else}Своя политика · ревизия {view.revision}{/if}
      </p>
      {#if conflict}
        <div class="conflict" role="alert" data-role="policy-conflict">
          <p>Политику изменили в другом окне</p>
          <Button variant="primary" onclick={() => void load(true)}>Загрузить заново</Button>
          <p class="note">Ваши несохранённые правки пропадут</p>
        </div>
      {/if}

      <section aria-labelledby="types-title">
        <h2 id="types-title">Типы задач</h2>
        {#each draft.tasks as task (task.uid)}
          {@const taskIssues = issuesAt(issues, `task:${task.uid}`)}
          <article class="task" data-task={task.uid} data-task-key={task.key}>
            <div class="task-head">
              <label class="field"><span>Название</span><input type="text" bind:value={task.title} aria-label="Название типа {task.key}" /></label>
              <label class="field key"><span>Ключ</span><input type="text" bind:value={task.key} aria-label="Ключ типа {task.title}" spellcheck="false" autocapitalize="off" /></label>
            </div>
            <div class="expected">
              <label class="field small"><span>Ожидаемая длительность, мин</span><input type="number" inputmode="numeric" min={EXPECTED_MINUTES.min} max={EXPECTED_MINUTES.max} placeholder={String(EXPECTED_MINUTES.default)} value={task.expectedMinutes ?? ''} aria-describedby="expected-note-{task.uid}" oninput={(event) => (task.expectedMinutes = numberOrNull(event.currentTarget.value))} /></label>
              <p class="note" id="expected-note-{task.uid}">Кандидат пропускается, если за это время расход его лимита по прогнозу перейдёт порог. Пусто — {EXPECTED_MINUTES.default} минут</p>
            </div>
            {#each taskIssues as message (message)}<p class="error" role="alert">{message}</p>{/each}
            <ol class="candidates" aria-label="Кандидаты «{task.title}» по порядку">
              {#each task.candidates as candidate, index (candidate.uid)}
                {@const name = pairName(candidate.harness, candidate.model, titles)}
                {@const candidateIssues = issuesAt(issues, `candidate:${candidate.uid}`)}
                <li class="candidate" data-candidate={candidate.uid} data-pair="{candidate.harness}/{candidate.model}" class:dragging={dragging?.candidate === candidate.uid} animate:flip={{ duration: () => durationMs('--duration-row-fold'), easing: easing('--ease-row-fold') }}>
                  <div class="row">
                    <button type="button" class="grip" aria-label="Перетащить {name}" title="Перетащить" onpointerdown={(event) => dragStart(event, task, candidate)} onpointermove={dragMove} onpointerup={dragEnd} onpointercancel={dragEnd}><Icon name="grip" /></button>
                    <span class="order">{index + 1}</span>
                    <span class="name">{name}<small>{candidate.harness}{candidate.effort ? ` · ${effortLabel(candidate.effort).toLocaleLowerCase('ru-RU')}` : ''}</small></span>
                    <div class="moves">
                      {#if index > 0}<IconButton icon="up" label="Поднять {name}" onclick={() => (draft = moveCandidate(draft!, task.uid, index, index - 1))} />{:else}<IconButton icon="up" label="{name} уже первый" inert />{/if}
                      {#if index < task.candidates.length - 1}<IconButton icon="down" label="Опустить {name}" onclick={() => (draft = moveCandidate(draft!, task.uid, index, index + 1))} />{:else}<IconButton icon="down" label="{name} уже последний" inert />{/if}
                      <IconButton icon="trash" label="Убрать {name}" onclick={() => (draft = removeCandidate(draft!, task.uid, candidate.uid))} />
                    </div>
                  </div>
                  {#if !allowed(candidate)}<p class="warn" data-role="not-whitelisted"><Pill color="amber">{NOT_IN_WHITELIST}</Pill></p>{/if}
                  {#each candidateIssues as message (message)}<p class="error" role="alert">{message}</p>{/each}
                  {#if goEnabled && incompatibleGo(candidate)}
                    <div class="warn go-incompatible" data-role="go-choice-incompatible" role="alert">
                      <p>Сохранённый выбор подписки Go не подходит выбранным агенту и модели. Сохранение заблокировано: выберите модель OpenCode Go на Pi или OpenCode либо очистите выбор.</p>
                      <Button onclick={() => clearCandidateGo(candidate)}>Очистить выбор подписки Go</Button>
                    </div>
                  {/if}
                  <details class="more">
                    <summary>Настройки кандидата</summary>
                    <div class="grid">
                      <Select label="Агент" options={withCurrent(harnesses, candidate.harness)} bind:value={candidate.harness} />
                      <ModelPicker label="Модель" harness={candidate.harness} options={modelOptions(ruleCatalog, candidate.harness)} bind:value={candidate.model} />
                      {#if showGoPicker(candidate)}
                        {@const goProjection = projectGoViewForRule(goView, candidate)}
                        <div class="go-choice" data-route-go={candidate.uid}>
                          <GoSubscriptionPicker
                            enabled
                            view={goProjection.view}
                            scope={goProjection.scope}
                            value={candidate.goChoice}
                            onchange={(next: GoChoice) => {
                              candidate.goChoice = next;
                              candidate.goRaw = undefined;
                            }}
                            loading={goLoading}
                            unavailable={goUnavailable}
                          />
                          {#if candidate.goRaw !== undefined}
                            <p class="note" data-role="go-choice-unknown">Сохранённый выбор подписки Go не распознан. Он сохранится без изменений, пока вы не выберете другой.</p>
                          {/if}
                        </div>
                      {/if}
                      <Select label="Усилие" options={effortOptions} bind:value={candidate.effort} />
                      <div class="levels" role="group" aria-label="Уровни задачи">
                        <span class="label">Уровни (пусто — любые)</span>
                        <div class="chips">
                          {#each LEVELS as level (level)}
                            <ChipToggle label={effortLabel(level)} checked={candidate.levels.includes(level)} onchange={(on) => (candidate.levels = on ? [...candidate.levels, level] : candidate.levels.filter((item) => item !== level))} />
                          {/each}
                        </div>
                      </div>
                      <div class="nudge">
                        <Segmented name="nudge-{candidate.uid}" label="Автопинок" options={[{ value: 'off', label: 'Выкл' }, { value: 'on', label: 'Вкл' }, { value: 'max', label: 'С пределом' }]} bind:value={candidate.nudge} />
                        {#if candidate.nudge === 'max'}
                          <label class="field small"><span>Толчков не больше</span><input type="number" inputmode="numeric" min="1" max="10" bind:value={candidate.maxNudges} /></label>
                        {/if}
                      </div>
                      <label class="field small"><span>Сторож, минут (пусто — без сторожа)</span><input type="number" inputmode="numeric" min="5" max="1440" value={candidate.watchdog ?? ''} oninput={(event) => (candidate.watchdog = numberOrNull(event.currentTarget.value))} /></label>
                      <div class="exclude">
                        <span class="label">Не брать для каталогов</span>
                        {#if candidate.exclude.length > 0}
                          <ul class="path-chips">
                            {#each candidate.exclude as path (path)}
                              <li><span>{path}</span><IconButton icon="close" label="Убрать каталог {path}" onclick={() => (candidate.exclude = candidate.exclude.filter((item) => item !== path))} /></li>
                            {/each}
                          </ul>
                        {/if}
                        <div class="inline">
                          <input type="text" placeholder="/srv/prod" aria-label="Каталог-исключение для {name}" bind:value={excludeInput[candidate.uid]} onkeydown={(event) => { if (event.key === 'Enter') { event.preventDefault(); addExclude(candidate); } }} />
                          <Button onclick={() => addExclude(candidate)}>Добавить</Button>
                        </div>
                      </div>
                    </div>
                  </details>
                </li>
              {/each}
            </ol>
            <div class="add">
              <Select label="Агент" options={harnesses} value={pickFor(task).harness} onchange={(event) => (picks = { ...picks, [task.uid]: { harness: event.currentTarget.value, model: 'default' } })} />
              <ModelPicker label="Модель" harness={pickFor(task).harness} options={modelOptions(ruleCatalog, pickFor(task).harness)} value={pickFor(task).model} onchange={(model) => (picks = { ...picks, [task.uid]: { ...pickFor(task), model } })} />
              {#if task.candidates.length >= MAX_CANDIDATES}
                <Button disabled reason="Не больше {MAX_CANDIDATES} кандидатов">Добавить кандидата</Button>
              {:else}
                <Button onclick={() => update(addCandidate(draft!, task.uid, pickFor(task)), task.uid)}>Добавить кандидата</Button>
              {/if}
            </div>
            {#if addErrors[task.uid]}<p class="error" role="alert">{addErrors[task.uid]}</p>{/if}
            <div class="task-foot">
              <Button variant="text" onclick={() => (draft = removeTask(draft!, task.uid))}>Удалить тип «{task.title || task.key}»</Button>
            </div>
          </article>
        {/each}
        {#each issuesAt(issues, 'tasks') as message (message)}<p class="error" role="alert">{message}</p>{/each}
        {#if draft.tasks.length >= MAX_TASK_TYPES}
          <Button disabled reason="Не больше {MAX_TASK_TYPES} типов задач">Добавить тип задачи</Button>
        {:else}
          <Button onclick={() => update(addTask(draft!, firstPair), 'tasks')}>Добавить тип задачи</Button>
        {/if}
        {#if addErrors.tasks}<p class="error" role="alert">{addErrors.tasks}</p>{/if}
      </section>

      <section aria-labelledby="providers-title">
        <h2 id="providers-title">Пороги провайдеров</h2>
        <p class="note">Кандидат пропускается, если расход окна выше порога. Пусто — без порога</p>
        <div class="providers">
          {#each draft.providers as provider (provider.provider)}
            {@const subscription = registry.find((item) => item.id === provider.provider)}
            {@const windows = subscription ? visibleWindows(subscription) : []}
            <fieldset data-provider={provider.provider}>
              <legend>{subscription?.short_label ?? provider.provider}</legend>
              {#if provider.defaulted && provider.fiveHour === KIMI_DEFAULT_THRESHOLDS.five_hour && provider.monthly === KIMI_DEFAULT_THRESHOLDS.monthly}
                <p class="note defaulted" data-role="kimi-defaults">Записи о Kimi в политике нет: показаны встроенные пороги хаба — 95 % на 5 часов и 95 % на месяц. Сохранение их закрепит</p>
              {/if}
              {#if windows.includes('weekly')}
                <label class="field small"><span>Неделя, %</span><input type="number" inputmode="numeric" min="0" max="100" value={provider.weekly ?? ''} oninput={(event) => (provider.weekly = numberOrNull(event.currentTarget.value))} /></label>
              {/if}
              {#if windows.includes('five_hour')}
                <label class="field small"><span>5 часов, %</span><input type="number" inputmode="numeric" min="0" max="100" value={provider.fiveHour ?? ''} oninput={(event) => (provider.fiveHour = numberOrNull(event.currentTarget.value))} /></label>
              {/if}
              {#if windows.includes('weekly_fable')}
                <label class="field small"><span>Fable, неделя, %</span><input type="number" inputmode="numeric" min="0" max="100" value={provider.weeklyFable ?? ''} oninput={(event) => (provider.weeklyFable = numberOrNull(event.currentTarget.value))} /></label>
              {/if}
              {#if windows.includes('monthly')}
                <label class="field small"><span>Месяц, %</span><input type="number" inputmode="numeric" min="0" max="100" value={provider.monthly ?? ''} oninput={(event) => (provider.monthly = numberOrNull(event.currentTarget.value))} /></label>
              {/if}
              {#each issuesAt(issues, `provider:${provider.provider}`) as message (message)}<p class="error" role="alert">{message}</p>{/each}
            </fieldset>
          {/each}
        </div>
      </section>

      <section aria-labelledby="parallel-title">
        <h2 id="parallel-title">Параллельность</h2>
        <p class="note">Сколько делегированных сессий одной пары работают одновременно. Лишние ждут в очереди запуска</p>
        <ul class="plain">
          {#each draft.parallel as item (item.uid)}
            <li class="parallel" data-parallel={item.pair}>
              <label class="field"><span>Пара</span><input type="text" list="routing-pairs" bind:value={item.pair} spellcheck="false" autocapitalize="off" /></label>
              <label class="field small"><span>Не больше</span><input type="number" inputmode="numeric" min="1" bind:value={item.limit} /></label>
              <IconButton icon="trash" label="Убрать предел {item.pair}" onclick={() => (draft!.parallel = draft!.parallel.filter((known) => known.uid !== item.uid))} />
              {#each issuesAt(issues, `parallel:${item.uid}`) as message (message)}<p class="error" role="alert">{message}</p>{/each}
            </li>
          {/each}
        </ul>
        <datalist id="routing-pairs">{#each pairOptions as pair (pair)}<option value={pair}></option>{/each}</datalist>
        <Button onclick={() => (draft!.parallel = [...draft!.parallel, { uid: uid('p'), pair: pairOptions[0] ?? '', limit: 1 }])}>Добавить предел</Button>
      </section>

      <section aria-labelledby="unlimited-title">
        <h2 id="unlimited-title">Модели без лимитов</h2>
        <p class="note">Для этих моделей пороги провайдера не проверяются</p>
        {#if draft.unlimited.length > 0}
          <ul class="path-chips">
            {#each draft.unlimited as model (model)}
              <li><span>{model}</span><IconButton icon="close" label="Убрать {model}" onclick={() => (draft!.unlimited = draft!.unlimited.filter((item) => item !== model))} /></li>
            {/each}
          </ul>
        {/if}
        <div class="inline">
          <input type="text" placeholder="opencode-go/beam-free" aria-label="Модель без лимитов" bind:value={unlimitedInput} onkeydown={(event) => { if (event.key === 'Enter') { event.preventDefault(); addUnlimited(); } }} />
          <Button onclick={addUnlimited}>Добавить</Button>
        </div>
      </section>

      <section aria-labelledby="unknown-title">
        <h2 id="unknown-title">Неизвестные лимиты</h2>
        <Segmented name="unknown-limits" label="Неизвестные лимиты" options={[{ value: 'allow', label: 'Пропускать кандидата дальше' }, { value: 'skip', label: 'Не брать кандидата' }]} bind:value={draft.unknownLimits} />
        <p class="note">Когда показания лимитов устарели или их нет</p>
      </section>

      <section aria-labelledby="guard-title">
        <h2 id="guard-title">Страж машины</h2>
        <p class="note" data-role="guard-note">Пороги стража (свободный диск, нагрузка, память) задаются в hub.toml и здесь не меняются; хаб их не отдаёт. Вердикт стража по текущим метрикам показывает проверка ниже</p>
      </section>

      {#if !dirty}{@render policyActions()}{/if}

      <RoutingPreview types={Object.entries(saved?.task_types ?? {}).map(([key, task]) => ({ key, title: task.title }))} {titles} stale={dirty} />
    {/if}
  </div></div>
  {#if dirty}<div class="dock secondary-content">{@render policyActions()}</div>{/if}
</svelte:element>

{#if confirmingReset}
  <ConfirmDialog
    title="Сбросить к встроенной политике?"
    body="Своя политика будет удалена, маршрут пойдёт по встроенной раскладке"
    confirmLabel="Сбросить"
    danger
    onconfirm={() => { confirmingReset = false; void send(null); }}
    onclose={() => (confirmingReset = false)}
  />
{/if}

<style>
  [data-embedded] { display: flex; flex-direction: column; min-height: 0; flex: 1; }
  .secondary-body { scroll-padding-block: var(--s4); }
  [data-embedded] .secondary-body { margin-inline: calc(-1 * var(--s3)); padding: var(--s3); }
  section { margin-bottom: var(--s10); }
  .lead { color: var(--secondary); }
  .status { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); color: var(--secondary); font-size: var(--fs-meta); }
  .conflict { display: grid; gap: var(--s4); justify-items: start; padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--warning-soft); }
  .conflict p, .conflict .note { margin: var(--s0); color: var(--warning); }
  .task { display: grid; gap: var(--s4); margin-bottom: var(--s8); padding: var(--s6); border-radius: var(--radius-card); background: var(--surface); }
  .task-head { display: grid; grid-template-columns: minmax(0, 2fr) minmax(0, 1fr); gap: var(--s4); }
  .field { display: grid; gap: var(--s2); min-width: 0; }
  .expected { display: grid; gap: var(--s2); }
  .expected .note { margin: var(--s0); }
  .field > span, .label { color: var(--secondary); font-size: var(--fs-meta); }
  .field.small input { inline-size: calc(4ch + 2 * var(--s8)); max-inline-size: 100%; font-variant-numeric: tabular-nums; appearance: textfield; -moz-appearance: textfield; }
  .field.small input::-webkit-inner-spin-button, .field.small input::-webkit-outer-spin-button { appearance: none; margin: 0; }
  input { min-width: 0; }
  .candidates { display: grid; gap: var(--s3); margin: var(--s0); padding: var(--s0); list-style: none; }
  .candidate { --field-bg: var(--surface); display: grid; gap: var(--s2); padding: var(--s3) var(--s4); border-radius: var(--radius-card); background: var(--raised); }
  .candidate.dragging { background: var(--selected); }
  /* На телефоне имя занимает свою строку во всю ширину, три кнопки уходят под него: в узкой колонке имя рвалось посередине слова. */
  .row { display: grid; grid-template-columns: auto auto minmax(0, 1fr); align-items: center; gap: var(--s2); min-width: 0; }
  .grip { display: inline-flex; align-items: center; justify-content: center; min-width: var(--target); min-height: var(--target); padding: var(--s0); background: var(--transparent); color: var(--muted); cursor: grab; touch-action: none; }
  .order { min-width: var(--s8); color: var(--muted); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; }
  .name { grid-column: 3; flex: 1; display: grid; min-width: 0; overflow-wrap: break-word; }
  .name small { min-width: 0; overflow: hidden; color: var(--muted); font-size: var(--fs-sm); text-overflow: ellipsis; white-space: nowrap; }
  .moves { grid-column: 2 / -1; display: flex; align-items: center; justify-self: end; gap: var(--s2); }
  .row :global(button[aria-disabled]) { color: var(--muted); }
  .warn, .error { margin: var(--s0); font-size: var(--fs-sm); }
  .go-incompatible { display: grid; gap: var(--s2); justify-items: start; }
  .go-incompatible > * { max-width: 100%; }
  .go-incompatible p { margin: var(--s0); overflow-wrap: anywhere; }
  .go-incompatible :global(button) { max-width: 100%; white-space: normal; }
  .more summary { min-height: var(--target); display: flex; align-items: center; color: var(--accent-link); font-size: var(--fs-meta); cursor: pointer; }
  .grid { display: grid; gap: var(--s6); padding-block: var(--s4); }
  .chips { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .levels, .exclude, .nudge, .go-choice { display: grid; gap: var(--s3); min-width: 0; }
  .go-choice .note { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .path-chips { display: flex; flex-wrap: wrap; gap: var(--s2); margin: var(--s0); padding: var(--s0); list-style: none; }
  .path-chips li { display: inline-flex; align-items: center; gap: var(--s1); padding-left: var(--s6); border-radius: var(--radius-pill); background: var(--chat-bg); font-family: var(--font-mono); font-size: var(--fs-sm); }
  .path-chips :global(button) { padding: var(--s0); background: var(--transparent); }
  .inline { display: flex; flex-wrap: wrap; gap: var(--s3); align-items: center; }
  .inline input { flex: 1 1 var(--bar-56); min-height: var(--target); padding: var(--s5) var(--s8); border: 0; border-radius: var(--radius-pill); background: var(--field-bg, var(--raised)); font-size: var(--fs-input); }
  .add { display: grid; gap: var(--s4); }
  .task-foot { display: flex; justify-content: flex-end; color: var(--danger); }
  /* Название типа задачи задаёт владелец и может быть длинным: nowrap из secondary.css раздвигал экран. */
  .task-foot :global(button) { white-space: normal; }
  .providers { display: grid; gap: var(--s4); }
  .defaulted { flex-basis: 100%; margin: var(--s0); }
  fieldset { display: flex; flex-wrap: wrap; gap: var(--s4); margin: var(--s0); padding: var(--s4) var(--s6) var(--s6); border: var(--s0); border-radius: var(--radius-card); background: var(--surface); }
  legend { float: left; width: 100%; padding: var(--s0); font-weight: var(--weight-medium); }
  .plain { display: grid; gap: var(--s3); margin: var(--s0) var(--s0) var(--s4); padding: var(--s0); list-style: none; }
  .parallel { display: flex; flex-wrap: wrap; align-items: flex-end; gap: var(--s4); padding: var(--s4) var(--s6); border-radius: var(--radius-card); background: var(--surface); }
  .parallel .field:first-child { flex: 1 1 var(--bar-56); }
  .parallel .error { flex-basis: 100%; }
  .actions { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s4); margin: var(--s0) calc(-1 * var(--s8)) var(--s10); padding: var(--s6) var(--s8); background: var(--bg); }
  /* Кнопка и её причина — одна пара: причина центрируется по высоте кнопки и не уезжает на чужую строку. */
  .action { display: inline-flex; align-items: center; gap: var(--s4); min-width: 0; }
  /* Кнопка не сжимается вслед за причиной: иначе её подпись ломается на две строки. */
  .action :global(button) { flex: none; }
  /* Панель с правками занимает свою высоту вне прокрутки. Даже в низком
     окне с крупным шрифтом остаётся место для формы. */
  .dock { flex: none; max-height: 50%; overflow: auto; scroll-padding-block: var(--s4); padding-inline: var(--s8); }
  .dock .actions { margin-block: var(--s0); }
  [data-embedded] .dock { padding-inline: var(--s3); }
  [data-embedded] .actions { margin-inline: var(--s0); padding-inline: var(--s0); background: var(--settings-bg, var(--bg)); }
  .actions .error, .actions .note { flex-basis: 100%; margin: var(--s0); }
  .actions :global(.reason) { margin-block: var(--s0); }
  @media (min-width: 700px) { .row { display: flex; } .moves { margin-left: auto; } .add { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) auto; align-items: end; } .grid { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); } .levels, .exclude, .nudge { grid-column: 1 / -1; } }
</style>
