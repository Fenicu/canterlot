<script lang="ts">
  import { ApiError } from '#lib/api/http.js';
  import { deleteConversation, getConversation, patchConversation, pinConversationInGroup, setConversationGroups, patchSettings, setCrunch, unpinConversationInGroup } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { intents } from '#lib/ops/intent.js';
  import { clearSnooze, setNotificationsMuted, stopSession } from '#lib/screens/chat/controls.js';
  import { isTouchPrimary } from '#lib/composer/sendRules.js';
  import { PERMISSION_MODES, effortLabel, permissionLabel, permissionPickerHint, permissionValue } from '#lib/format/labels.js';
  import { catalogModelLabel } from '#lib/format/modelResolution.js';
  import ModelResolutionNote from './ModelResolutionNote.svelte';
  import { onMount, tick, untrack } from 'svelte';
  import Button from '#lib/ui/Button.svelte';
  import ChipToggle from '#lib/ui/ChipToggle.svelte';
  import ColorSwatches from '#lib/ui/ColorSwatches.svelte';
  import ConfirmDialog from '#lib/ui/ConfirmDialog.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import { loadLazy } from '#lib/pwa/lazy.js';
  import Select from '#lib/ui/Select.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';
  import { dismissable, type DismissReason } from '#lib/ui/dismiss.js';
  import type { ListRow } from '#lib/stores/list.svelte.js';
  import type { MachineRecord } from '#lib/stores/machines.svelte.js';
  import type { ModelOption } from '#lib/models/picker.js';
  import type { Component } from 'svelte';
  import { turnRunning, turnText, type Activity } from './activityText';
  import { COLOR_KEYS, COLOR_NAMES, colorVar } from './colors';
  import { groupPinAt } from './grouping';
  import SnoozeMenu from './SnoozeMenu.svelte';
  import SheetSwitch from './SheetSwitch.svelte';
  import { isSnoozed, limitResetAt } from './snooze';
  import { menuTop } from './menuPlace';
  import { GO_PINNED_NOTE, goBindingOf } from '#lib/goBinding.js';

  let {
    item,
    groups,
    group = null,
    machine = null,
    touch = isTouchPrimary(),
    anchor = 0,
    anchorTop = 0,
    anchorNode = null,
    opener: givenOpener = null,
    ongroups,
    onclose,
    ontrashed
  }: {
    item: ListRow;
    groups: { id: string; name: string }[];
    /** Открыто с вкладки группы: закрепление относится к ней. */
    group?: { id: string; name: string } | null;
    machine?: MachineRecord | null;
    touch?: boolean;
    anchor?: number;
    anchorTop?: number;
    /** Строка, по которой открыто окно: копия в «Ждут вас» или обычная строка. */
    anchorNode?: HTMLElement | null;
    /** Кнопка строки, открывшая окно: фокус возвращается именно к ней. */
    opener?: HTMLElement | null;
    ongroups?: () => void;
    onclose: () => void;
    ontrashed?: (id: string) => void;
  } = $props();

  type DetailView = 'snooze' | 'groups' | 'color' | 'settings';
  type View = 'root' | DetailView;
  const DETAIL_TITLES: Record<DetailView, string> = {
    snooze: 'Отложить',
    groups: 'Группы',
    color: 'Цвет',
    settings: 'Настройки сессии'
  };

  const STOP_POLLS = 60;
  const STOP_POLL_MS = 500;
  const seed = untrack(() => item);
  const namedGo = $derived(goBindingOf(item).account !== null);
  // Окно живёт до смены строки или вкладки: группа закрепления не меняется на лету.
  const pinGroup = untrack(() => group);
  let view = $state<View>('root');
  let title = $state(seed.title);
  let editing = $state(false);
  let pinned = $state(seed.pinned);
  let groupPinned = $state(!!pinGroup && groupPinAt(seed, pinGroup.id) !== null);
  let color = $state<string | null>(seed.color ?? null);
  let members = $state(seed.groups.slice());
  let notificationsEnabled = $state(!seed.notifications_muted);
  let notificationsBusy = $state(false);
  let liveMuted = untrack(() => Boolean(item.notifications_muted));
  let snoozeBusy = $state(false);
  const snoozeInert = $derived(snoozeBusy ? { 'aria-disabled': true } : {});
  let model = $state(seed.model ?? 'opus');
  type ModelPickerProps = {
    id?: string;
    label: string;
    harness: string;
    options: ModelOption[];
    value?: string;
    disabled?: boolean;
    onchange?: (value: string) => void;
  };
  // Список моделей нужен только после входа в настройки: он грузится куском, а не вместе со списком сессий.
  let ModelPicker = $state<Component<ModelPickerProps> | null>(null);
  $effect(() => {
    if (view === 'settings' && !ModelPicker) void loadLazy(() => import('#lib/models/ModelPicker.svelte'), (value) => { ModelPicker = value; });
  });
  let effort = $state(seed.effort ?? 'medium');
  let permission = $state(permissionValue(seed.permission_mode));
  let crunch = $state(seed.crunch?.enabled ?? false);
  let resumeText = $state('Лимиты восстановлены, продолжай с того места, где остановился.');
  let reasons = $state<string[]>([]);
  let confirmingDelete = $state(false);
  let stopFirst = $state(false);
  let stopping = $state(false);
  let deleteError = $state('');
  // Ключи живут, пока сессия не удалена: повторное нажатие после обрыва повторяет те же операции.
  const deleteKey = crypto.randomUUID();
  const stopKey = crypto.randomUUID();
  let sentTitle = seed.title;
  let sentPin = seed.pinned;
  let sentGroupPin = !!pinGroup && groupPinAt(seed, pinGroup.id) !== null;
  let sentCrunch = seed.crunch?.enabled ?? false;
  // В строке списка текста продолжения нет, а хаб заменил бы сохранённый текст присланным.
  const seeded = getConversation(seed.id)
    .then((detail) => {
      if (detail.data.crunch.resume_text) resumeText = detail.data.crunch.resume_text;
    })
    .catch(() => undefined);

  let saveError = $state('');

  /** Правка уходит сразу; отказ или обрыв возвращают прежнее значение и показывают причину. */
  async function attempt(fallback: string, call: () => Promise<unknown>, revert: () => void): Promise<boolean> {
    saveError = '';
    try {
      await call();
      return true;
    } catch (err) {
      revert();
      saveError = errorText(err, fallback);
      return false;
    }
  }

  $effect(() => {
    const value = pinned;
    if (value === sentPin) return;
    sentPin = value;
    void attempt('Не удалось закрепить', () => patch({ pinned: value }), () => {
      sentPin = !value;
      pinned = !value;
    });
  });
  $effect(() => {
    const value = groupPinned;
    const target = pinGroup;
    if (!target || value === sentGroupPin) return;
    sentGroupPin = value;
    const conversation = item.id;
    void attempt(
      value ? 'Не удалось закрепить в группе' : 'Не удалось открепить в группе',
      () =>
        intents.run(`group-pin:${conversation}:${target.id}:${value}`, async (key) => {
          if (value) await pinConversationInGroup(conversation, target.id, key);
          else await unpinConversationInGroup(conversation, target.id, key);
        }),
      () => {
        sentGroupPin = !value;
        groupPinned = !value;
      }
    );
  });
  $effect(() => {
    const value = crunch;
    if (value === sentCrunch) return;
    sentCrunch = value;
    void attempt('Не удалось сохранить кранч', saveCrunchNow, () => {
      sentCrunch = !value;
      crunch = !value;
    });
  });
  // Живое событие строки обновляет переключатель, если владелец не ждёт ответа своего нажатия.
  $effect(() => {
    const value = Boolean(item.notifications_muted);
    if (value === liveMuted) return;
    liveMuted = value;
    if (!notificationsBusy) notificationsEnabled = !value;
  });

  const harness = $derived(machine?.harnesses.find((entry) => entry.id === item.harness.id));
  const known = (values: string[], current: string) => (values.includes(current) ? values : [current, ...values]);
  const modelOptions = $derived(known(harness?.models.map((entry) => entry.id) ?? [], model).map((value) => { const entry = harness?.models.find((candidate) => candidate.id === value); return { value, label: entry ? catalogModelLabel(entry) : value, free: entry?.free, benchmarks: entry?.benchmarks, missing: !entry }; }));
  const effortOptions = $derived(known(harness?.models.find((entry) => entry.id === model)?.efforts ?? ['low', 'medium', 'high'], effort).map((value) => ({ value, label: effortLabel(value) })));
  const permissionOptions = $derived(known(
    harness?.permission_modes ?? [...PERMISSION_MODES],
    permission
  ).map((value) => ({ value, label: permissionLabel(value) })));
  const swatches = COLOR_KEYS.map((key) => ({ key, name: COLOR_NAMES[key] }));
  const memberNames = $derived(groups.filter((entry) => members.includes(entry.id)).map((entry) => entry.name));
  const groupsSummary = $derived(groups.length === 0 ? 'Нет групп' : memberNames.length > 0 ? memberNames.join(', ') : 'Не выбраны');
  const groupsSummaryTitle = $derived(memberNames.join(', '));

  let panel = $state<HTMLElement | null>(null);
  let content = $state<HTMLElement | null>(null);
  let rootHeading = $state<HTMLElement | null>(null);
  let titleInput = $state<HTMLInputElement | null>(null);
  let detailBack = $state<HTMLButtonElement | null>(null);
  let top = $state(untrack(() => anchor));
  let room = $state<number | null>(null);
  const openingRow = untrack(() => anchorNode);
  const openingAnchor = { top: untrack(() => anchorTop), bottom: untrack(() => anchor) };
  const active = document.activeElement instanceof HTMLElement && document.activeElement !== document.body ? document.activeElement : null;
  const rowTrigger = untrack(() => openingRow?.querySelector<HTMLElement>('button[aria-label^="Действия"]') ?? null);
  const activeInRow = active && openingRow?.contains(active) ? active : null;
  const opener = untrack(() => givenOpener ?? activeInRow ?? rowTrigger ?? active);

  function focusOpener() {
    const target = opener?.isConnected ? opener : rowTrigger?.isConnected ? rowTrigger : null;
    target?.focus({ preventScroll: true });
  }

  function place() {
    const parent = panel?.offsetParent;
    if (!panel || !content || !(parent instanceof HTMLElement)) return;
    const height = parent.clientHeight;
    const style = getComputedStyle(panel);
    const full = content.offsetHeight + parseFloat(style.paddingTop) + parseFloat(style.paddingBottom);
    // Строка могла сдвинуться прокруткой, размером окна или исчезнуть: берём только свой якорь, иначе исходную рамку.
    let rowTop = openingAnchor.top;
    let rowBottom = openingAnchor.bottom;
    if (openingRow?.isConnected && parent.contains(openingRow)) {
      const box = openingRow.getBoundingClientRect();
      const origin = parent.getBoundingClientRect().top;
      rowTop = box.top - origin;
      rowBottom = box.bottom - origin;
    }
    top = menuTop({ full, height, rowTop, rowBottom });
    room = Math.max(0, height - top);
  }

  function onWindowKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || view === 'root') return;
    // Открытый поверх выбор модели закрывает свой лист, а не возвращает меню сессии назад.
    const topDialog = [...document.querySelectorAll('dialog[open]')].at(-1);
    if (topDialog && content && !topDialog.contains(content)) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    void goRoot(view);
  }

  onMount(() => {
    place();
    if (!touch) rootHeading?.focus({ preventScroll: true });
    let observer: ResizeObserver | undefined;
    if (typeof ResizeObserver !== 'undefined') {
      // Предупреждение архива и подстраницы меняют высоту: окно целиком остаётся на экране.
      observer = new ResizeObserver(() => place());
      if (content) observer.observe(content);
      if (panel?.offsetParent instanceof HTMLElement) observer.observe(panel.offsetParent);
    }
    window.addEventListener('resize', place);
    window.addEventListener('scroll', place, true);
    window.addEventListener('keydown', onWindowKeydown, true);
    return () => {
      observer?.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
      window.removeEventListener('keydown', onWindowKeydown, true);
    };
  });

  function resetScroll() {
    if (panel) panel.scrollTop = 0;
    const body = content?.closest<HTMLElement>('.body');
    if (body) body.scrollTop = 0;
  }

  async function showDetail(next: DetailView) {
    if (view === next) return;
    if (editing) void finishEdit();
    saveError = '';
    view = next;
    await tick();
    resetScroll();
    place();
    detailBack?.focus({ preventScroll: true });
  }

  async function goRoot(from: DetailView) {
    saveError = '';
    view = 'root';
    await tick();
    resetScroll();
    place();
    const trigger = content?.querySelector<HTMLElement>(`[data-root-action="${from}"]`);
    trigger?.focus({ preventScroll: true });
  }

  function dismiss() {
    if (editing) void finishEdit();
    onclose();
    focusOpener();
  }

  function dismissBy(reason: DismissReason) {
    if (reason === 'escape') return dismiss();
    // Нажатие снаружи уже забрало фокус себе, и поле может исчезнуть раньше своего blur.
    if (editing) void finishEdit();
    onclose();
  }

  function closeFromSheet() {
    if (editing) void finishEdit();
    onclose();
    focusOpener();
  }

  const ownToggle = (target: Element) => Boolean(openingRow?.isConnected && openingRow.contains(target) && target.closest('button'));

  const reasonText: Record<string, string> = {
    crunch: 'кранч',
    scheduled: 'отложенные сообщения'
  };

  async function reasonLabels(list: string[]): Promise<string[]> {
    const turn = list.includes('live_execution') ? (await sessionNow(item.id).catch(() => null))?.turn : '';
    return list.map((reason) => (reason === 'live_execution' ? turn || 'идёт ход агента' : (reasonText[reason] ?? 'активная работа')));
  }

  async function patch(body: { title?: string; color?: string | null; pinned?: boolean; archived?: boolean; force?: boolean }) {
    const id = item.id;
    await intents.run(`conversation:${id}:${JSON.stringify(body)}`, (key) => patchConversation(id, body, key));
  }

  async function saveTitle() {
    const next = title.trim();
    if (!next) {
      title = sentTitle;
      return;
    }
    if (next === item.title || next === sentTitle) {
      title = next;
      return;
    }
    const before = sentTitle;
    sentTitle = next;
    const ok = await attempt('Не удалось переименовать', () => patch({ title: next }), () => {
      sentTitle = before;
      title = before;
    });
    if (ok) title = next;
  }

  async function startEdit() {
    editing = true;
    await tick();
    titleInput?.focus();
    titleInput?.select();
  }

  async function finishEdit() {
    if (!editing) return;
    editing = false;
    const next = title.trim();
    if (!next) {
      title = sentTitle;
      return;
    }
    title = next;
    await saveTitle();
  }

  async function cancelEdit() {
    if (!editing) return;
    editing = false;
    title = sentTitle;
    await tick();
    const pencil = content?.querySelector<HTMLElement>('button[aria-label="Переименовать"]');
    (pencil ?? rootHeading)?.focus({ preventScroll: true });
  }

  async function saveColor(value: string | null) {
    if (value === color) return;
    const before = color;
    color = value;
    await attempt('Не удалось сменить цвет', () => patch({ color: value }), () => {
      color = before;
    });
  }

  async function toggleNotifications(enabled: boolean) {
    if (notificationsBusy) return;
    saveError = '';
    const before = notificationsEnabled;
    notificationsEnabled = enabled;
    notificationsBusy = true;
    try {
      await setNotificationsMuted(item.id, !enabled);
    } catch (err) {
      notificationsEnabled = before;
      saveError = errorText(err, 'Не удалось изменить уведомления');
    } finally {
      notificationsBusy = false;
    }
  }

  async function returnSnoozed() {
    if (snoozeBusy) return;
    saveError = '';
    snoozeBusy = true;
    try {
      await clearSnooze(item.id);
      onclose();
    } catch (err) {
      saveError = errorText(err, 'Не удалось отложить сессию');
    } finally {
      snoozeBusy = false;
    }
  }

  async function saveSetting(body: { model?: string; effort?: string; permission_mode?: string }, revert: () => void) {
    const id = item.id;
    await attempt(
      'Не удалось сохранить настройку',
      () => intents.run(`settings:${id}:${JSON.stringify(body)}`, (key) => patchSettings(id, body, key)),
      revert
    );
  }

  // Select уже записал новое значение через bind: прежнее помним по последнему сохранённому.
  let savedModel = seed.model ?? 'opus';
  let savedEffort = seed.effort ?? 'medium';
  let savedPermission = permissionValue(seed.permission_mode);

  async function saveModel(val: string) {
    const before = savedModel;
    model = val;
    savedModel = val;
    await saveSetting({ model: val }, () => {
      model = before;
      savedModel = before;
    });
  }

  async function saveEffort(val: string) {
    const before = savedEffort;
    effort = val;
    savedEffort = val;
    await saveSetting({ effort: val }, () => {
      effort = before;
      savedEffort = before;
    });
  }

  async function savePermission(val: string) {
    const before = savedPermission;
    permission = val;
    savedPermission = val;
    await saveSetting({ permission_mode: val }, () => {
      permission = before;
      savedPermission = before;
    });
  }

  async function saveCrunchNow() {
    // Окно могло закрыться, пока ждали текст: адрес сессии берём до ожидания.
    const id = item.id;
    await seeded;
    const body = { enabled: crunch, resume_text: resumeText };
    await intents.run(`crunch:${id}:${JSON.stringify(body)}`, (key) => setCrunch(id, body, key));
  }

  async function saveCrunch() {
    await attempt('Не удалось сохранить текст продолжения', saveCrunchNow, () => undefined);
  }

  async function saveGroups(id: string, on: boolean) {
    const before = members;
    const conversation = item.id;
    members = on ? [...members, id] : members.filter((itemId) => itemId !== id);
    const body = { group_ids: members };
    await attempt(
      'Не удалось изменить группы',
      () => intents.run(`groups:${conversation}:${JSON.stringify(body)}`, (key) => setConversationGroups(conversation, body, key)),
      () => {
        members = before;
      }
    );
  }

  async function sessionNow(id: string): Promise<{ live: boolean; turn: string }> {
    const { data } = await getConversation(id);
    const execution = data.execution as { state?: string } | null;
    const activity = data.activity as unknown as Activity;
    return {
      live: execution !== null && !['stopped', 'failed'].includes(execution.state ?? ''),
      turn: turnRunning(activity) ? turnText(activity, Date.now()) : ''
    };
  }

  async function askDelete() {
    if (stopping) return;
    deleteError = '';
    const now = await sessionNow(item.id).catch(() => null);
    if (now?.turn) {
      deleteError = `Сначала остановите работу: ${now.turn}`;
      return;
    }
    stopFirst = now?.live ?? false;
    confirmingDelete = true;
  }

  async function stopProcess(id: string): Promise<boolean> {
    // Окно подтверждения могло стоять долго: начавшийся за это время ход удаление не обрывает.
    const before = await sessionNow(id);
    if (before.turn) {
      deleteError = `Сначала остановите работу: ${before.turn}`;
      return false;
    }
    if (!before.live) return true;
    stopping = true;
    await stopSession(id, { key: stopKey });
    for (let wait = 0; wait < STOP_POLLS; wait++) {
      if (!(await sessionNow(id)).live) return true;
      await new Promise((done) => setTimeout(done, STOP_POLL_MS));
    }
    deleteError = 'Процесс не остановился: машина не ответила. Попробуйте ещё раз';
    return false;
  }

  async function remove() {
    deleteError = '';
    const id = item.id;
    try {
      if (stopFirst && !(await stopProcess(id))) return;
      await deleteConversation(id, deleteKey);
      onclose();
      ontrashed?.(id);
    } catch (err) {
      deleteError = errorText(err, 'Не удалось удалить сессию');
    } finally {
      stopping = false;
    }
  }

  async function archive(force = false) {
    saveError = '';
    try {
      await patch({ archived: true, force: force || undefined });
      reasons = [];
      if (force) onclose();
    } catch (err) {
      if (err instanceof ApiError && err.code === 'archive_active') {
        reasons = await reasonLabels(err.details?.reasons ?? []);
        return;
      }
      saveError = errorText(err, 'Не удалось архивировать');
    }
  }

  async function unarchive() {
    saveError = '';
    try {
      await patch({ archived: false });
      reasons = [];
    } catch (err) {
      saveError = errorText(err, 'Не удалось вернуть из архива');
    }
  }
