<script lang="ts">
  // Лист действия над сообщением: заголовок, загрузка предпросмотра, её ошибка и повтор.
  import { onMount, type Snippet } from 'svelte';
  import { errorText } from '#lib/api/errors.js';
  import Button from '#lib/ui/Button.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';

  let {
    title,
    loadingText,
    failText,
    ready,
    load,
    onclose,
    children
  }: {
    title: string;
    loadingText: string;
    failText: string;
    /** Предпросмотр получен: до этого лист показывает ожидание. */
    ready: boolean;
    load: () => Promise<void>;
    onclose: () => void;
    children: Snippet;
  } = $props();

  let loadError = $state('');
  let mounted = true;

  /** Перечитать предпросмотр: по «Повторить» и когда хаб отказал по устаревшим сведениям. */
  export async function reload(): Promise<void> {
    loadError = '';
    try {
      await load();
    } catch (err) {
      if (mounted) loadError = errorText(err, failText);
    }
  }

  onMount(() => {
    void reload();
    return () => {
      mounted = false;
    };
  });
</script>

<Sheet open {title} onclose={() => onclose()}>
  <div class="fields">
    {#if loadError}
      <p class="error" role="alert">{loadError}</p>
      <Button full onclick={() => void reload()}>Повторить</Button>
    {:else if !ready}
      <p class="hint" role="status">{loadingText}</p>
    {:else}
      {@render children()}
    {/if}
  </div>
</Sheet>

<style>
  .fields { display: flex; flex-direction: column; gap: var(--s6); }
  p { margin: 0; overflow-wrap: anywhere; }
  .hint { color: var(--muted); font-size: var(--fs-sm); }
  .error { color: var(--danger); }
</style>
