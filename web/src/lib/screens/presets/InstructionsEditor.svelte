<script lang="ts">
  import { untrack } from 'svelte';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import CodeLines from '#lib/timeline/cards/CodeLines.svelte';
  import { lineDiff } from '#lib/timeline/cards/diff.js';
  import Button from '#lib/ui/Button.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';

  export interface InstructionFile {
    content: string;
    digest: string;
    present: boolean;
    truncated: boolean;
  }

  let {
    title,
    path,
    initial,
    reload,
    save,
    onclose,
    ondone
  }: {
    title: string;
    path: string;
    initial: InstructionFile;
    reload: () => Promise<InstructionFile>;
    save: (content: string, baseDigest: string) => Promise<void>;
    onclose: () => void;
    ondone: () => void;
  } = $props();

  let text = $state(untrack(() => initial.content));
  let server = $state(untrack(() => initial.content));
  let baseDigest = $state(untrack(() => initial.digest));
  let exists = $state(untrack(() => initial.present));
  let truncated = $state(untrack(() => initial.truncated));
  let phase = $state<'edit' | 'diff'>('edit');
  let saving = $state(false);
  let error = $state<string | null>(null);
  let conflict = $state(false);

  const diff = $derived(phase === 'diff' ? lineDiff(server, text) : []);
  const changed = $derived(text !== server);

  async function write(): Promise<void> {
    if (saving) return;
    saving = true;
    error = null;
    try {
      await save(text, baseDigest);
      ondone();
    } catch (err) {
      if (err instanceof ApiError && err.code === 'changed_on_disk') {
        conflict = true;
        phase = 'edit';
      } else {
        error = errorText(err, 'Не удалось записать файл');
        phase = 'edit';
      }
    } finally {
      saving = false;
    }
  }

  async function reread(): Promise<void> {
    error = null;
    try {
      const next = await reload();
      server = next.content;
      baseDigest = next.digest;
      exists = next.present;
      truncated = next.truncated;
      conflict = false;
      phase = 'edit';
    } catch (err) {
      error = errorText(err, 'Не удалось перечитать файл');
    }
  }
</script>

<Sheet open title={title} subtitle={path} {onclose}>
  {#if truncated}
    <p role="alert">Файл слишком большой, чтобы править его отсюда. Откройте его на машине.</p>
    <Button onclick={onclose}>Закрыть</Button>
  {:else if phase === 'diff'}
    <p class="note">Было → станет</p>
    <div class="diff"><CodeLines lines={diff} lang={null} signs label="Изменения файла" /></div>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    <div class="actions">
      {#if saving}
        <Button variant="primary" disabled reason="Записываю…">Записываю…</Button>
      {:else}
        <Button variant="primary" onclick={() => void write()}>Записать</Button>
      {/if}
      <Button onclick={() => (phase = 'edit')}>Назад</Button>
    </div>
  {:else}
    {#if conflict}
      <div class="conflict" role="alert">
        <p>Файл изменился на машине. Ваш текст сохранён здесь и не потерян.</p>
        <Button onclick={() => void reread()}>Перечитать</Button>
      </div>
    {/if}
    <textarea class="mono" bind:value={text} aria-label={title} spellcheck="false"></textarea>
    <p class="note">Новые сессии прочитают изменения при запуске; идущая сессия может их не заметить до перезапуска.</p>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    <div class="actions">
      {#if !changed || saving}
        <Button variant="primary" disabled reason={saving ? 'Записываю…' : 'Нет изменений'}>
          {exists ? 'Сохранить' : 'Создать'}
        </Button>
      {:else}
        <Button variant="primary" onclick={() => (phase = 'diff')}>
          {exists ? 'Сохранить' : 'Создать'}
        </Button>
      {/if}
      <Button onclick={onclose}>Закрыть</Button>
    </div>
  {/if}
</Sheet>

<style>
  textarea {
    width: 100%;
    min-height: 52vh;
    padding: var(--s4);
    border: 0;
    border-radius: var(--radius);
    background: var(--field-bg, var(--code));
    color: var(--text);
    font-family: var(--font-mono);
    font-size: var(--fs-sm);
    line-height: var(--lh-code);
    resize: vertical;
  }
  textarea:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  .note {
    margin: 0;
    color: var(--muted);
    font-size: var(--fs-meta);
  }
  .error {
    margin: 0;
    color: var(--danger);
    font-size: var(--fs-meta);
  }
  .conflict {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: var(--s3);
    padding: var(--s4);
    border-radius: var(--radius-card);
    background: var(--selected);
  }
  .conflict p {
    margin: 0;
    font-size: var(--fs-meta);
    color: var(--secondary);
  }
  .diff {
    max-height: 55vh;
    overflow: auto;
    border-radius: var(--radius-card);
    background: var(--code);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--s3);
  }
</style>
