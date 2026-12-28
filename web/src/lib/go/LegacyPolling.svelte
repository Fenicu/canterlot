<script lang="ts">
  import Button from '#lib/ui/Button.svelte';
  import { fmt } from '#lib/format/ru.js';
  import type { GoAccountsView, GoLegacyDecision } from './types.js';

  let { polling, blocked, onsave, refresh }: {
    polling: NonNullable<GoAccountsView['legacy_polling']>;
    blocked: boolean;
    onsave: (decision: GoLegacyDecision) => void;
    refresh: () => void;
  } = $props();

  let pending = $state<string | null>(null);
  let checked = $state<string | null>(null);
  const notices: Record<string, string> = {
    cloud_busy: 'Дождитесь завершения облачного окна и удаления сервера.',
    offline: 'Нет связи. Подключите обновлённый воркер и перечитайте данные.',
    deleted: 'Машина удалена. Пока нельзя проверить её прежний опрос, переход закрыт.',
    unsupported: 'Обновите воркер. Эта версия не умеет сохранять запрет.',
    uncertain: 'Не удалось сверить адрес, журнал или отметку опроса. Проверьте конфигурацию, подключение и диск. Не удаляйте отметки.',
    awaiting_ack: 'Ждём ответа воркера. Если ответ не приходит, проверьте незавершённый опрос и состояние диска.',
    recheck: 'Прошлая проверка устарела. Запросите новую и проверьте процессы ещё раз.',
    confirmed: 'Проверка принята. Старый опрос отключён.'
  };

  function send(machine_id: string, action: GoLegacyDecision['action'], revision: string) {
    if (blocked || (action === 'begin' ? pending : checked) !== revision) return;
    pending = null;
    checked = null;
    onsave({ machine_id, action, revision });
  }
</script>

<section data-go-shutdown aria-label="Переход со старого опроса">
  <h3>Старый опрос OpenCode</h3>
  <p>Для отдельных замеров проверьте каждую указанную машину. Начало перехода навсегда отключит на выбранной машине старые замеры всех входов, включая owner. История с датами сохранится. Чаты и другие провайдеры продолжат работу.</p>
  <p class="warning">
    {polling.admission_closed ? 'Хаб уже отклоняет' : 'После начала хаб будет отклонять'}
    подключения воркеров без поддержки подавления старого опроса на всех машинах владельца, включая новые.
  </p>
  <p>Все машины · {polling.admission_machines.join(', ')}</p>
  {#each polling.machines as machine (machine.machine_id)}
    {@const runner = machine.status.startsWith("runner_")}
    {@const cloud = machine.status.startsWith("runner_cloud_")}
    <article>
      <h4>{machine.name ?? 'Удалённая машина'}</h4>
      {#if runner}
        <p>Раннер без OpenCode. После проверки его можно оставлять выключенным.</p>
        {#if cloud}
          <p class="warning">Убедитесь у провайдера, что все прежние серверы удалены, копий не осталось и старый доступ отозван. Запускать новое окно не нужно.</p>
        {:else}
          <p>Проверьте все установки воркера и автозапуск на раннере. Оставьте только конфигурацию для заданий без OpenCode.</p>
        {/if}
      {/if}
      <p>{machine.closed ? 'Старый опрос закрыт на хабе' : 'Старый опрос не отключён'}</p>
      {#if machine.accounts.length}<p>Входы · {machine.accounts.join(', ')}</p>{/if}
      {#if machine.unknown_addresses}<p>Возможны неучтённые адреса.</p>{/if}
      {#if machine.status === 'interrupted' || machine.status === 'check_interrupted'}
        <p class="warning">Прежний опрос прерван. Перезапуск и ответ воркера не доказывают, что старые процессы завершились. Проверьте всех опросчиков и их потомков на машине. Не удаляйте отметку опроса.</p>
      {/if}
      {#if notices[machine.status]}<p class="note">{notices[machine.status]}</p>{/if}
      {#if !blocked && machine.preview}
        {@const preview = machine.preview}
        {#if pending === preview}
          <p class="warning">Отключение на машине {machine.name} необратимо. Начинайте только если сможете лично проверить завершение старых опросчиков и их потомков и исключить повторный запуск.{runner ? '' : ' Дождитесь ответа воркера.'}</p>
          <Button full variant="primary" onclick={() => send(machine.machine_id, 'begin', preview)}>
            {machine.closed ? 'Запросить проверку' : 'Отключить старый опрос'}
          </Button>
          <Button full variant="text" onclick={() => (pending = null)}>Отмена</Button>
        {:else}
          <Button full onclick={() => (pending = preview)}>{machine.closed ? 'Повторить проверку' : 'Начать переход'}</Button>
        {/if}
      {:else if !blocked && machine.challenge && machine.expires_at}
        {@const challenge = machine.challenge}
        <p>Проверьте машину {machine.name} до {fmt.whenTime(Date.parse(machine.expires_at), Date.now())}.</p>
        <ol>
          <li>Исключите повторный запуск старых воркеров, копий и заданий, в том числе при откате.</li>
          <li>Убедитесь, что все прежние опросчики и дочерние процессы завершились. Проверьте дубликаты и неучтённые адреса.</li>
        </ol>
        <p class="warning">Если остались сомнения, не подтверждайте. Хаб сам не проверяет процессы и не останавливает сессии.</p>
        <label>
          <input type="checkbox" checked={checked === challenge}
            onchange={(event) => (checked = event.currentTarget.checked ? challenge : null)} />
          Всё проверено, повторный запуск исключён
        </label>
        {#if checked === challenge}
          <Button full variant="primary" onclick={() => send(machine.machine_id, 'confirm_extinction', challenge)}>Подтвердить проверку</Button>
        {/if}
      {/if}
    </article>
  {/each}
  <p class="note">После ответа воркера обновите данные. Для платного хода отдельно свяжите профиль с подпиской и дождитесь её нового замера. Авто и доступ делегатов не включаются.</p>
  {#if !blocked}<Button full onclick={refresh}>Проверить состояние</Button>{/if}
</section>

<style>
  section, article { display: grid; min-width: 0; gap: var(--s4); overflow-wrap: anywhere; }
  section { border: var(--hairline) solid var(--line); padding: var(--s5); border-radius: var(--radius-card); }
  article { border-top: var(--hairline) solid var(--line); padding-block-start: var(--s5); }
  h3, h4, p, ol { margin: var(--s0); }
  p, ol, label { font-size: var(--fs-meta); }
  ol { padding-inline-start: var(--s8); }
  label { display: flex; align-items: center; gap: var(--s4); min-height: var(--target); }
  .note { color: var(--secondary); }
  .warning { color: var(--warning); }
</style>
