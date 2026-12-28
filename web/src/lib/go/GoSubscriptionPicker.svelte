<script lang="ts">
  import Select from '#lib/ui/Select.svelte';
  import { goControlsEnabled } from './release.js';
  import { goChoiceFromValue, goChoiceValue } from './intent.js';
  import { goOfferFor, goOffersFor } from './inventory.js';
  import { goBlockerText, goRefusalText, goStatusText } from './text.js';
  import type { GoAccountsView, GoChoice, GoConsumerScope } from './types.js';

  let {
    view = null,
    scope,
    nativeLabels = [],
    nativeAuto = false,
    nativeChosen = false,
    onNativeAuto = undefined,
    value = $bindable({ kind: 'absent' } as GoChoice),
    onchange = undefined,
    actor = 'owner',
    loading = false,
    unavailable = false,
    refusal = null,
    disabled = false,
    absentLabel = 'Как раньше',
    absentNote = 'Прежний путь: именованный профиль Go не выбран.',
    enabled = goControlsEnabled()
  }: {
    view?: GoAccountsView | null;
    scope: GoConsumerScope;
    nativeLabels?: readonly string[];
    nativeAuto?: boolean;
    nativeChosen?: boolean;
    onNativeAuto?: () => void;
    value?: GoChoice;
    onchange?: (choice: GoChoice) => void;
    actor?: 'owner' | 'delegate';
    loading?: boolean;
    unavailable?: boolean;
    refusal?: string | null;
    disabled?: boolean;
    /** Подпись пустого выбора: у маршрута это сохранённое намерение кандидата. */
    absentLabel?: string;
    absentNote?: string;
    enabled?: boolean;
  } = $props();

  const id = $props.id();
  const offers = $derived(view ? goOffersFor(view, scope, actor) : []);
  const labels = $derived(new Set([...offers.map((offer) => offer.account), ...nativeLabels]));
  const autoAvailable = $derived(offers.some((offer) => offer.auto));
  const explicitAccount = $derived(value.kind === 'explicit' ? value.account : null);
  const selectedOffer = $derived(
    view && explicitAccount !== null ? goOfferFor(view, scope, explicitAccount, actor) : null
  );
  const missingSaved = $derived(
    explicitAccount !== null
      ? !labels.has(explicitAccount)
      : value.kind === 'auto'
        ? !autoAvailable
        : false
  );
  const visible = $derived(enabled && (nativeChosen || nativeAuto || labels.size > 0 || value.kind !== 'absent'));
  const selectDisabled = $derived(disabled || loading || unavailable);
  const refusalText = $derived(goRefusalText(refusal));

  const options = $derived.by(() => {
    const list: { value: string; label: string }[] = [{ value: 'absent', label: absentLabel }];
    for (const account of labels) {
      list.push({ value: `explicit:${account}`, label: account });
    }
    if (nativeAuto || nativeChosen) list.push({ value: 'native_auto', label: 'Авто · профили Go' });
    if (autoAvailable || value.kind === 'auto') list.push({ value: 'auto', label: 'Авто' });
    if (explicitAccount !== null && !labels.has(explicitAccount)) {
      list.push({ value: `explicit:${explicitAccount}`, label: explicitAccount });
    }
    return list;
  });

  const savedLabel = $derived(value.kind === 'auto' ? 'Авто' : (explicitAccount ?? ''));

  const note = $derived.by(() => {
    if (loading) return 'Загружаю подписки Go…';
    if (unavailable) return 'Данные подписок Go временно недоступны. Сохранённый выбор не изменён.';
    if (nativeChosen) return nativeAuto
      ? 'Хаб сохранит список подходящих профилей и выберет подписку из него при каждом запуске. Созданный чат сохранит эту подписку.'
      : 'Сейчас нет подходящих профилей для Авто. Сохранённый выбор не изменён.';
    if (missingSaved) {
      return `Сохранённый выбор «${savedLabel}» сейчас недоступен для этой машины, модели и усилия. Он сохранён и не заменён другим.`;
    }
    if (value.kind === 'absent') return absentNote;
    if (value.kind === 'auto') {
      return autoAvailable
        ? 'Авто выберет подходящую подписку на сервере по доступности, правам, лимитам и запасу.'
        : 'Для Авто нет включённых подписок: включите «Участвует в Авто» в настройках.';
    }
    if (nativeLabels.includes(value.account)) {
      return 'При сохранении хаб закрепит подтверждённый профиль. Перед каждым запуском он проверит доступ и лимиты.';
    }
    if (!selectedOffer) return 'Сохранённый выбор не объявлен для этой машины, модели и усилия.';
    const reasons = selectedOffer.blockers.map((blocker) => goBlockerText(blocker.code));
    return [`Статус подписки: ${goStatusText(selectedOffer.status)}.`, ...reasons].join(' ');
  });

  const offerNotes = $derived(
    offers
      .filter((offer) => offer.status !== 'ready' || offer.blockers.length > 0)
      .map((offer) => ({
        account: offer.account,
        text: [
          `Статус подписки ${offer.account}: ${goStatusText(offer.status)}.`,
          ...offer.blockers.map((blocker) => goBlockerText(blocker.code))
        ].join(' ')
      }))
  );

  function chooseKey(key: string): void {
    if (key === 'native_auto') {
      if (nativeAuto) onNativeAuto?.();
      return;
    }
    const next = goChoiceFromValue(key);
    value = next;
    onchange?.(next);
  }
</script>

{#if visible}
  <div class="go-picker" data-go-picker data-go-choice={nativeChosen ? 'native_auto' : value.kind}>
    <Select
      label="Подписка Go"
      {id}
      hint={note}
      options={options}
      disabled={selectDisabled}
      value={nativeChosen ? 'native_auto' : goChoiceValue(value)}
      onchange={(event) => chooseKey(event.currentTarget.value)}
    />
    {#if refusalText}<p class="warning" data-go-refusal role="alert">{refusalText}</p>{/if}
    {#if offerNotes.length > 0}
      <ul class="reasons" data-go-reasons aria-label="Причины и состояние подписок Go">
        {#each offerNotes as item (item.account)}
          <li data-go-reason={item.account}>{item.text}</li>
        {/each}
      </ul>
    {/if}
  </div>
{/if}

<style>
  .go-picker { display: grid; gap: var(--s2); min-width: 0; }
  .warning { margin: var(--s0); color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .reasons { display: grid; gap: var(--s1); margin: var(--s0); padding: var(--s0) var(--s0) var(--s0) var(--s6); list-style: disc; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
