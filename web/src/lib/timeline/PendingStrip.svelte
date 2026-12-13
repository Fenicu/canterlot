<script lang="ts">
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import { intents } from '#lib/ops/intent.js';
  import { deleteScheduled, interrupt, patchScheduled } from '#lib/api/client.js';
  import { getRuntime } from '#lib/app/runtime.js';
  import { unconfirmed } from '#lib/ops/journal.js';
  import { returnToComposer } from '#lib/composer/returned.js';
  import { cancelInput } from '#lib/timeline/QueueActions.js';
  import { STEER_RETURNED_LABEL, editInput, editInputCaption, sendNow, sendNowCaption, steerLabel, steerSupported } from '#lib/timeline/QueueActions.js';
  import { dismissable } from '#lib/ui/dismiss.js';
  import { waitingForLink } from '#lib/sync/link.js';
  import type { InputView } from '#lib/stores/inputs.js';
  import AttachmentTile from '#lib/timeline/AttachmentTile.svelte';
  import { localPendingProblem, pendingCountLabel, pendingSummary } from '#lib/timeline/pendingSummary.js';
  import { turnIsLive } from '#lib/composer/sendRules.js';
  import { CANCEL_REQUESTED_LABEL } from '#lib/stores/inputs.js';
  import type { ChatStore, ScheduledMessage } from '#lib/stores/chat.svelte.js';
  import { deliveryLabel, scheduledLabel } from '#lib/timeline/present.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import { tick, untrack } from 'svelte';
  import { gapFold } from '#lib/ui/fold.js';
  import { swapOn } from '#lib/ui/swap.js';

  // `phone`: очередь живёт только в листе, а телефонный ряд над полем показывает лишь счётчик.
  // Экземпляр один и тот же при смене раскладки: правки, набранные в очереди, не размонтируются.
  // `queueProblem` — наружу только счётчик локальных отказов: свёрнутый ряд показывает предупреждение,
  // не зная текстов строк и не держа второй копии пометок полосы.
  let { chat, phone = false, sheetOpen = $bindable(false), queueProblem = $bindable<string | null>(null) }: { chat: ChatStore; phone?: boolean; sheetOpen?: boolean; queueProblem?: string | null } = $props();
  const summary = $derived(pendingSummary(chat));
  const items = $derived(summary.items);
  const today = $derived(ticker.day);
  const scheduled = $derived(summary.scheduled);
  const failed = $derived(summary.failed);
  let lost = $state<Record<string, boolean>>({});
  let notes = $state<Record<string, string>>({});
  let editId = $state<string | null>(null);
  let editText = $state('');
  let editAt = $state('');
  let expanded = $state(false);

  const COLLAPSE_ABOVE = 3;
  const VISIBLE = 2;
  const total = $derived(summary.total);
  const collapsed = $derived(!phone && !expanded && total > COLLAPSE_ABOVE);
  // Сначала показываем очередь: одно скрытое сообщение заняло бы столько же места, сколько строка «Ещё».
  const shownItems = $derived(collapsed ? items.slice(0, VISIBLE) : items);
  const shownScheduled = $derived(collapsed ? scheduled.slice(0, Math.max(0, VISIBLE - shownItems.length)) : scheduled);
  const shownFailed = $derived(collapsed ? failed.slice(0, Math.max(0, VISIBLE - shownItems.length - shownScheduled.length)) : failed);
  const hidden = $derived(total - shownItems.length - shownScheduled.length - shownFailed.length);

  // Подпись кнопки называет сообщение: одинаковые «Изменить» в соседних строках не различить на слух.
  const short = (text: string): string => (text.length > 32 ? `${text.slice(0, 32).trimEnd()}…` : text);

  function textOf(item: ScheduledMessage): string {
    return item.content.map((block) => (block.type === 'text' ? block.text : '')).join('');
  }

  function atOf(item: ScheduledMessage): string {
    const parsed = Date.parse(item.run_at);
    return Number.isFinite(parsed) ? scheduledLabel(parsed, today) : 'Отправится позже';
  }

  function takeBackFailed(item: ScheduledMessage) {
    chat.scheduled = chat.scheduled.filter((job) => job.id !== item.id);
    void returnToComposer(
      chat.id,
      { text: textOf(item), attachments: item.attachment_ids.map((id) => ({ id })) },
      getRuntime().drafts
    );
  }

  let cancelNotes = $state<Record<string, string>>({});
  let editError = $state('');
  let savingScheduled = $state(false);
  let interruptError = $state('');

  async function cancel(key: string) {
    const input = chat.inputs.get(key);
    if (!input) return;
    cancelNotes = Object.fromEntries(Object.entries(cancelNotes).filter(([noted]) => noted !== key));
    const outcome = await cancelInput(input);
    // Прервать ход предлагаем только по ответу хаба «передача началась», а не по обрыву связи.
    if (outcome === 'lost') lost = { ...lost, [key]: true };
    else if (typeof outcome === 'object') cancelNotes = { ...cancelNotes, [key]: outcome.failed };
  }

  async function interruptRun() {
    interruptError = '';
    try {
      const id = chat.id;
      await intents.run(`interrupt:${id}`, (key) => interrupt(id, key));
    } catch (err) {
      interruptError = errorText(err, 'Прервать не удалось');
    }
  }

  // На телефоне недопечатанная правка отложенной отправки переживает закрытие обоих листов:
  // черновик локален, ничего само не отправляется, сброс — только сохранением.
  let scheduledDrafts = $state<Record<string, { text: string; at: string }>>({});
  $effect(() => {
    const id = editId;
    const text = editText;
    const at = editAt;
    // Текущий набор черновиков читаем вне подписки: эффект ведёт сам факт правки, а не свои записи.
    if (phone && id) untrack(() => { scheduledDrafts = { ...scheduledDrafts, [id]: { text, at } }; });
  });

  function dropScheduledDraft(id: string) {
    if (!(id in scheduledDrafts)) return;
    const next = { ...scheduledDrafts };
    delete next[id];
    scheduledDrafts = next;
  }

  function openEdit(id: string, text: string, raw: string) {
    editId = id;
    const draft = phone ? scheduledDrafts[id] : undefined;
    if (draft) {
      editText = draft.text;
      editAt = draft.at;
      return;
    }
    editText = text;
    const parsed = Date.parse(raw);
    if (!Number.isFinite(parsed)) {
      editAt = '';
      return;
    }
    const local = new Date(parsed);
    const pad = (n: number) => String(n).padStart(2, '0');
    editAt = `${local.getFullYear()}-${pad(local.getMonth() + 1)}-${pad(local.getDate())}T${pad(local.getHours())}:${pad(local.getMinutes())}`;
  }

  async function saveEdit() {
    const id = editId;
    if (!id) return;
    const at = Date.parse(editAt);
    const body = {
      content: [{ type: 'text' as const, text: editText }],
      run_at: Number.isFinite(at) ? new Date(at).toISOString() : undefined
    };
    editError = '';
    savingScheduled = true;
    try {
      await intents.run(`scheduled-edit:${id}:${JSON.stringify(body)}`, (key) => patchScheduled(id, body, key));
      dropScheduledDraft(id);
      editId = null;
    } catch (err) {
      if (err instanceof ApiError && err.code === 'not_pending') {
        notes = { ...notes, [id]: 'Уже отправлено' };
        dropScheduledDraft(id);
        editId = null;
      } else editError = errorText(err, 'Сохранить не удалось');
    } finally {
      savingScheduled = false;
    }
  }

  async function cancelScheduled(id: string) {
    try {
      await intents.run(`scheduled-cancel:${id}`, (key) => deleteScheduled(id, key));
    } catch (err) {
      notes = {
        ...notes,
        [id]: err instanceof ApiError && err.code === 'not_pending' ? 'Уже отправлено' : errorText(err, 'Отменить не удалось')
      };
    }
  }

  function retryUnknown(key: string) {
    getRuntime().journal.retryNow(key);
  }

  const turnLive = $derived(turnIsLive(chat.activity, chat.queue.run_slot));
  const harnessId = $derived((chat.detail?.harness as { id?: string } | undefined)?.id ?? '');
  const canSteer = $derived(steerSupported(harnessId));
  const steerText = $derived(steerLabel(harnessId));
  const offline = $derived(waitingForLink());
  let sending = $state<Record<string, boolean>>({});
  let steerNotes = $state<Record<string, string | null>>({});
  let steered = $state<Record<string, boolean>>({});
  let menuFor = $state<string | null>(null);
  /** Открытое меню «⋯»: его нужно подвести к виду внутри прокручиваемой очереди. */
  let menuHost = $state<HTMLDivElement | null>(null);

  /** Меню живёт в потоке карточки: строка под ним сдвигается, а не прячется за прокруткой.
      После раскрытия подводим его к нижней кромке очереди, оставляя место закреплённой «Свернуть». */
  async function toggleMenu(key: string) {
    menuFor = menuFor === key ? null : key;
    if (!menuFor) return;
    await tick();
    const menu = menuHost;
    const strip = menu?.closest('.strip');
    if (!menu || !(strip instanceof HTMLElement)) return;
    menu.scrollIntoView({ block: 'nearest' });
    const fold = strip.querySelector(':scope > .more[data-fold]');
    const view = strip.getBoundingClientRect();
    const limit = view.bottom - (fold instanceof HTMLElement ? fold.offsetHeight : 0);
    const box = menu.getBoundingClientRect();
    if (box.bottom > limit) strip.scrollTop += box.bottom - limit;
    if (box.top < view.top) strip.scrollTop -= view.top - box.top;
  }

  async function doSendNow(input: InputView) {
    if (sending[input.key] || !input.id) return;
    sending = { ...sending, [input.key]: true };
    try {
      const outcome = await sendNow(input, chat.id);
      if (outcome !== 'requested' && outcome !== 'noop') {
        steerNotes = { ...steerNotes, [input.key]: sendNowCaption(outcome.reason) };
      } else if (outcome === 'requested') {
        steered = { ...steered, [input.key]: true };
        // Прошлая неудача влития больше не предупреждение ни строки, ни свёрнутого счётчика.
        steerNotes = { ...steerNotes, [input.key]: null };
      }
    } finally {
      sending = { ...sending, [input.key]: false };
    }
  }

  let editing = $state<Record<string, boolean>>({});
  let editTexts = $state<Record<string, string>>({});
  let editKept = $state<Record<string, string[]>>({});
  let editRevisions = $state<Record<string, number>>({});
  let editBusy = $state<Record<string, boolean>>({});
  let editErrors = $state<Record<string, string | null>>({});
  let editClosed = $state<Record<string, string | null>>({});

  function startEdit(input: InputView) {
    editTexts = { ...editTexts, [input.key]: input.text };
    editKept = { ...editKept, [input.key]: input.attachments.map((file) => file.attachment_id) };
    editRevisions = { ...editRevisions, [input.key]: input.revision };
    editErrors = { ...editErrors, [input.key]: null };
    editClosed = { ...editClosed, [input.key]: null };
    editing = { ...editing, [input.key]: true };
  }

  // Карточка удержания просит поправить сообщение: оно может прятаться за «Ещё» или за закрытым листом.
  $effect(() => {
    const asked = chat.stripEdit;
    if (!asked) return;
    untrack(() => {
      chat.stripEdit = null;
      const input = items.find((item) => item.id === asked.inputId);
      if (!input || input.state !== 'queued') return;
      // На телефоне запрос открывает лист; в обычном виде раскрывает полосу.
      if (phone) sheetOpen = true;
      else expanded = true;
      startEdit(input);
      void (async () => {
        await tick();
        // Лист телефона сперва должен открыться: скрытое поле фокус не примет.
        if (phone) await tick();
        document.getElementById(`strip-edit-${input.key}`)?.focus();
      })();
    });
  });

  function dropEditAttachment(input: InputView, attachmentId: string) {
    editKept = {
      ...editKept,
      [input.key]: (editKept[input.key] ?? []).filter((id) => id !== attachmentId)
    };
  }

  async function saveQueuedEdit(input: InputView) {
    if (editBusy[input.key] || !input.id) return;
    editBusy = { ...editBusy, [input.key]: true };
    editErrors = { ...editErrors, [input.key]: null };
    try {
      const outcome = await editInput(
        input,
        chat.id,
        editTexts[input.key] ?? input.text,
        editKept[input.key] ?? input.attachments.map((file) => file.attachment_id),
        editRevisions[input.key] ?? input.revision,
      );
      if (outcome === 'saved' || outcome === 'noop') {
        editing = { ...editing, [input.key]: false };
      } else {
        editErrors = { ...editErrors, [input.key]: editInputCaption(outcome.reason) };
        if (outcome.reason === 'revision_conflict') {
          // Показываем текст другой сессии и продолжаем с её ревизией.
          editTexts = { ...editTexts, [input.key]: input.text };
          editKept = {
            ...editKept,
            [input.key]: input.attachments.map((file) => file.attachment_id)
          };
          editRevisions = { ...editRevisions, [input.key]: input.revision };
        }
        if (outcome.reason === 'input_not_queued') {
          editClosed = { ...editClosed, [input.key]: editErrors[input.key] ?? null };
          editing = { ...editing, [input.key]: false };
        }
      }
    } finally {
      editBusy = { ...editBusy, [input.key]: false };
    }
  }

  // Отказы отмены, потерянная передача и неудавшееся влитие видны и при закрытом листе:
  // наружу уходит одной строкой только счётчик по категориям, ушедшая строка предупреждение снимает.
  const localProblem = $derived(
    localPendingProblem(items, [...scheduled, ...failed], { cancelNotes, lost, steerNotes, steered, notes })
  );
  $effect(() => {
    queueProblem = localProblem;
  });
