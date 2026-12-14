<script lang="ts">
  import { getRuntime } from '#lib/app/runtime.js';
  import { errorText } from '#lib/api/errors.js';
  import { unconfirmed } from '#lib/ops/journal.js';
  import { durationMs } from '#lib/motion.js';
  import { rejectionLabel } from '#lib/format/labels.js';
  import { fmt } from '#lib/format/ru.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import AttachmentTile from '#lib/timeline/AttachmentTile.svelte';
  import { attachmentUrl, showsThumb, viewerKind } from '#lib/timeline/attachments.js';
  import type { Component } from 'svelte';
  import type { GalleryAnchor } from '#lib/viewer/gallery.js';
  import type { ViewerShot } from '#lib/viewer/shots.js';
  import StageTrack from '#lib/ui/StageTrack.svelte';
  import ConfirmDialog from '#lib/ui/ConfirmDialog.svelte';
  import type { Stage } from '#lib/ui/stage-track.js';
  import type { ChatStore } from '#lib/stores/chat.svelte.js';
  import type { ConversationBookmarks } from '#lib/bookmarks/store.svelte.js';
  import type { InputView } from '#lib/stores/inputs.js';
  import { STEER_RETURNED_LABEL, retryAsNew, returnToDraft, sendNow, sendNowCaption, steerInterruptsStep, steerSupported } from '#lib/timeline/QueueActions.js';
  import { editInput, editInputCaption } from '#lib/timeline/QueueActions.js';
  import { deliveryIndex, deliveryLabel } from '#lib/timeline/present.js';
  import { turnIsLive } from '#lib/composer/sendRules.js';
  import { originLabel } from '#lib/timeline/origin.js';
  import { BRANCH_LABEL, branchableInput } from '#lib/screens/chat/branch.js';
  import { REWIND_LABEL, rewindableInput } from '#lib/screens/chat/rewind.js';
  import Icon from '#lib/ui/Icon.svelte';
  import { timeTip } from '#lib/ui/time-tip.js';
  import { waitingForLink } from '#lib/sync/link.js';
  import Menu from '#lib/ui/Menu.svelte';
  import MenuItem from '#lib/ui/MenuItem.svelte';
  import { dismissable, type DismissReason } from '#lib/ui/dismiss.js';
  import { onDestroy, tick } from 'svelte';

  let { input, chat, agentWorking = false, highlight = false, bookmarks = null, markable = true, onBranch, onRewind, prefaceOpen, onTogglePreface }: { input: InputView; chat: ChatStore; agentWorking?: boolean; highlight?: boolean; bookmarks?: ConversationBookmarks | null; markable?: boolean; onBranch?: (inputId: string) => void; onRewind?: (inputId: string) => void; prefaceOpen?: boolean; onTogglePreface?: () => void } = $props();
  // Лента держит раскрытие по строке, чтобы виртуализация его не теряла; без неё пузырь помнит сам.
  let prefaceLocal = $state(false);
  const prefaceShown = $derived(prefaceOpen ?? prefaceLocal);
  function togglePreface() {
    if (onTogglePreface) onTogglePreface();
    else prefaceLocal = !prefaceLocal;
  }
  const today = $derived(ticker.day);
  let ask = $state<string | null>(null);
  let decided = $state<((ok: boolean) => void) | null>(null);

  function confirm(message: string): Promise<boolean> {
    ask = message;
    const { promise, resolve } = Promise.withResolvers<boolean>();
    decided = resolve;
    return promise;
  }

  function answer(ok: boolean) {
    decided?.(ok);
    decided = null;
    ask = null;
  }
  const stages: Stage[] = [
    { id: 'saved', label: 'сохранено' },
    { id: 'machine', label: 'на машине' },
    { id: 'sending', label: 'передаётся' },
    { id: 'accepted', label: 'принято' },
    { id: 'working', label: 'агент работает' }
  ];
  const offline = $derived(waitingForLink());
  const label = $derived(deliveryLabel(input.state, agentWorking, offline));
  const index = $derived(deliveryIndex(input.state));
  // Дорожка нужна, только пока доставка идёт; в истории она превратилась бы в самый громкий повторяющийся элемент.
  // Принятое сообщение дорожки и подписи успеха не показывает вовсе — даже пока агент работает:
  // подтверждение доставки хабом уже сказано молча, работу дальше показывает лента целиком.
  const accepted = $derived(input.state === 'accepted');
  const settled = $derived(
    input.state === 'rejected' ||
      input.state === 'cancelled' ||
      input.state === 'acceptance_unconfirmed' ||
      accepted
  );
  // Просмотрщик грузится при первом открытии: в ленте он нужен редко.
  let viewing = $state<{ index: number; anchor: GalleryAnchor | null } | null>(null);
  let Viewer = $state<Component<{ shots: ViewerShot[]; start?: number; title: string; heading: string; anchor?: GalleryAnchor | null; onclose: () => void }> | null>(null);
  // Картинки и ролики сообщения листаются в одном просмотрщике.
  const viewable = $derived(input.attachments.filter((file) => viewerKind(file) !== null));
  const shots = $derived<ViewerShot[]>(
    viewable.map((file) => ({
      media_id: file.attachment_id,
      src: attachmentUrl(file.attachment_id),
      mime: file.mime,
      kind: viewerKind(file) ?? 'image',
      name: file.name,
      size: file.size,
      caption: [file.name, file.size > 0 ? fmt.bytes(file.size) : ''].filter(Boolean).join(' · ')
    }))
  );

  async function view(attachmentId: string): Promise<void> {
    Viewer ??= (await import('#lib/timeline/MediaViewer.svelte')).default;
    const file = viewable.find((entry) => entry.attachment_id === attachmentId);
    viewing = {
      index: Math.max(0, viewable.findIndex((entry) => entry.attachment_id === attachmentId)),
      // Хаб перечисляет только картинки сессии: с ролика список сессии не открывается.
      anchor: file && viewerKind(file) === 'video' ? null : { kind: 'input_attachment', id: attachmentId }
    };
  }
  const unsure = $derived(unconfirmed(getRuntime().journal.ops.get(input.key)));

  // Входит только пузырь, который владелец отправил сейчас: ряды, вернувшиеся в окно при прокрутке, не оживают.
  function enter(node: HTMLElement): void {
    if (!input.optimistic || typeof node.animate !== 'function') return;
    if (durationMs('--duration-enter') <= 0) return;
    const root = getComputedStyle(document.documentElement);
    node.animate(
      [{ opacity: 0, transform: `translateY(${root.getPropertyValue('--shift-enter').trim() || '0px'})` }, { opacity: 1, transform: 'none' }],
      { duration: durationMs('--duration-enter'), easing: root.getPropertyValue('--ease-enter').trim() || 'ease-out' }
    );
  }
  const from = $derived(originLabel(input.origin));
  const bookmarked = $derived(input.id !== null && bookmarks?.has('input', input.id) === true);
  // Разделитель собирается в скрипте: Svelte срезает пробелы в начале и конце блока.
  const stampSeparator = ' · ';
  const stampAt = $derived(input.state === 'accepted' && input.createdAt !== null ? input.createdAt : null);
  const harnessId = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
  const turnLive = $derived(turnIsLive(chat.activity, chat.queue.run_slot));
  // Кнопка видна, пока сообщение ждёт в очереди, а ход идёт: по умолчанию оно
  // ушло бы следующим ходом, «Отправить сейчас» вливает его в текущий.
  const showSendNow = $derived(input.state === 'queued' && input.id !== null && turnLive && steerSupported);
  let sendingNow = $state(false);
  let sendNowReason = $state<string | null>(null);
  let sendNowSent = $state(false);

  // Правка — в самом пузыре: текст уже на месте, черновик композера не трогаем.
  let editing = $state(false);
  // Откаченное только читается: ни закладок, ни веток, ни повторов.
  const rewound = $derived(Boolean(input.rewoundBy));
  const canBookmark = $derived(markable && !rewound && input.id !== null && !editing && input.state === 'accepted');
  const canBranch = $derived(onBranch !== undefined && !rewound && !editing && branchableInput(input));
  const canRewind = $derived(onRewind !== undefined && !editing && rewindableInput(input));
  const hasActions = $derived(canBookmark || canBranch || canRewind);

  // Узкая лента: постоянная обойма действий съедала отдельную строку ради трёх значков,
  // поэтому там одна кнопка «⋯» открывает то же меню. Кнопка и ожидание живут здесь,
  // а видна эта пара только в узком контейнере ленты (см. стили ниже).
  let menuOpen = $state(false);
  let menuPos = $state<{ left: number; top: number; maxHeight: number } | null>(null);
  let host = $state<HTMLElement | undefined>(undefined);
  let moreButton = $state<HTMLButtonElement | undefined>(undefined);
  let menuHost = $state<HTMLElement | undefined>(undefined);

  /**
   * Видимая часть ближайшей прокручиваемой области: лента обрезает меню по своему краю,
   * который стоит выше низа окна (композер и док ниже), а маска ленты гасит ещё --s6 у краёв.
   * Окно целиком здесь не граница: меню под пузырём оказалось бы под композером.
   */
  function clipRect(): DOMRect {
    let node: HTMLElement | null = host?.parentElement ?? null;
    while (node && node !== document.body && node !== document.documentElement) {
      const style = getComputedStyle(node);
      if (/(auto|scroll)/.test(style.overflowY)) {
        const rect = node.getBoundingClientRect();
        if (rect.width > 0 && rect.height > 0) {
          const inset = parseFloat(style.getPropertyValue('--s6')) || 0;
          return new DOMRect(rect.left, rect.top + inset, rect.width, Math.max(0, rect.height - inset * 2));
        }
      }
      node = node.parentElement;
    }
    return new DOMRect(0, 0, window.innerWidth, window.innerHeight);
  }

  function openMenu() {
    if (!hasActions || menuOpen || !moreButton) return;
    const trigger = moreButton.getBoundingClientRect();
    if (trigger.width > 0) {
      const style = getComputedStyle(moreButton);
      const token = (name: string, fallback: number) => parseFloat(style.getPropertyValue(name)) || fallback;
      const clip = clipRect();
      const gap = token('--s2', 4);
      const gutter = token('--gutter', token('--s6', 12));
      const count = [canRewind, canBranch, canBookmark].filter(Boolean).length;
      // Высота меню известна из числа пунктов до рендера; ширина уточняется по факту в tick ниже.
      const height = count * token('--target', 44) + token('--s3', 6) * 2;
      const width = Math.min(
        Math.max(token('--preview-height', trigger.width), trigger.width),
        Math.max(0, clip.width - gutter * 2)
      );
      const maxHeight = Math.max(0, clip.height - gutter * 2);
      let top = trigger.bottom + gap;
      if (top + height > clip.bottom - gap) top = trigger.top - gap - height;
      top = Math.min(Math.max(top, clip.top + gutter), Math.max(clip.top + gutter, clip.bottom - gutter - height));
      const left = Math.min(
        Math.max(trigger.right - width, clip.left + gutter),
        Math.max(clip.left + gutter, clip.right - gutter - width)
      );
      menuPos = { left, top, maxHeight };
    }
    menuOpen = true;
    void tick().then(() => {
      if (!menuOpen || !menuHost || !moreButton) return;
      // Фактическая ширина меню может отличаться от оценки по токену: правый край держим у кнопки.
      const rect = menuHost.getBoundingClientRect();
      const trigger = moreButton.getBoundingClientRect();
      if (rect.width > 0 && trigger.width > 0 && menuPos) {
        const clip = clipRect();
        const gutter = parseFloat(getComputedStyle(moreButton).getPropertyValue('--gutter')) || 12;
        const left = Math.min(
          Math.max(trigger.right - rect.width, clip.left + gutter),
          Math.max(clip.left + gutter, clip.right - gutter - rect.width)
        );
        if (Math.abs(left - menuPos.left) > 1) menuPos = { ...menuPos, left };
      }
      menuHost.querySelector<HTMLElement>('[role="menuitem"]')?.focus({ preventScroll: true });
    });
  }

  // Открытое меню не следует за лентой: прокрутка или смена размера закрывают его,
  // иначе неподвижный блок повис бы не у своей кнопки. Открытие прокрутку не запускает.
  $effect(() => {
    if (!menuOpen) return;
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && menuHost?.contains(event.target)) return;
      closeMenu();
    };
    const onResize = () => closeMenu();
    window.addEventListener('scroll', onScroll, { capture: true, passive: true });
    window.addEventListener('resize', onResize);
    return () => {
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('resize', onResize);
    };
  });

  function closeMenu(reason?: DismissReason) {
    if (!menuOpen) return;
    menuOpen = false;
    if (reason === 'escape') moreButton?.focus({ preventScroll: true });
  }

  function pick(action: () => void) {
    closeMenu();
    action();
  }

  // Пока действий не осталось (сообщение откачено, началась правка), открытое меню бесцельно.
  $effect(() => {
    if (!hasActions) menuOpen = false;
  });

  // Долгое нажатие пальцем — второй вход в то же меню, только в узкой ленте, где видна «⋯»:
  // на широкой ленте касание открывает невидимую кнопку-ловушку, а выделение и подсказка
  // времени там принадлежат тексту и отметке. Мышь не ждём вовсе. Движение раньше срока
  // отменяет ожидание, поэтому прокрутка и выделение текста не превращаются в меню,
  // а контекстное меню после такого движения браузеру не перехватываем.
  let pressTimer: number | undefined;
  let pressX = 0;
  let pressY = 0;
  let pressMoved = false;
  let lastPointerType = '';

  function cancelPress() {
    if (pressTimer !== undefined) window.clearTimeout(pressTimer);
    pressTimer = undefined;
  }

  /** Та же граница, что у контейнерного запроса ниже: шире 40rem кнопка «⋯» скрыта. */
  function narrowFeed(): boolean {
    const wrap = host?.closest('.feed-wrap');
    if (!wrap) return true;
    const rootSize = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
    return wrap.getBoundingClientRect().width <= 40 * rootSize;
  }

  function pressTarget(event: PointerEvent | MouseEvent): boolean {
    const target = event.target;
    return target instanceof Element && target.closest('button, a, time, textarea, input, select, [role="menu"]') !== null;
  }

  function pressStart(event: PointerEvent) {
    lastPointerType = event.pointerType;
    pressMoved = false;
    cancelPress();
    if (menuOpen || editing || !hasActions || event.pointerType === 'mouse' || pressTarget(event) || !narrowFeed()) return;
    pressX = event.clientX;
    pressY = event.clientY;
    pressTimer = window.setTimeout(() => {
      pressTimer = undefined;
      openMenu();
    }, 500);
  }

  function pressMove(event: PointerEvent) {
    if (pressTimer === undefined) return;
    // Десять CSS px — уверенное движение пальца, а не дрожание на месте.
    if (Math.hypot(event.clientX - pressX, event.clientY - pressY) > 10) {
      pressMoved = true;
      cancelPress();
    }
  }

  function pressContext(event: MouseEvent) {
    cancelPress();
    // Контекстное событие пальца без движения приходит вместо нашей выдержки: открываем то же меню.
    // После движения, мышью или на широкой ленте родное поведение (выделение, подсказка
    // времени, меню браузера) не трогаем.
    if (lastPointerType !== 'touch' && lastPointerType !== 'pen') return;
    if (pressMoved || editing || !hasActions || pressTarget(event) || !narrowFeed()) return;
    event.preventDefault();
    openMenu();
  }

  onDestroy(cancelPress);
  let editText = $state('');
  let editKept = $state<string[]>([]);
  let editRevision = $state(1);
  let editBusy = $state(false);
  let editError = $state<string | null>(null);
  /** Повтор не удалось даже записать на устройстве: пузыря нового сообщения нет, причина видна здесь. */
  let retryError = $state<string | null>(null);
  let editClosedNote = $state<string | null>(null);

  function startEdit() {
    editText = input.text;
    editKept = input.attachments.map((file) => file.attachment_id);
    editRevision = input.revision;
    editError = null;
    editClosedNote = null;
    editing = true;
  }

  function dropEditAttachment(attachmentId: string) {
    editKept = editKept.filter((id) => id !== attachmentId);
  }

  async function saveEdit() {
    if (editBusy || !input.id) return;
    editBusy = true;
    editError = null;
    try {
      const outcome = await editInput(input, chat.id, editText, editKept, editRevision);
      if (outcome === 'saved' || outcome === 'noop') {
        editing = false;
      } else {
        editError = editInputCaption(outcome.reason);
        if (outcome.reason === 'revision_conflict') {
          // Показываем текст, который уже сохранила другая сессия, и продолжаем
          // правку с её ревизией: иначе повтор снова упрётся в конфликт.
          editText = input.text;
          editKept = input.attachments.map((file) => file.attachment_id);
          editRevision = input.revision;
        }
        if (outcome.reason === 'input_not_queued') {
          editClosedNote = editError;
          editing = false;
        }
      }
    } finally {
      editBusy = false;
    }
  }

  async function doSendNow() {
    if (sendingNow) return;
    sendingNow = true;
    sendNowReason = null;
    try {
      const outcome = await sendNow(input, chat.id);
      if (outcome !== 'requested' && outcome !== 'noop') {
        sendNowReason = sendNowCaption(outcome.reason);
      } else if (outcome === 'requested') {
        sendNowSent = true;
      }
    } finally {
      sendingNow = false;
    }
  }
