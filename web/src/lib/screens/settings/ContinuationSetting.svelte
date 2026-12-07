<script lang="ts">
  import { onMount } from 'svelte';
  import { getContinuationSettings, putContinuationSettings } from '#lib/api/client.js';
  import { ApiError } from '#lib/api/http.js';
  import Segmented from '#lib/ui/Segmented.svelte';

  // Настройка живёт на хабе: после выключения или смены ожидающие продолжения уже не уходят.
  let enabled = $state<boolean | null>(null);
  let error = $state('');
  let busy = $state(false);

  async function load() {
    error = '';
    try { enabled = (await getContinuationSettings()).data.enabled; }
    catch { error = 'Не удалось загрузить настройку продолжения. Повторите при восстановлении связи'; }
  }
  onMount(() => { void load(); });

  async function save(next: boolean) {
    if (busy || next === enabled) return;
    const previous = enabled;
    enabled = next; busy = true; error = '';
    try { enabled = (await putContinuationSettings({ enabled: next }, crypto.randomUUID())).data.enabled; }
    catch (err) {
      enabled = previous;
      error = err instanceof ApiError ? err.message : 'Не удалось сохранить настройку. Повторите при восстановлении связи';
    } finally { busy = false; }
  }
</script>

<section data-continuation-settings>
  <h2>Продолжать после временной ошибки API</h2>
  {#if error}<p class="error" role="alert">{error}</p>{#if enabled === null}<button type="button" onclick={load}>Повторить</button>{/if}{/if}
  {#if enabled !== null}
    <Segmented name="continuation" label="Продолжать после временной ошибки API" options={[{ value: 'on', label: 'Включено' }, { value: 'off', label: 'Выключено' }]} bind:value={() => (enabled ? 'on' : 'off'), (value) => void save(value === 'on')} />
    <p class="note">Если ход сессии оборвался перегрузкой или ошибкой сервера модели, хаб сам попросит её продолжить: через 1, 3 и 10 минут, не больше трёх раз подряд. Любое сообщение, прерывание или остановка отменяют ожидание</p>
  {:else if !error}
    <p>Загружаю настройку…</p>
  {/if}
</section>