</script>

{#snippet queueItems()}
  {#each shownItems as input (input.key)}
    {@const op = getRuntime().journal.ops.get(input.key)}
    <!-- Сообщение встаёт в очередь и уходит из неё складкой, а слово доставки сменяется подписью. -->
    <div class="item" data-state={input.state} transition:gapFold>
      <span class="pill">
        <span class="body">
          <span class="label accent" use:swapOn={{ text: input.state === 'saving' && offline ? 'Ждёт связи' : deliveryLabel(input.state), key: `${input.state}:${offline}` }}></span>
          <span class="text" title={input.text}>{input.text}</span>
        </span>
        {#if input.state === 'queued' && input.id && turnLive && canSteer}
          <button
            type="button"
            class="steer"
            aria-label="{sending[input.key] ? 'Вливается' : steerText}: {short(input.text)}"
            aria-busy={sending[input.key] ? 'true' : undefined}
            onclick={() => { if (!sending[input.key]) void doSendNow(input); }}
          >{sending[input.key] ? 'Вливается…' : steerText}</button>
        {/if}
        {#if input.state === 'queued' || input.state === 'on_machine'}
          <span class="row-actions">
            <span class="inline-actions">
              {#if input.state === 'queued' && input.id && !editing[input.key]}
                <IconButton icon="edit" label="Изменить: {short(input.text)}" onclick={() => startEdit(input)} />
              {/if}
              {#if input.state === 'queued' || input.state === 'on_machine'}
                {#if input.id && intents.busy(`cancel:${input.id}`)}
                  <IconButton icon="close" label="Отменяется…" inert={true} />
                {:else}
                  <IconButton icon="close" label="Отменить: {short(input.text)}" onclick={() => cancel(input.key)} />
                {/if}
              {/if}
            </span>
            <button
              type="button"
              class="overflow"
              data-row-menu-button
              aria-label="Действия с сообщением: {short(input.text)}"
              aria-expanded={menuFor === input.key}
              onclick={() => void toggleMenu(input.key)}
            ><Icon name="more" /></button>
          </span>
        {/if}
      </span>
      {#if menuFor === input.key}
        <div
          class="row-menu"
          role="menu"
          aria-label="Действия с сообщением: {short(input.text)}"
          bind:this={menuHost}
          use:dismissable={{ onclose: () => { menuFor = null; }, keep: (target) => target.closest('[data-row-menu-button]') !== null }}
        >
          {#if input.state === 'queued' && input.id && !editing[input.key]}
            <button type="button" role="menuitem" onclick={() => { menuFor = null; startEdit(input); }}>Изменить</button>
          {/if}
          {#if input.state === 'queued' || input.state === 'on_machine'}
            <button
              type="button"
              role="menuitem"
              onclick={() => { if (input.id && intents.busy(`cancel:${input.id}`)) return; menuFor = null; cancel(input.key); }}
            >{input.id && intents.busy(`cancel:${input.id}`) ? 'Отменяется…' : 'Отменить'}</button>
          {/if}
        </div>
      {/if}
      {#if cancelNotes[input.key]}<p class="note" role="alert">{cancelNotes[input.key]}</p>{/if}
      {#if input.cancelRequested}<p class="note">{CANCEL_REQUESTED_LABEL}</p>{/if}
      {#if input.revision > 1}<p class="note">Изменено</p>{/if}
      {#if input.state === 'saving' && offline}<p class="note">отправлю, когда связь вернётся</p>{/if}
      {#if editClosed[input.key] && !editing[input.key] && input.state === 'queued'}<p class="note">{editClosed[input.key]}</p>{/if}
      {#if editing[input.key]}
        <div data-unsaved-edit><Textarea label="Текст сообщения" id="strip-edit-{input.key}" bind:value={editTexts[input.key]} /></div>
        {#if (editKept[input.key] ?? []).length > 0}
          <ul class="files">
            {#each input.attachments.filter((file) => (editKept[input.key] ?? []).includes(file.attachment_id)) as file (file.attachment_id)}
              <li class="edit-file">
                <AttachmentTile {file} />
                <IconButton icon="close" label="Убрать вложение {file.name}" onclick={() => dropEditAttachment(input, file.attachment_id)} />
              </li>
            {/each}
          </ul>
        {/if}
        {#if editErrors[input.key]}<p class="note">{editErrors[input.key]}</p>{/if}
        <span class="actions">
          {#if editBusy[input.key]}
            <Button variant="primary" disabled={true} reason="Сохраняется…">Сохранить</Button>
          {:else}
            <Button variant="primary" onclick={() => void saveQueuedEdit(input)}>Сохранить</Button>
          {/if}
          <Button onclick={() => { editing = { ...editing, [input.key]: false }; }}>Отмена</Button>
        </span>
      {/if}
      {#if steerNotes[input.key]}<p class="note">{steerNotes[input.key]}</p>{/if}
      {#if input.state === 'queued' && input.steer === 'returned'}<p class="note">{STEER_RETURNED_LABEL}</p>
      {:else if input.state === 'queued' && (steered[input.key] || input.steer === 'pending')}<p class="note">Вливается в идущий ход</p>{/if}
      {#if lost[input.key]}
        <p class="note">Передача уже началась, обычная отмена невозможна</p>
        <span class="actions">
          {#if intents.busy(`interrupt:${chat.id}`)}
            <Button disabled={true} reason="Прерываю…">Прервать исполнение</Button>
          {:else}
            <Button onclick={() => void interruptRun()}>Прервать исполнение</Button>
          {/if}
        </span>
        {#if interruptError}<p class="note" role="alert">{interruptError}</p>{/if}
      {/if}
      {#if unconfirmed(op)}
        <p class="note">Отправка не подтверждена, повторяю</p>
        <span class="actions"><Button onclick={() => retryUnknown(input.key)}>Повторить сейчас</Button></span>
      {/if}
    </div>
  {/each}
  {#each shownScheduled as item (item.id)}
    <div class="item" transition:gapFold>
      <span class="pill">
        <span class="body">
          <span class="label">{atOf(item)}</span>
          <span class="text" title={textOf(item)}>{textOf(item)}</span>
        </span>
        {#if notes[item.id] !== 'Уже отправлено'}
          <span class="row-actions">
            <span class="inline-actions">
              <IconButton icon="edit" label="Изменить: {short(textOf(item))}" onclick={() => openEdit(item.id, textOf(item), item.run_at)} />
              {#if intents.busy(`scheduled-cancel:${item.id}`)}
                <IconButton icon="close" label="Отменяется…" inert={true} />
              {:else}
                <IconButton icon="close" label="Отменить: {short(textOf(item))}" onclick={() => cancelScheduled(item.id)} />
              {/if}
            </span>
            <button
              type="button"
              class="overflow"
              data-row-menu-button
              aria-label="Действия с сообщением: {short(textOf(item))}"
              aria-expanded={menuFor === item.id}
              onclick={() => void toggleMenu(item.id)}
            ><Icon name="more" /></button>
          </span>
        {/if}
      </span>
      {#if menuFor === item.id}
        <div
          class="row-menu"
          role="menu"
          aria-label="Действия с сообщением: {short(textOf(item))}"
          bind:this={menuHost}
          use:dismissable={{ onclose: () => { menuFor = null; }, keep: (target) => target.closest('[data-row-menu-button]') !== null }}
        >
          <button type="button" role="menuitem" onclick={() => { menuFor = null; openEdit(item.id, textOf(item), item.run_at); }}>Изменить</button>
          <button
            type="button"
            role="menuitem"
            onclick={() => { if (intents.busy(`scheduled-cancel:${item.id}`)) return; menuFor = null; cancelScheduled(item.id); }}
          >{intents.busy(`scheduled-cancel:${item.id}`) ? 'Отменяется…' : 'Отменить'}</button>
        </div>
      {/if}
      {#if notes[item.id]}<p class="note">{notes[item.id]}</p>{/if}
    </div>
  {/each}
  {#each shownFailed as item (item.id)}
    <div class="item">
      <span class="pill failed">
        <span class="body">
          <span class="label danger">Не отправлено</span>
          <span class="text" title={textOf(item)}>{textOf(item)}</span>
        </span>
      </span>
      <span class="actions"><Button onclick={() => takeBackFailed(item)}>Вернуть в черновик</Button></span>
    </div>
  {/each}
  {#if !phone && hidden > 0}
    <button type="button" class="more" onclick={() => { expanded = true; }}>Ещё {hidden} в очереди</button>
  {:else if !phone && expanded && total > COLLAPSE_ABOVE}
    <button type="button" class="more" data-fold onclick={() => { expanded = false; }}>Свернуть</button>
  {/if}
{/snippet}

{#if phone}
  <!-- Тело листа само прокручивается и ограничено по высоте; второй свёртки внутри не нужно.
       Последняя строка могла уйти, пока лист открыт: пустота объясняется, а не оставляет голую рамку. -->
  <Sheet open={sheetOpen} title="Очередь сообщений" subtitle={pendingCountLabel(total)} routeKey="pending-queue" onclose={() => { sheetOpen = false; }}>
    {#if total > 0}
      <div class="strip sheet-strip">{@render queueItems()}</div>
    {:else}
      <p class="empty">Очередь пуста</p>
    {/if}
  </Sheet>
{:else}
  <div class="strip">{@render queueItems()}</div>
{/if}

{#if editId !== null}
  <!-- Своя запись истории только на телефоне поверх листа очереди: «Назад» закрывает сначала эту форму,
       потом лист, одним шагом каждый; на обычном виде поведение листа не меняется. -->
  <Sheet open title="Изменить отправку" routeKey={phone ? 'pending-scheduled-edit' : undefined} onclose={() => (editId = null)}>
    <div class="edit">
      <Field label="Текст">
        {#snippet children({ id })}<textarea {id} bind:value={editText} aria-label="Текст отложенного сообщения"></textarea>{/snippet}
      </Field>
      <Field label="Время">
        {#snippet children({ id })}<input {id} type="datetime-local" bind:value={editAt} aria-label="Время отложенного сообщения" />{/snippet}
      </Field>
      {#if editError}<p class="note" role="alert">{editError}</p>{/if}
      {#if savingScheduled}
        <Button variant="primary" full disabled={true} reason="Сохраняется…">Сохранить</Button>
      {:else}
        <Button variant="primary" full onclick={saveEdit}>Сохранить</Button>
      {/if}
    </div>
  </Sheet>
{/if}

<style>
  /* Раскрытая очередь выше своего предела прокручивается сама, а не выдавливает поле ввода. */
  .strip { display: flex; flex-direction: column; gap: var(--s2); flex: 0 1 auto; min-height: 0; max-height: var(--stack-max); overflow-x: hidden; overflow-y: auto; overscroll-behavior: contain; padding: var(--s3) var(--gutter); }
  /* В листе прокручивается тело листа: своя прокрутка полосы поверх него не нужна. */
  .strip.sheet-strip { max-height: none; overflow: visible; padding: var(--s0); }
  .empty { margin: var(--s0); padding: var(--s6); color: var(--muted); font-size: var(--fs-sm); text-align: center; }
  /* «Свернуть» закреплена полосой у нижней кромки прокручиваемой очереди: раскрытый список не прячет её. */
  .strip > .more[data-fold] {
    position: sticky;
    bottom: 0;
    z-index: 1;
    align-self: stretch;
    margin-inline: calc(-1 * var(--gutter));
    padding-inline: calc(var(--gutter) + var(--s6));
    border-radius: 0;
    background: var(--bg);
    text-align: center;
  }
  /* Строка под полосой гаснет, а не обрезается половиной строки. */
  .strip > .more[data-fold]::before {
    content: '';
    position: absolute;
    inset: auto 0 100%;
    height: var(--s8);
    background: linear-gradient(to bottom, var(--transparent), var(--bg));
    pointer-events: none;
  }
  .item { position: relative; display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  /* Карточка очереди бывает в две строки: радиус пилюли на такой высоте съедает углы, и текст первой строки
     выходит за фон. Радиус карточки на одной строке даёт те же двадцать два пикселя, что и пилюля. */
  .pill { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); row-gap: var(--s1); min-width: 0; min-height: var(--target); padding: var(--s0) var(--s1) var(--s0) var(--s6); border-radius: var(--radius-card); background: var(--surface); font-size: var(--fs-sm); }
  .failed { background: var(--danger-soft); }
  .label { flex: none; color: var(--secondary); }
  .label.accent { color: var(--accent-link); }
  :global([data-stale]) .label.accent { color: var(--muted); }
  .label.danger { color: var(--danger); }
  /* Стол читает подпись и текст как две колонки строки; телефон собирает их в один поток. */
  .body { display: contents; }
  .text { flex: 1 1 12ch; min-width: 0; display: -webkit-box; overflow: hidden; color: var(--text); text-overflow: clip; white-space: normal; overflow-wrap: anywhere; -webkit-box-orient: vertical; -webkit-line-clamp: 2; line-clamp: 2; }
  .pill :global(button) { color: var(--secondary); }
  /* Вливание — текстовое действие: значок «play» читался как «запустить». */
  .steer { flex: none; min-height: var(--target); padding-inline: var(--s4); border: var(--s0); border-radius: var(--radius-pill); background: var(--raised); color: var(--accent-link); font-size: var(--fs-sm); font-weight: var(--weight-medium); white-space: nowrap; }
  .row-actions { flex: none; display: inline-flex; align-items: center; }
  .inline-actions { display: inline-flex; align-items: center; }
  .overflow { display: none; min-width: var(--target); min-height: var(--target); align-items: center; justify-content: center; border: var(--s0); border-radius: var(--radius-round); background: var(--transparent); color: var(--secondary); }
  /* На телефоне текст занимает всю строку, подпись стоит его началом, а действия — второй строкой. */
  @media (pointer: coarse) {
    .pill {
      display: grid;
      grid-template-columns: minmax(0, 1fr) auto;
      grid-template-areas:
        'body body'
        'steer actions';
      column-gap: var(--s4);
      row-gap: var(--s0);
      /* Правый отступ равен левому: на телефоне действия ушли во вторую строку, и текст с «⋯»
         держатся от правого края так же, как подпись от левого, а не полосой под значок. */
      padding-inline: var(--s6);
      /* Действия держат цель касания и стоят по центру её высоты: половина остатка цели над строкой текста
         задаёт верхний зазор, а нижний и средний даёт сама цель, поэтому отступов снизу и между строками нет.
         Иначе карточка в две строки перерастает свою высоту: две строки, цель и зазоры сверх них. */
      padding-block: calc((var(--target) - var(--fs-sm) * var(--lh-body)) / 2) var(--s0);
    }
    /* Карточка без строки действий — один текст: нижний зазор повторяет верхний, иначе строка ложится на нижнее скругление. */
    .pill:not(:has(.steer, .row-actions)) {
      padding-block-end: calc((var(--target) - var(--fs-sm) * var(--lh-body)) / 2);
    }
    /* Карточка без «Влить» — отложенная: «⋯» стоит в первой строке справа от текста, а не отдельной
       строкой ниже, иначе под текстом остаётся пустая полоса во всю ширину карточки. */
    .pill:not(:has(.steer)):has(.row-actions) {
      grid-template-areas: 'body actions';
      /* Текст и цель касания делят строку цели, и зазоры сверху и снизу равны половине остатка цели:
         «⋯» выше строки и уходит полями в эти зазоры, а не задаёт высоту строки. */
      align-items: start;
      padding-block: calc((var(--target) - var(--fs-sm) * var(--lh-body)) / 2);
    }
    /* Значок «⋯» стоит по центру цели касания и висит на первой строке текста: отрицательные поля
       отдают цели зазоры карточки, поэтому при одной строке она занимает всю высоту, а при двух
       остаётся в первой и не сдвигает значок вниз. */
    .pill:not(:has(.steer)):has(.row-actions) .row-actions {
      position: relative;
      margin-block: calc(-1 * (var(--target) - var(--fs-sm) * var(--lh-body)) / 2);
    }
    .body {
      grid-area: body;
      display: -webkit-box;
      min-width: 0;
      overflow: hidden;
      overflow-wrap: anywhere;
      -webkit-box-orient: vertical;
      -webkit-line-clamp: 2;
      line-clamp: 2;
    }
    .label { display: inline; color: var(--muted); font-size: var(--fs-xs); }
    .label.accent { color: var(--muted); }
    .label.danger { color: var(--danger); }
    .label::after { content: ' · '; color: var(--secondary); }
    .text { display: inline; flex: none; overflow: visible; }
    .steer { grid-area: steer; justify-self: start; padding-inline: var(--s0); background: var(--transparent); }
    /* «Влить» стоит по центру своей цели касания, а цель выше чернил строки: строка действий заходит
       на запас под выносные буквы последней строки текста, иначе средний зазор выходит на этот запас больше нижнего. */
    .steer,
    .row-actions { margin-block-start: calc(-1 * var(--s1)); }
    .row-actions { grid-area: actions; justify-self: end; }
    .inline-actions { display: none; }
    .overflow { display: inline-flex; }
  }
  /* Меню «⋯» стоит в потоке карточки, а не поверх прокручиваемой очереди: обрезать его нечему.
     Прижато к правому краю, как раньше, и сохраняет вид всплывающей карточки. */
  .row-menu { align-self: flex-end; margin-inline-end: var(--s6); display: flex; flex-direction: column; min-width: var(--preview-height); padding: var(--s3); border-radius: var(--radius-card); background: var(--popover); box-shadow: var(--shadow); }
  .row-menu button { min-height: var(--target); padding-inline: var(--s5); border: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--text); font-size: var(--fs-meta); text-align: start; }
  .row-menu button:hover { background: var(--hover); }
  .note { margin: 0; padding-inline: var(--s6); color: var(--muted); font-size: var(--fs-sm); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s2); padding-inline: var(--s2); }
  .files { display: flex; flex-wrap: wrap; gap: var(--s2); margin: 0; padding: 0; list-style: none; }
  .edit-file { display: flex; align-items: center; gap: var(--s2); }
  .more { align-self: flex-start; min-height: var(--target); padding-inline: var(--s6); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-sm); }
  .edit { display: flex; flex-direction: column; gap: var(--s6); }
</style>
