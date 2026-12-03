<script lang="ts">
  import { onMount } from 'svelte';
  import { getProviderBilling, putProviderBilling } from '#lib/api/client.js';
  import { ApiError } from '#lib/api/http.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { displayName, subscriptionPlan } from '#lib/limits/names.js';
  import { limitDisplay, loadLimitDisplay } from '#lib/limits/store.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import { setProviderBilling } from '#lib/stores/providerBilling.svelte.js';
  import { checkPayDay, settingNote, type ProviderBilling, type ProviderBillingView } from './providerBilling.js';

  let view = $state<ProviderBillingView | null>(null);
  let drafts = $state<Record<string, string>>({});
  let errors = $state<Record<string, string>>({});
  let error = $state('');
  let busy = $state('');
  let runtime = $state<Runtime | null>(null);

  /** `label` хаба — название из реестра: оно остаётся, когда нет ни своего, ни тарифа. */
  function title(p: ProviderBilling): string {
    return displayName({ id: p.provider, label: p.label }, limitDisplay.display.names, subscriptionPlan(runtime?.list.limits ?? [], p.provider));
  }

  function accept(next: ProviderBillingView) {
    view = next;
    setProviderBilling(next);
    drafts = Object.fromEntries(next.providers.map((p) => [p.provider, p.pay_day == null ? '' : String(p.pay_day)]));
  }

  async function load() {
    error = '';
    try { accept((await getProviderBilling()).data); }
    catch { error = 'Не удалось загрузить дни оплаты. Повторите при восстановлении связи'; }
  }
  onMount(() => {
    void load();
    void loadLimitDisplay();
    void browserRuntime().then((value) => { runtime = value; }).catch(() => undefined);
  });

  async function send(provider: string, payDay: number | null) {
    if (busy) return;
    busy = provider; error = '';
    try { accept((await putProviderBilling({ provider, pay_day: payDay }, crypto.randomUUID())).data); }
    catch (err) {
      error = err instanceof ApiError ? err.message : 'Не удалось сохранить день оплаты. Повторите при восстановлении связи';
    } finally { busy = ''; }
  }

  function save(provider: string) {
    const current = view?.providers.find((p) => p.provider === provider);
    const checked = checkPayDay(drafts[provider] ?? '');
    if (!checked.ok) { errors = { ...errors, [provider]: checked.error }; return; }
    errors = { ...errors, [provider]: '' };
    if (checked.payDay === (current?.pay_day ?? null)) return;
    void send(provider, checked.payDay);
  }

  function clear(provider: string) {
    drafts = { ...drafts, [provider]: '' };
    errors = { ...errors, [provider]: '' };
    void send(provider, null);
  }
</script>

<section data-provider-billing>
  <h2>Оплата подписок</h2>
  {#if error}<p class="error" role="alert">{error}</p>{#if !view}<button type="button" onclick={load}>Повторить</button>{/if}{/if}
  {#if view}
    <div class="card">
      {#each view.providers as p (p.provider)}
        <div class="row" data-provider={p.provider}>
          <label class="field">
            <span>{title(p)}: день месяца</span>
            <input type="number" min="1" max="31" step="1" inputmode="numeric" placeholder="не задан"
              value={drafts[p.provider] ?? ''} aria-invalid={errors[p.provider] ? 'true' : undefined}
              disabled={busy !== ''}
              oninput={(event) => drafts = { ...drafts, [p.provider]: event.currentTarget.value }}
              onchange={() => save(p.provider)}
              onkeydown={(event) => { if (event.key === 'Enter') save(p.provider); }} />
          </label>
          <!-- Пустой день очищать нечего: кнопки нет, чтобы строка не несла пояснение «не задан» дважды. -->
          {#if busy === p.provider}<Button disabled reason="Сохраняю…">Очистить</Button>{:else if p.pay_day != null}<Button onclick={() => clear(p.provider)}>Очистить</Button>{/if}
          {#if errors[p.provider]}<p class="error" role="alert">{errors[p.provider]}</p>{/if}
          <p class="note">{settingNote(p)}</p>
        </div>
      {/each}
      <p class="note">Провайдеры не сообщают дату списания, её вводите вы. Если в месяце нет такого дня, оплатой считается последний день месяца. Пуш приходит за три дня и в день оплаты</p>
    </div>
  {:else if !error}
    <p>Загружаю дни оплаты…</p>
  {/if}
</section>

<style>
  section { margin-bottom: var(--s10); }
  .card { display: grid; gap: var(--s6); padding: var(--s8); background: var(--surface); border-radius: var(--radius-card); }
  .row { display: grid; grid-template-columns: minmax(0, 1fr) auto; align-items: end; gap: var(--s2) var(--s4); }
  .row .error, .row .note { grid-column: 1 / -1; margin: var(--s0); }
  .field { display: grid; gap: var(--s2); }
  .field span { color: var(--secondary); font-size: var(--fs-meta); }
  .field input { width: 100%; max-width: var(--gauge-width); box-sizing: border-box; min-height: var(--target); padding: var(--s5) var(--s8); background: var(--raised); color: inherit; border: 0; border-radius: var(--radius); font-size: var(--fs-input); }
  .field input[aria-invalid='true'] { outline: var(--focus-width) solid var(--danger); }
</style>
