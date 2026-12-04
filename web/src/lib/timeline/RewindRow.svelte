<script lang="ts">
  // Строка отката в ленте: к какому сообщению откатили, можно ли вернуть и что получил агент.
  import { getRewind, undoRewind } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { getRuntime } from '#lib/app/runtime.js';
  import { returnToComposer } from '#lib/composer/returned.js';
  import { intents } from '#lib/ops/intent.js';
  import { foreignNote, historyTitle, markerTitle, returnedOf, stateLine } from '#lib/screens/chat/rewind.js';
  import type { ChatStore } from '#lib/stores/chat.svelte.js';
  import { canUndoRewind, type RewindDetail, type RewindModel } from '#lib/stores/rewinds.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import Disclosure from '#lib/ui/Disclosure.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import ScrollText from '#lib/ui/ScrollText.svelte';
  import { untrack } from 'svelte';

  let {
    rewind,
    chat,
    readonly = false,
    open = false,
    onToggle
  }: {
    rewind: RewindModel;
    chat: ChatStore;
    /** Строка внутри свёрнутого более новым откатом: действий нет. */
    readonly?: boolean;
    /** Раскрыта ли история: лента держит это по строке, чтобы виртуализация не теряла. */
    open?: boolean;
    onToggle?: () => void;
  } = $props();

  let detail = $state<RewindDetail | null>(null);
  let error = $state('');
  let undoing = $state(false);
  let shown = $state(untrack(() => open));

  const message = $derived([...chat.inputs.values()].find((input) => input.id === rewind.inputId));
  const title = $derived(markerTitle(message ? message.text : (detail?.restore_text ?? null)));
  const foreign = $derived(foreignNote(rewind.restoreAttachments));

  async function fetchDetail(): Promise<RewindDetail> {
    const response = await getRewind(chat.id, rewind.id);
    detail = response.data as RewindDetail;
    return detail;
  }

  // Заголовку нужен текст сообщения, а истории — выдержка: их берут у отката, только когда они видны.
  // После засева выдержка меняется на ту, что агент принял, поэтому читается заново.
  $effect(() => {
    void rewind.excerptBytes;
    void rewind.state;
    if (message && !shown) return;
    untrack(() => {
      void fetchDetail().catch((err: unknown) => {
        if (shown) error = errorText(err, 'Не удалось получить историю');
      });
    });
  });

  $effect(() => {
    if (shown !== untrack(() => open)) onToggle?.();
  });

  async function undo(): Promise<void> {
    if (undoing) return;
    undoing = true;
    error = '';
    try {
      // Состояние меняет событие хаба: строка не опережает его.
      await intents.run(`rewind-undo:${chat.id}:${rewind.id}`, (key) => undoRewind(chat.id, rewind.id, key));
    } catch (err) {
      error = errorText(err, 'Не удалось вернуть');
    } finally {
      undoing = false;
    }
  }

  async function insert(): Promise<void> {
    error = '';
    try {
      const found = await fetchDetail();
      await returnToComposer(chat.id, returnedOf(found.restore_text, found.restore_attachments), getRuntime().drafts);
    } catch (err) {
      error = errorText(err, 'Не удалось вставить текст');
    }
  }
</script>

<section class="rewind" aria-label={title}>
  <p class="title"><Icon name="undo" /><span>{title}</span></p>
  <p class="hint">{stateLine(rewind.state)}</p>
  {#if foreign}<p class="hint">{foreign}</p>{/if}
  {#if !readonly}
    <div class="actions">
      {#if canUndoRewind(rewind)}
        {#if undoing}
          <Button disabled reason="Возвращаю…">Вернуть</Button>
        {:else}
          <Button onclick={() => void undo()}>Вернуть</Button>
        {/if}
      {/if}
      <Button variant="text" onclick={() => void insert()}>Вставить текст сообщения</Button>
    </div>
  {/if}
  <Disclosure flat title={historyTitle(rewind)} bind:open={shown}>
    {#if detail}
      <ScrollText label="История, отправленная агенту" text={detail.excerpt || 'До этого сообщения истории не было'} />
    {:else if !error}
      <p class="hint" role="status">Загружаю…</p>
    {/if}
  </Disclosure>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</section>

<style>
  .rewind { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s5) var(--s6); border: var(--hairline) solid var(--line); border-radius: var(--radius-card); font-size: var(--fs-sm); min-width: 0; }
  p { margin: 0; overflow-wrap: anywhere; }
  .title { display: flex; align-items: flex-start; gap: var(--s3); }
  .title span { min-width: 0; }
  .title :global(svg) { flex: none; width: var(--icon-small); height: var(--icon-small); }
  .hint { color: var(--muted); }
  .error { color: var(--danger); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s2); }
</style>
