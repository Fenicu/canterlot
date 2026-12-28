<script lang="ts">
  import { ApiError, http } from '#lib/api/http.js';
  import Button from '#lib/ui/Button.svelte';
  import { autoResult, autoRefusal, autoScope } from './nativeAutoText.js';
  import type { AutoBody, AutoPreview } from './nativeAuto.js';

  let { body, harnesses, disabled }: { body: AutoBody; harnesses: string[]; disabled: boolean } = $props();
  let busy = $state(false);
  let result = $state('');
  let error = $state('');

  async function preview() {
    if (busy || disabled) return;
    busy = true;
    result = error = '';
    try {
      const answer = await http<AutoPreview>('POST', '/api/v1/conversations/go-native-auto/preview', body);
      result = autoResult(answer.data);
    } catch (e) {
      error = (e instanceof ApiError && autoRefusal(e.details?.detail)) || 'Не удалось проверить выбор профиля Go.';
    } finally {
      busy = false;
    }
  }
</script>

<div class="preview">
  <p>{autoScope(harnesses)} Модель {body.model}.</p>
  <p>Хаб выберет подписку при создании чата. После создания она не меняется.</p>
  {#if !disabled}
    <Button variant="text" {busy} onclick={preview}>Проверить выбор</Button>
  {/if}
  {#if result}<p role="status">Сейчас подходит {result}. Проверка не резервирует место.</p>{/if}
  {#if error}<p role="alert">{error}</p>{/if}
</div>

<style>
  .preview { display: grid; min-width: 0; gap: var(--s2); overflow-wrap: anywhere; }
  p { margin: 0; font-size: var(--fs-sm); }
</style>