</script>

{#snippet messageActions()}
  {#if hasActions}
    <div class="actions message-actions" data-role="bubble-actions">
      {#if canRewind}
        <IconButton icon="undo" label={REWIND_LABEL} onclick={() => onRewind?.(input.id!)} />
      {/if}
      {#if canBranch}
        <IconButton icon="branch" label={BRANCH_LABEL} onclick={() => onBranch?.(input.id!)} />
      {/if}
      {#if canBookmark}
        <IconButton
          icon="bookmark"
          solid={bookmarked}
          pressed={bookmarked}
          active={bookmarked}
          inert={!bookmarks}
          label={bookmarked ? 'Убрать из избранного' : 'В избранное'}
          onclick={() => bookmarks && void bookmarks.toggle('input', input.id!)}
        />
      {/if}
    </div>
    <button
      type="button"
      class="bubble-more"
      data-bubble-more
      bind:this={moreButton}
      aria-label="Действия с сообщением"
      aria-haspopup="menu"
      aria-expanded={menuOpen}
      onclick={() => (menuOpen ? closeMenu() : openMenu())}
    >
      <Icon name="more" />
    </button>
    {#if menuOpen}
      <div
        class="bubble-menu"
        bind:this={menuHost}
        style:left={menuPos ? `${menuPos.left}px` : undefined}
        style:top={menuPos ? `${menuPos.top}px` : undefined}
        style:max-height={menuPos ? `${menuPos.maxHeight}px` : undefined}
        use:dismissable={{ onclose: (reason) => closeMenu(reason), keep: (target) => moreButton?.contains(target) ?? false }}
        onfocusout={(event) => {
          // Уход фокуса на саму «⋯» закрытием не считается: следующее нажатие по ней
          // должно именно закрыть меню, а не открыть заново следом за focusout.
          const next = event.relatedTarget;
          if (next instanceof Node && !event.currentTarget.contains(next) && next !== moreButton) closeMenu();
        }}
      >
        <Menu label="Действия с сообщением">
          {#if canRewind}
            <MenuItem icon="undo" onclick={() => pick(() => onRewind?.(input.id!))}>{REWIND_LABEL}</MenuItem>
          {/if}
          {#if canBranch}
            <MenuItem icon="branch" onclick={() => pick(() => onBranch?.(input.id!))}>{BRANCH_LABEL}</MenuItem>
          {/if}
          {#if canBookmark}
            <MenuItem icon="bookmark" disabled={!bookmarks} onclick={() => pick(() => { if (bookmarks) void bookmarks.toggle('input', input.id!); })}>
              {bookmarked ? 'Убрать из избранного' : 'В избранное'}
            </MenuItem>
          {/if}
        </Menu>
      </div>
    {/if}
  {/if}
{/snippet}

<!-- Программный фокус после прыжка: сообщение получает -1, чтобы экранный диктор прочитал его. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<article
  class="bubble"
  bind:this={host}
  data-state={input.state}
  data-origin={input.origin?.kind}
  data-optimistic={input.optimistic ? '' : undefined}
  data-compact={accepted && !editing && input.attachments.length === 0 ? '' : undefined}
  data-jump={highlight ? '' : undefined}
  tabindex={highlight ? -1 : undefined}
  onpointerdown={pressStart}
  onpointermove={pressMove}
  onpointerup={cancelPress}
  onpointercancel={cancelPress}
  oncontextmenu={pressContext}
  use:enter
>
  {#if from}<p class="origin">{from}</p>{/if}
  {#if input.preface !== undefined}
    <div class="preface">
      <button type="button" class="preface-toggle" aria-expanded={prefaceShown} onclick={togglePreface}>
        <span class="chevron"><Icon name="chevron" /></span>История до точки ветвления
      </button>
      {#if prefaceShown}
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="preface-text" role="region" aria-label="История до точки ветвления" tabindex="0">{input.preface.trimEnd()}</div>
      {/if}
    </div>
  {/if}
  {#if editing}
    <div data-unsaved-edit><Textarea label="Текст сообщения" id="edit-{input.key}" bind:value={editText} /></div>
    {#if editKept.length > 0}
      <ul class="files">
        {#each input.attachments.filter((file) => editKept.includes(file.attachment_id)) as file (file.attachment_id)}
          <li class="edit-file">
            <AttachmentTile {file} onopen={() => void view(file.attachment_id)} />
            <IconButton icon="close" label="Убрать вложение {file.name}" onclick={() => dropEditAttachment(file.attachment_id)} />
          </li>
        {/each}
      </ul>
    {/if}
    {#if editError}<p class="reason">{editError}</p>{/if}
    <div class="actions">
      {#if editBusy}
        <Button variant="primary" disabled={true} reason="Сохраняется…">Сохранить</Button>
      {:else}
        <Button variant="primary" onclick={() => void saveEdit()}>Сохранить</Button>
      {/if}
      <Button onclick={() => { editing = false; }}>Отмена</Button>
    </div>
  {:else}
  <p class="text">{input.text}</p>
  {#if input.attachments.length > 0}
    <ul class="files">
      {#each input.attachments as file (file.attachment_id)}
        <li class:image={showsThumb(file)}><AttachmentTile {file} onopen={() => void view(file.attachment_id)} /></li>
      {/each}
    </ul>
  {/if}
  {/if}
  {#if input.revision > 1 && !editing}<p class="edited">Изменено</p>{/if}
  {#if editClosedNote && !editing && input.state === 'queued'}<p class="reason">{editClosedNote}</p>{/if}
  {#if settled}
    {#if !accepted || stampAt !== null || hasActions}
      <div class="status-row" data-role="status-row">
        {#if accepted}
          <span class="sr-only">Принято агентом</span>
          {#if stampAt !== null}<p class="status"><time class="tap-target" datetime={new Date(stampAt).toISOString()} use:timeTip={stampAt}>{fmt.messageTime(stampAt, today)}</time></p>{/if}
        {:else}
          <p class="status">{label}{#if stampAt !== null}{stampSeparator}<time class="tap-target" datetime={new Date(stampAt).toISOString()} use:timeTip={stampAt}>{fmt.messageTime(stampAt, today)}</time>{/if}</p>
        {/if}
        {@render messageActions()}
      </div>
    {:else}
      <span class="sr-only">Принято агентом</span>
    {/if}
  {:else}
    <div class="status-row" data-role="status-row">
      <StageTrack {stages} {index} state="active" form="compact" label="Доставка сообщения" status={label} />
      {@render messageActions()}
    </div>
  {/if}
  {#if input.state === 'saving' && offline}
    <p class="reason">отправлю, когда связь вернётся</p>
  {/if}
  {#if unsure}
    <p class="reason">Отправка не подтверждена, повторяю</p>
    <div class="actions"><Button onclick={() => getRuntime().journal.retryNow(input.key)}>Повторить сейчас</Button></div>
  {/if}
  {#if input.state === 'acceptance_unconfirmed' && !rewound}
    <div class="actions">
      <Button
        onclick={() => {
          retryError = null;
          retryAsNew(input, {
            ops: getRuntime().journal,
            chat,
            conversationId: chat.id,
            confirm
          }).catch((err: unknown) => {
            retryError = errorText(err, 'Повторная отправка не удалась');
          });
        }}
      >Отправить повторно как новое</Button>
    </div>
    {#if retryError}<p class="reason">{retryError}</p>{/if}
  {/if}
  {#if input.state === 'queued' && input.id !== null && !editing}
    <div class="actions">
      <Button onclick={() => startEdit()}>Изменить</Button>
      {#if showSendNow}
        {#if sendingNow}
          <Button disabled={true} reason="Отправляется…">Отправить сейчас</Button>
        {:else}
          <Button onclick={() => void doSendNow()}>Отправить сейчас</Button>
        {/if}
      {/if}
    </div>
    {#if showSendNow && steerInterruptsStep(harnessId)}<p class="reason">Прервёт текущий шаг</p>{/if}
    {#if sendNowReason}<p class="reason">{sendNowReason}</p>{/if}
    {#if input.steer === 'returned'}<p class="reason">{STEER_RETURNED_LABEL}</p>
    {:else if sendNowSent || input.steer === 'pending'}<p class="reason">Вливается в идущий ход</p>{/if}
  {:else if sendNowReason && input.state === 'queued'}
    <p class="reason">{sendNowReason}</p>
  {/if}
  {#if input.state === 'rejected'}
    {#if input.rejection}<p class="reason">{rejectionLabel(input.rejection)}</p>{/if}
    {#if !rewound}
      {#if input.preface !== undefined}<p class="reason">В черновик вернётся только ваш текст, без истории ветки</p>{/if}
      <div class="actions">
        <Button
          onclick={() =>
            returnToDraft(input, {
              drafts: getRuntime().drafts,
              conversationId: chat.id,
              chat
            })}
        >Вернуть в черновик</Button>
      </div>
    {/if}
  {/if}
</article>
{#if viewing !== null && Viewer}
  <Viewer {shots} start={viewing.index} anchor={viewing.anchor} title={input.text.slice(0, 80) || 'Сообщение'} heading="Вложения" onclose={() => { viewing = null; }} />
{/if}
{#if ask}
  <ConfirmDialog title="Повторная отправка" body={ask} confirmLabel="Отправить" onconfirm={() => answer(true)} onclose={() => answer(false)} />
{/if}

<style>
  .bubble {
    --st-surface: var(--accent-soft);
    --jump-rest: var(--accent-soft);
    position: relative;
    width: fit-content;
    min-width: 0;
    max-width: var(--bubble-max);
    margin-left: auto;
    background: var(--accent-soft);
    border-radius: var(--radius-card);
    padding: var(--s5) var(--s6);
    display: flex;
    flex-direction: column;
    gap: var(--s3);
  }
  .bubble[data-origin] { --st-surface: var(--raised); --jump-rest: var(--raised); background: var(--raised); }
  /* Цель прыжка вспыхивает тоном акцента сразу, держится миг и гаснет до своего фона: глаз находит её, движения строки нет. */
  .bubble[data-jump] {
    --jump-peak: color-mix(in srgb, var(--accent) var(--jump-glow-share), var(--jump-rest));
    animation: jump-glow var(--duration-jump-glow) var(--ease-jump-glow) both;
  }
  .bubble[data-jump]:focus {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  @keyframes jump-glow {
    0%, 15% { background-color: var(--jump-peak); }
    100% { background-color: var(--jump-rest); }
  }
  /* Без движения подсветка стоит ровным тоном, пока лента держит цель, и снимается сразу. */
  @media (prefers-reduced-motion: reduce) {
    .bubble[data-jump] { animation: none; background-color: var(--jump-peak); }
  }
  :global(:root[data-motion='off']) .bubble[data-jump] { background-color: var(--jump-peak); }
  .origin { color: var(--secondary); font-size: var(--fs-sm); font-weight: var(--weight-medium); }
  .bubble[data-state='rejected'] { background: var(--danger-soft); }
  p { margin: 0; overflow-wrap: anywhere; }
  .text { white-space: pre-wrap; }
  /* Узкий пузырь не ужимает состояние доставки и не рвёт обойму действий: она целиком уходит
     на свою строку, а строка состояния остаётся целой. Запас между строками покрывает
     отрицательное поле обоймы, поэтому цель касания не заходит на текст строки статуса. */
  .status-row { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s3); row-gap: calc(var(--s3) + (var(--target) - var(--fs-sm) * var(--lh-body)) / 2); min-width: 0; }
  /* Над строкой статуса стоят вложения: цель закладки выступает выше строки на половину остатка цели
     и заходила бы на плитку. Пузырь с вложениями отдаёт этот зазор строке, а без вложений своей высоты
     не меняет; лишний 1 px оставляет между целью и плиткой чистую полосу. */
  .files + .status-row { margin-block-start: calc((var(--target) - var(--fs-sm) * var(--lh-body)) / 2 - var(--s3) + var(--hairline)); }
  .status { min-width: 0; }
  .status, .reason { color: var(--secondary); font-size: var(--fs-sm); }
  /* Значок держит цель касания, но не делает строку статуса выше: поле съедается отрицательным отступом.
     Обойма не сжимается: иначе последняя кнопка отрывалась бы от пары и вставала отдельной строкой. */
  .message-actions { flex: none; align-items: center; margin-left: auto; margin-block: calc((var(--target) - var(--fs-sm) * var(--lh-body)) / -2); }
  /* Кнопка «⋯» живёт только в узкой ленте; на широкой оболочка действий остаётся как была.
     Сама кнопка прячется, а не её значок: скрытая цель не попадает в порядок табуляции. */
  .bubble-more { display: none; min-width: var(--target); min-height: var(--target); align-items: center; justify-content: center; border: var(--s0); border-radius: var(--radius-round); background: var(--transparent); color: var(--secondary); padding: var(--s0); flex: none; }
  /* Покой прозрачен, как в макете: круг выделяется только нажатием и открытым меню. */
  .bubble-more:active, .bubble-more[aria-expanded='true'] { background: var(--raised); }
  /* Меню неподвижно у кнопки в координатах окна и вписано в видимую часть ленты при открытии;
     прокрутка ленты его закрывает (см. скрипт), поэтому за пузырём оно не следует. */
  .bubble-menu { position: fixed; z-index: 5; width: max-content; max-width: calc(100vw - var(--gutter) * 2); overflow-x: hidden; overflow-y: auto; overscroll-behavior: contain; }
  .bubble[data-state='accepted'] .status time { color: var(--time); }
  /* Узкая лента: у футера две постоянные строки. Статус стоит сразу под текстом, обойма действий —
     своей строкой справа. Ширина пузыря не зависит от подписи: короткое сообщение не меняет размер,
     когда этап доставки сменяется временем, а действия не перескакивают между строками. */
  @container (max-width: 40rem) {
    .bubble { width: 100%; }
    .status-row { flex-direction: column; align-items: flex-start; row-gap: var(--s2); }
    /* Подпись дорожки держит тот же кегль и интервал, что и время: футер не меняет высоту,
       когда идущая доставка сменяется итогом. */
    .status-row :global(.st-status) { font-size: var(--fs-sm); line-height: var(--lh-body); }
    /* Постоянную обойму в узкой ленте заменяет одна кнопка «⋯»: три цели по --target
       больше не занимают свою строку под каждым сообщением. */
    .bubble .message-actions { display: none; }
    .bubble-more { display: inline-flex; align-self: flex-end; }
    /* Принятое сообщение без вложений в узкой ленте собирается в одну строку: текст, время
       и кнопка «⋯» подряд, пузырь обнимает их по содержимому. Вертикальное поле ужато до --s3,
       поэтому высота строки держится на честной цели кнопки в 44 px без отрицательных полей:
       цель целиком внутри пузыря и не залезает на предыдущую строку текста. Длинный текст
       пузырь не раздвигает шире обычного запрета, а время с кнопкой уходят на строку ниже
       с зазором --s4. */
    .bubble[data-compact] { width: fit-content; flex-direction: row; flex-wrap: wrap; align-items: center; gap: var(--s4) var(--s5); padding-block: var(--s3); }
    /* Принятое сообщение с вложениями во всю ширину: время и «⋯» делят строку под файлами,
       а не стоят двумя строками, как служебная подпись в колонке узкой ленты. */
    .bubble[data-state='accepted']:not([data-compact]) .status-row { flex-direction: row; flex-wrap: nowrap; align-items: center; }
    .bubble[data-state='accepted']:not([data-compact]) .bubble-more { align-self: center; margin-left: auto; }
    .bubble[data-compact] .text { flex: 0 1 auto; min-width: 0; }
    .bubble[data-compact] .origin, .bubble[data-compact] .preface { flex-basis: 100%; }
    .bubble[data-compact] .status-row { flex-direction: row; flex-wrap: nowrap; align-items: center; flex: 0 1 auto; margin-left: auto; gap: var(--s4); row-gap: var(--s2); }
    .bubble[data-compact] .edited { flex-basis: 100%; }
  }
  [data-state='rejected'] .status { color: var(--danger); font-weight: var(--weight-medium); }
  [data-state='acceptance_unconfirmed'] .status { color: var(--warning); }
  .files { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s2); margin: 0; padding: 0; list-style: none; }
  li { display: flex; min-width: 0; max-width: 100%; }
  /* Картинки делят строку попарно: одна держит 160 px, две сжимаются до половины списка. */
  li.image { flex: 0 1 calc(var(--s15) * 2.5); }
  li.image:has(~ li.image), li.image ~ li.image { flex-basis: calc((100% - var(--s2)) / 2); }
  li.image :global(.thumb) { width: 100%; }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .edit-file { align-items: center; gap: var(--s2); }
  .preface { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .preface-toggle { display: flex; align-items: center; gap: var(--s2); min-height: var(--target); border: 0; background: var(--transparent); color: var(--secondary); padding: var(--s0); font-size: var(--fs-sm); text-align: left; }
  .chevron { display: flex; flex: none; transition: transform var(--duration-fast) var(--ease); }
  .chevron :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  .preface-toggle[aria-expanded='true'] .chevron { transform: rotate(90deg); }
  .preface-text { max-height: calc(var(--s15) * 6); overflow: auto; overscroll-behavior: contain; white-space: pre-wrap; overflow-wrap: anywhere; color: var(--secondary); font-size: var(--fs-sm); }
  .edited { color: var(--secondary); font-size: var(--fs-sm); }
</style>