</script>

{#snippet closeButton()}
  <IconButton icon="close" label="Закрыть" onclick={dismiss} />
{/snippet}

{#snippet head()}
  {#if view === 'root'}
    <div class="head">
      <span class="color-dot" data-color-dot data-color={color ?? 'none'} style:background={`var(${colorVar(color)})`} aria-hidden="true"></span>
      {#if editing}
        <input
          class="title-input"
          bind:this={titleInput}
          bind:value={title}
          aria-label="Название"
          onkeydown={(event) => {
            if (event.key === 'Enter') { event.preventDefault(); void finishEdit(); }
            else if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); void cancelEdit(); }
          }}
          onblur={() => void finishEdit()}
        />
      {:else}
        <h3 class="sheet-title" tabindex="-1" bind:this={rootHeading} title={title}>{title}</h3>
      {/if}
      <div class="head-actions">
        {#if !editing}
          <IconButton icon="edit" label="Переименовать" onclick={() => void startEdit()} />
        {/if}
        {#if !touch}{@render closeButton()}{/if}
      </div>
    </div>
  {:else}
    <div class="head">
      <button type="button" class="back" aria-label="Назад" bind:this={detailBack} onclick={() => { if (view !== 'root') void goRoot(view); }}>
        <Icon name="back" /><span>Назад</span>
      </button>
      <h3 class="detail-title">{DETAIL_TITLES[view]}</h3>
      {#if !touch}{@render closeButton()}{/if}
    </div>
  {/if}
{/snippet}

{#snippet fields()}
  <div class="sheet-view" bind:this={content}>
    {@render head()}
    {#if view === 'root'}
      <div class="actions" role="group" aria-label="Действия с сессией">
        <div class="action-row" data-row="pin">
          {#if pinGroup}
            <SheetSwitch
              icon="pin"
              label={groupPinned ? `Открепить в группе «${pinGroup.name}»` : `Закрепить в группе «${pinGroup.name}»`}
              checked={groupPinned}
              onchange={(next) => { groupPinned = next; }}
            />
          {:else}
            <SheetSwitch icon="pin" label="Закрепить" checked={pinned} onchange={(next) => { pinned = next; }} />
          {/if}
        </div>
        <button
          type="button"
          class="action-row action-button"
          data-row="snooze"
          data-root-action="snooze"
          {...snoozeInert}
          onclick={() => (isSnoozed(item) ? void returnSnoozed() : void showDetail('snooze'))}
        >
          <span class="row-icon"><Icon name="clock" /></span>
          <span class="row-label">{isSnoozed(item) ? 'Вернуть' : 'Отложить'}</span>
          {#if !isSnoozed(item)}<span class="chevron"><Icon name="chevron" /></span>{/if}
        </button>
        <div class="action-row" data-row="notifications">
          <SheetSwitch
            icon={notificationsEnabled ? 'bell' : 'bellOff'}
            label="Уведомления"
            checked={notificationsEnabled}
            disabled={notificationsBusy}
            onchange={(next) => void toggleNotifications(next)}
          />
        </div>
        <button type="button" class="action-row action-button" data-row="groups" data-root-action="groups" onclick={() => void showDetail('groups')}>
          <span class="row-icon"><Icon name="folder" /></span>
          <span class="row-label">Группы</span>
          <span class="summary" title={groupsSummaryTitle}>{groupsSummary}</span>
          <span class="chevron"><Icon name="chevron" /></span>
        </button>
        <button type="button" class="action-row action-button" data-row="color" data-root-action="color" onclick={() => void showDetail('color')}>
          <span class="row-icon"><span class="swatch" data-color-swatch data-color={color ?? 'none'} style:background={`var(${colorVar(color)})`} aria-hidden="true"></span></span>
          <span class="row-label">Цвет</span>
          <span class="trail-dot" data-color={color ?? 'none'} style:background={`var(${colorVar(color)})`} aria-hidden="true"></span>
          <span class="chevron"><Icon name="chevron" /></span>
        </button>
        <button type="button" class="action-row action-button" data-row="settings" data-root-action="settings" onclick={() => void showDetail('settings')}>
          <span class="row-icon"><Icon name="sliders" /></span>
          <span class="row-label">Настройки сессии</span>
          <span class="chevron"><Icon name="chevron" /></span>
        </button>
      </div>
      <div class="lower">
        {#if item.archived}
          <button type="button" class="action-row action-button" onclick={() => void unarchive()}>
            <span class="row-icon"><Icon name="archive" /></span>
            <span class="row-label">Вернуть из архива</span>
          </button>
        {:else}
          <button type="button" class="action-row action-button" onclick={() => void archive(false)}>
            <span class="row-icon"><Icon name="archive" /></span>
            <span class="row-label">В архив</span>
          </button>
          {#if reasons.length > 0}
            <p class="note">Сначала подтвердите: {reasons.join(', ')}</p>
            <div class="force"><Button onclick={() => void archive(true)}>Всё равно архивировать</Button></div>
          {/if}
        {/if}
        <button type="button" class="action-row action-button remove" onclick={() => void askDelete()}>
          <span class="row-icon"><Icon name="trash" /></span>
          <span class="row-label">Переместить в корзину</span>
        </button>
      </div>
    {:else if view === 'snooze'}
      <div class="detail-body">
        <SnoozeMenu
          panel
          conversationId={item.id}
          snoozed={isSnoozed(item)}
          resetAt={limitResetAt(item.queue)}
          ondone={onclose}
          onerror={(err) => (saveError = errorText(err, 'Не удалось отложить сессию'))}
        />
      </div>
    {:else if view === 'groups'}
      <div class="detail-body">
        {#if ongroups}
          <div class="detail-top">
            <button type="button" class="link" onclick={ongroups}>Изменить список</button>
          </div>
        {/if}
        {#if groups.length > 0}
          <div class="chips">
            {#each groups as group (group.id)}
              <ChipToggle label={group.name} checked={members.includes(group.id)} onchange={(on) => void saveGroups(group.id, on)} />
            {/each}
          </div>
        {:else}
          <p class="note">Групп пока нет</p>
        {/if}
      </div>
    {:else if view === 'color'}
      <div class="detail-body">
        <ColorSwatches label="Цвет" options={swatches} value={color ?? ''} onchange={(key) => void saveColor(key)} />
        <button type="button" class="clear-color" aria-pressed={color === null} onclick={() => void saveColor(null)}>
          <span class="clear-dot" aria-hidden="true"></span>
          <span>Без цвета</span>
        </button>
      </div>
    {:else}
      <div class="detail-body fields">
        <div class="pair">
          {#if ModelPicker}<ModelPicker id="sheet-model" label="Модель" harness={item.harness.id} options={modelOptions} bind:value={model} onchange={(next) => void saveModel(next)} />{/if}
          <Select id="sheet-effort" label="Усилие" options={effortOptions} bind:value={effort} onchange={() => void saveEffort(effort)} />
        </div>
        {#if namedGo}<p class="note" data-go-pinned>{GO_PINNED_NOTE}</p>{/if}
        <ModelResolutionNote entry={harness?.models.find((entry) => entry.id === model)} />
        <Select id="sheet-permission" label="Режим разрешений" disabled={namedGo} hint={permissionPickerHint(permission, harness?.provider ?? item.harness?.provider, harness?.sandbox_unavailable)} options={permissionOptions} bind:value={permission} onchange={() => void savePermission(permission)} />
        <Toggle block label="Автопродолжение после лимитов" bind:checked={crunch} />
        {#if crunch}
          <Textarea id="sheet-resume" label="Текст продолжения" rows={2} bind:value={resumeText} onblur={() => void saveCrunch()} />
        {/if}
      </div>
    {/if}
    {#if saveError}<p class="error" role="alert">{saveError}</p>{/if}
    {#if stopping}<p class="note" role="status">Останавливаю процесс</p>{/if}
    {#if deleteError}<p class="error" role="alert">{deleteError}</p>{/if}
  </div>
{/snippet}

{#if confirmingDelete}
  <ConfirmDialog
    title={stopFirst ? 'Остановить и убрать в корзину?' : 'Переместить сессию в корзину?'}
    body={`${stopFirst ? `Процесс агента на машине ${item.machine.name} будет остановлен. ` : ''}Сессия «${item.title}» переместится в корзину. Её можно вернуть в течение 24 часов; История CLI на машине останется.`}
    confirmLabel={stopFirst ? 'Остановить и убрать' : 'В корзину'}
    danger
    onconfirm={() => { confirmingDelete = false; void remove(); }}
    onclose={() => { confirmingDelete = false; }}
  />
{/if}

{#if touch}
  <Sheet open title="Меню сессии" onclose={() => closeFromSheet()}>{@render fields()}</Sheet>
{:else}
  <div class="popover pop-motion" role="dialog" aria-label="Сессия" bind:this={panel} use:dismissable={{ onclose: dismissBy, keep: ownToggle }} style:top={`${top}px`} style:max-height={room === null ? undefined : `${room}px`}>
    {@render fields()}
  </div>
{/if}

<style>
  .popover {
    position: absolute;
    z-index: 3;
    left: var(--s3);
    right: var(--s3);
    overflow-x: hidden;
    overflow-y: auto;
    padding: var(--s6);
    border-radius: var(--radius-card);
    background: var(--surface);
    color: var(--text);
  }
  .sheet-view { display: flex; flex-direction: column; gap: var(--s4); min-width: 0; }
  .head { display: flex; align-items: center; gap: var(--s4); min-width: 0; }
  .color-dot { flex: none; width: var(--s6); height: var(--s6); border-radius: var(--radius-round); background: var(--muted); }
  .sheet-title { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: var(--fs-title); font-weight: var(--weight-semibold); line-height: var(--lh-tight); }
  .sheet-title:focus, .detail-title:focus { outline: none; }
  .title-input { flex: 1; min-width: 0; min-height: var(--target); padding: var(--s4) var(--s6); border: var(--s0); border-radius: var(--radius-sm); background: var(--raised); font-size: var(--fs-input); }
  .head-actions { flex: none; display: flex; align-items: center; gap: var(--s1); }
  .back { flex: none; display: inline-flex; align-items: center; gap: var(--s2); min-height: var(--target); min-width: var(--target); padding: var(--s2) var(--s4) var(--s2) var(--s2); border: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-meta); }
  .back :global(svg) { width: var(--icon); height: var(--icon); }
  .detail-title { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: var(--fs-title); }
  .actions { display: flex; flex-direction: column; min-width: 0; }
  .action-row { position: relative; display: flex; align-items: center; min-width: 0; }
  .actions > .action-row + .action-row::before, .lower > .action-row + .action-row::before {
    content: '';
    position: absolute;
    top: var(--s0);
    left: var(--s0);
    right: var(--s0);
    height: var(--hairline);
    background: var(--line);
    pointer-events: none;
  }
  .action-button {
    gap: var(--s5);
    width: 100%;
    min-height: var(--target);
    padding: var(--s2) var(--s4);
    border: var(--s0);
    border-radius: var(--radius-sm);
    background: var(--transparent);
    color: var(--text);
    font-size: var(--fs-body);
    text-align: left;
  }
  @media (hover: hover) and (pointer: fine) {
    .action-button:hover:not([aria-disabled='true']) { background: var(--popover-hover); }
  }
  .action-button[aria-disabled='true'] { opacity: var(--opacity-dim); cursor: default; }
  .row-icon { flex: none; display: inline-flex; align-items: center; justify-content: center; color: var(--secondary); }
  .row-label { flex: 1; min-width: 0; overflow-wrap: anywhere; }
  .summary { flex: 0 1 auto; min-width: 0; max-width: 50%; overflow: hidden; color: var(--secondary); font-size: var(--fs-meta); text-overflow: ellipsis; white-space: nowrap; }
  .chevron { flex: none; display: inline-flex; color: var(--muted); }
  .chevron :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  .swatch { display: block; width: var(--icon); height: var(--icon); border-radius: var(--radius-round); }
  .trail-dot { flex: none; width: var(--mark-large); height: var(--mark-large); border-radius: var(--radius-round); }
  .lower { display: flex; flex-direction: column; padding-top: var(--s4); border-top: var(--hairline) solid var(--line); min-width: 0; }
  .lower .remove { color: var(--danger); }
  .lower .remove .row-icon { color: var(--danger); }
  @media (hover: hover) and (pointer: fine) {
    .lower .remove:hover { background: var(--danger-soft); }
  }
  .detail-body { display: flex; flex-direction: column; gap: var(--s4); min-width: 0; }
  .fields { gap: var(--s6); }
  .pair { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--gauge-width)), 1fr)); gap: var(--s4); }
  .chips { display: flex; flex-wrap: wrap; gap: var(--s3); }
  .detail-top { display: flex; justify-content: flex-end; }
  .link { min-height: var(--target); padding-inline: var(--s4); border-radius: var(--radius-sm); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-meta); }
  .clear-color { display: flex; align-items: center; gap: var(--s4); width: 100%; min-height: var(--target); padding: var(--s2) var(--s4); border: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--text); text-align: left; }
  .clear-color[aria-pressed='true'] { background: var(--selected); }
  .clear-dot { flex: none; width: var(--icon); height: var(--icon); border-radius: var(--radius-round); border: var(--focus-width) solid var(--control-line); }
  .note { margin: var(--s2) var(--s4); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .force { display: flex; padding: var(--s2) var(--s4); }
  .error { margin: 0; color: var(--danger); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
