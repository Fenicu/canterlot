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
  const settled = $derived(
    input.state === 'rejected' ||
      input.state === 'cancelled' ||
      input.state === 'acceptance_unconfirmed' ||
      (input.state === 'accepted' && !agentWorking)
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
  {#if canBookmark || canBranch || canRewind}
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
  {/if}
{/snippet}

<!-- Программный фокус после прыжка: сообщение получает -1, чтобы экранный диктор прочитал его. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<article class="bubble" data-state={input.state} data-origin={input.origin?.kind} data-optimistic={input.optimistic ? '' : undefined} data-jump={highlight ? '' : undefined} tabindex={highlight ? -1 : undefined} use:enter>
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
    <div class="status-row" data-role="status-row">
      <p class="status">{label}{#if stampAt !== null}{stampSeparator}<time class="tap-target" datetime={new Date(stampAt).toISOString()} use:timeTip={stampAt}>{fmt.messageTime(stampAt, today)}</time>{/if}</p>
      {@render messageActions()}
    </div>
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
  /* Узкая лента: у футера две постоянные строки. Статус стоит сразу под текстом, обойма действий —
     своей строкой справа. Ширина пузыря не зависит от подписи: короткое сообщение не меняет размер,
     когда этап доставки сменяется временем, а действия не перескакивают между строками. */
  @container (max-width: 40rem) {
    .bubble { width: 100%; }
    .status-row { flex-direction: column; align-items: flex-start; row-gap: var(--s2); }
    /* Подпись дорожки держит тот же кегль и интервал, что и время: футер не меняет высоту,
       когда идущая доставка сменяется итогом. */
    .status-row :global(.st-status) { font-size: var(--fs-sm); line-height: var(--lh-body); }
    /* На своей строке цель касания больше не прячется в строку статуса: её высота честно
       входит в футер, а зазор до подписи остаётся постоянным. */
    .message-actions { align-self: flex-end; margin-left: var(--s0); margin-block: var(--s0); }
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
