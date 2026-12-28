<script lang="ts">
  import { harnessTitle } from '#lib/format/labels.js';
  import Button from '#lib/ui/Button.svelte';
  import type { GoNativePairDecision, GoNativePairView } from './types.js';

  type Action = Extract<GoNativePairDecision['action'], 'confirm' | 'grant' | 'revoke' | 'disable'>;
  let { pair, blocked, onsave }: {
    pair: GoNativePairView;
    blocked: boolean;
    onsave: (decision: GoNativePairDecision) => void;
  } = $props();

  const labels = {
    confirm: 'Подтвердить связь',
    grant: 'Подтвердить разрешение',
    revoke: 'Подтвердить отзыв',
    disable: 'Подтвердить отключение'
  };
  let pending = $state<Action | null>(null);

  function submit(action: Action) {
    const revision = action === 'confirm' || action === 'grant' ? pair.live_revision : pair.revision;
    if (blocked || !revision) return;
    pending = null;
    onsave({ action, revision });
  }
</script>

<section data-go-native-pair aria-label={`Профиль ${pair.profile}`}>
  <h4>{harnessTitle(pair.harness)} · {pair.profile}</h4>
  <p>Машина {pair.machine_name} · Источник {pair.usage_source}</p>
  <p class="meta">Поколение пары {pair.generation} · Ревизия источника {pair.account_revision}</p>
  {#if !pair.live_revision}
    <p class="warning">Профиль недоступен. Проверьте подключение машины, профиль и именованный источник.</p>
  {/if}
  {#if pair.approved}
    <p>{pair.live_revision ? 'Связь подтверждена' : 'Подтверждение сохранено'}</p>
    <p>{pair.delegates_allowed ? 'Делегатам разрешено' : 'Делегатам запрещено'} · Ревизия {pair.delegation_revision}</p>
    {#if !pair.live_revision}
      <p class="meta">Показано сохранённое решение. Пока профиль недоступен, запуск невозможен.</p>
    {/if}
  {:else}
    <p>Связь не подтверждена. Делегатам запрещено.</p>
  {/if}
  {#if pair.live_revision}
    <p class="meta">Для платного хода нужен новый замер после подтверждения. Лимиты проверяются перед выдачей.</p>
  {/if}

  {#if !blocked}
    {#if pending}
      {@const action = pending}
      <div class="confirm">
        {#if pending === 'confirm'}
          <p>Подтверждаю, что профиль {pair.profile} и источник {pair.usage_source} относятся к одной подписке. Делегатам доступ не даю.</p>
        {:else if pending === 'grant'}
          <p>Разрешить делегатам выбирать профиль {pair.profile} и расходовать лимит подписки {pair.usage_source}?</p>
        {:else if pending === 'revoke'}
          <p>Запретить делегатам профиль {pair.profile}? Связь с источником {pair.usage_source} сохранится для ваших чатов.</p>
        {:else}
          <p>Отключить связь профиля {pair.profile} с источником {pair.usage_source} для ваших чатов и делегатов?</p>
        {/if}
        <Button full variant="primary" onclick={() => submit(action)}>{labels[action]}</Button>
        <Button full variant="text" onclick={() => (pending = null)}>Отмена</Button>
      </div>
    {:else if pair.approved}
      {#if pair.delegates_allowed}
        <Button full onclick={() => (pending = 'revoke')}>Отозвать разрешение</Button>
      {:else if pair.live_revision}
        <Button full onclick={() => (pending = 'grant')}>Разрешить делегатам</Button>
      {/if}
      <Button full onclick={() => (pending = 'disable')}>Отключить профиль</Button>
    {:else if pair.live_revision}
      <Button full onclick={() => (pending = 'confirm')}>Связать профиль</Button>
    {/if}
  {/if}
</section>

<style>
  section, .confirm { display: grid; gap: var(--s4); min-width: 0; overflow-wrap: anywhere; }
  section { border-top: var(--hairline) solid var(--line); padding-block: var(--s5); }
  h4, p { margin: var(--s0); }
  h4 { font-size: var(--fs-body); }
  p { font-size: var(--fs-meta); }
  .meta { color: var(--secondary); font-size: var(--fs-sm); }
  .warning { color: var(--warning); }
  .confirm { padding: var(--s5); background: var(--raised); border-radius: var(--radius-card); }
</style>
