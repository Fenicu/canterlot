<script lang="ts">
  // «Откатить сюда»: что скроется и что останется, затем сам откат.
  import { createRewind, rewindPreview } from '#lib/api/client.js';
  import { errorReason, errorText, REASON_TEXT } from '#lib/api/errors.js';
  import type { components } from '#lib/api/generated/openapi.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { fillComposerIfEmpty } from '#lib/composer/returned.js';
  import { intents } from '#lib/ops/intent.js';
  import AttachmentTile from '#lib/timeline/AttachmentTile.svelte';
  import Button from '#lib/ui/Button.svelte';
  import ScrollText from '#lib/ui/ScrollText.svelte';
  import PreviewSheet from './PreviewSheet.svelte';
  import { commitLine, foreignNote, gitLine, hiddenLine, returnedOf, REWIND_LABEL } from './rewind.js';

  type Preview = components['schemas']['RewindPreview'];

  let { conversationId, inputId, onclose }: { conversationId: string; inputId: string; onclose: () => void } = $props();

  let sheet = $state<{ reload: () => Promise<void> } | null>(null);
  let runtime: Runtime | null = null;
  let preview = $state<Preview | null>(null);
  let error = $state('');
  let busy = $state(false);

  const own = $derived(preview?.restore_attachments.filter((file) => file.owned) ?? []);
  const foreign = $derived(foreignNote(preview?.restore_attachments ?? []));
  const git = $derived(preview ? gitLine(preview.git) : '');

  async function load(): Promise<void> {
    const [value, response] = await Promise.all([browserRuntime(), rewindPreview(conversationId, inputId)]);
    runtime = value;
    preview = response.data as Preview;
  }

  async function rewind(): Promise<void> {
    if (!preview || !runtime || busy) return;
    busy = true;
    error = '';
    const head = preview.head_seq;
    try {
      // Повтор после обрыва идёт тем же ключом: хаб отдаст тот же откат.
      const { data } = await intents.run(`rewind:${conversationId}:${inputId}:${head}`, (key) =>
        createRewind(conversationId, { input_id: inputId, expected_head_seq: head }, key)
      );
      onclose();
      // Занятое поле не трогается: тот же текст предлагает строка отката в ленте.
      await fillComposerIfEmpty(conversationId, returnedOf(data.restore_text, data.restore_attachments), runtime.drafts);
    } catch (err) {
      if (errorReason(err) === 'rewind_stale') {
        await sheet?.reload();
        error = 'Лента изменилась: проверьте сведения и нажмите «Откатить» ещё раз';
      } else {
        error = errorText(err, 'Не удалось откатить');
      }
    } finally {
      busy = false;
    }
  }
</script>

<PreviewSheet
  bind:this={sheet}
  title={REWIND_LABEL}
  loadingText="Смотрю, что изменится…"
  failText="Не удалось получить сведения об откате"
  ready={preview !== null}
  {load}
  {onclose}
>
  {#if preview && !preview.available}
    <p role="status">{preview.unavailable_reason ? REASON_TEXT[preview.unavailable_reason] : 'Сейчас откатить нельзя'}</p>
    <Button full onclick={() => void sheet?.reload()}>Проверить ещё раз</Button>
  {:else if preview}
    <div class="facts">
      <p>{hiddenLine(preview.hidden_items)}</p>
      {#if git}<p>{git}</p>{/if}
      {#if preview.git.commits.length > 0}
        <ul class="commits">
          {#each preview.git.commits as commit (commit.sha)}
            <li>{commitLine(commit)}</li>
          {/each}
        </ul>
      {/if}
    </div>
    <div class="facts">
      <p class="hint">Изменения в файлах и коммиты после этого сообщения останутся</p>
      <p class="hint">Запущенные сессии, задания и пуши тоже не отменяются</p>
      <p class="hint">Агент продолжит разговор по истории до этого сообщения, переданной текстом</p>
      {#if preview.snapped}
        <p class="hint">Сообщение влили в идущий ход: разговор откатится к сообщению, которое этот ход открыло</p>
      {/if}
    </div>
    {#if preview.restore_text || preview.restore_attachments.length > 0}
      <div class="facts">
        <p>Вернётся в поле ввода, если оно пустое</p>
        {#if preview.restore_text}<ScrollText label="Текст, который вернётся в поле ввода" text={preview.restore_text} />{/if}
        {#if own.length > 0}
          <ul class="files">
            {#each own as file (file.attachment_id)}
              <li><AttachmentTile {file} /></li>
            {/each}
          </ul>
        {/if}
        {#if foreign}<p class="hint">{foreign}</p>{/if}
      </div>
    {/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    {#if busy}
      <Button variant="primary" full disabled reason="Откатываю…">Откатить</Button>
    {:else}
      <Button variant="primary" full onclick={() => void rewind()}>Откатить</Button>
    {/if}
  {/if}
</PreviewSheet>

<style>
  p { margin: 0; overflow-wrap: anywhere; }
  .facts { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .hint { color: var(--muted); font-size: var(--fs-sm); }
  .error { color: var(--danger); }
  .commits { display: flex; flex-direction: column; gap: var(--s1); margin: 0; padding: 0; list-style: none; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .files { display: flex; flex-direction: column; gap: var(--s2); margin: 0; padding: 0; list-style: none; }
  .files li { display: flex; min-width: 0; }
</style>
