<script lang="ts">
  import { causeText, runActive, runStateText } from '#lib/updates/updatesStore.js';
  import { HOST_INSTRUCTIONS, pendingPhase, UPDATE_DOCS_URL } from '#lib/updates/pendingApply.js';
  import type { UpdateFlow } from '#lib/updates/updateFlow.svelte.js';
  import { APP_VERSION } from '#lib/stores/appVersion.js';
  import { compareVersions } from '#lib/version.js';
  import Button from '#lib/ui/Button.svelte';

  let { flow, onreload }: { flow: UpdateFlow; onreload?: () => void } = $props();
  const receipt = $derived(flow.receipt);
  const own = $derived(flow.run);
  const other = $derived(flow.foreign);
  const run = $derived(flow.superseded || !receipt ? flow.installation : own);
  const previous = $derived(flow.disconnected || flow.unverified);
  const active = $derived(runActive(run ?? null));
  const later = $derived(receipt && pendingPhase(receipt, flow.now) === 'host_instructions');
  const verified = $derived(!flow.mismatch && !previous && !flow.legacy && !flow.pending && !!flow.version && flow.expected === flow.version);
  const refreshApp = $derived(verified && compareVersions(flow.version, APP_VERSION) > 0);
  const title = $derived.by(() => {
    if (flow.disconnected) return 'Восстанавливаем связь с хабом';
    if (flow.unverified && receipt?.runId) return 'Заявка принята. Итог неизвестен';
    if (flow.legacy || flow.unverified || receipt?.phase === 'ambiguous') return 'Итог заявки неизвестен';
    if (receipt?.phase === 'conflict') return 'Данные заявки расходятся. Итог неизвестен';
    if (receipt?.phase === 'refused') return 'Хаб отклонил заявку';
    if (flow.historical) return run?.outcome === 'failed' ? 'Предыдущее обновление завершилось ошибкой' : 'Предыдущее обновление';
    if (flow.superseded && active && run) return 'Другой запуск · ' + runStateText(run);
    if (flow.superseded && run?.outcome === 'failed') return 'Другой запуск завершился ошибкой';
    if (flow.superseded) return 'На установке уже другой запуск';
    if (active && run) return runStateText(run);
    if (run?.outcome === 'failed' || run?.sticky_no_restore) return 'Обновление остановлено';
    if (flow.mismatch) return 'Версия не совпадает с итогом обновления';
    if (flow.expected && !flow.version) return 'Проверяем установленную версию';
    if (verified && own?.outcome === 'restored') return 'Возвращена версия ' + flow.version;
    if (verified && own) return 'Хаб обновлён до ' + flow.version;
    if (verified) return 'На хабе версия ' + flow.version;
    if (receipt?.phase === 'reserved') return 'Заявка зарегистрирована';
    if (receipt?.phase === 'dispatching') return 'Хаб передаёт заявку обновлялке';
    if (receipt?.phase === 'confirmed' && !run) return 'Заявка принята. Ждём сведений о ходе';
    return receipt ? 'Проверяем, принята ли заявка' : 'Итог обновления неизвестен';
  });
</script>

<div data-run>
  <div role="status" aria-atomic="true">
    <h4>{title}</h4>
    {#if previous && run}
      <p>Последний подтверждённый этап</p>
      <p><strong>{active ? runStateText(run) : 'Ход завершён, итог требует проверки'}</strong></p>
    {/if}
    {#if run}<p class="versions">{run.from} → {run.target}</p>
    {:else if receipt}<p>Цель заявки — {receipt.version}</p>{/if}
    {#if receipt?.phase === 'refused'}
      <p>{receipt.reason ? causeText(receipt.reason) : 'Причина недоступна'}</p>
    {/if}
    {#if flow.superseded && own}<p>Ваша заявка · {own.from} → {own.target}</p>{/if}
    {#if own?.error_code}<p>{causeText(own.error_code)}</p>{/if}
    {#if own?.sticky_no_restore && own.error_code !== 'restore_failed'}<p>Автоматический откат запрещён.</p>{/if}
    {#if other}
      {#if receipt && other !== run}<p>Другой запуск на установке · {other.from} → {other.target}</p>{/if}
      {#if other !== run && runActive(other)}<p>{runStateText(other)}</p>{/if}
      {#if other.error_code}<p>{causeText(other.error_code)}</p>{/if}
      {#if other.sticky_no_restore && other.error_code !== 'restore_failed'}<p>Автоматический откат запрещён.</p>{/if}
    {/if}
    {#if flow.mismatch && flow.view?.current !== flow.version}
      <p>В сведениях об установке указана версия {flow.view?.current}.</p>
    {/if}
    {#if flow.version && (flow.mismatch || refreshApp || flow.superseded)}
      <p>Хаб {flow.version} · приложение {APP_VERSION}</p>
    {/if}
    {#if previous || flow.pending || flow.legacy || active}
      {#if previous || flow.legacy || !active}
        <p>Страница проверит состояние сама. Не запускайте обновление повторно.</p>
      {:else}
        <p>Страница покажет следующий этап автоматически.</p>
      {/if}
    {:else if flow.historical}
      <p>Сейчас отвечает хаб версии {flow.version}. Перед установкой следующего выпуска обновлялка проверит файлы на хосте.</p>
    {:else if flow.mismatch || run?.outcome === 'failed'}
      <p>Проверьте журнал на хосте перед следующими действиями.</p>
    {/if}
  </div>
  {#if refreshApp && onreload}
    <Button variant="primary" onclick={onreload}>Обновить страницу</Button>
  {/if}
  {#if run?.steps?.length}
    <details>
      <summary>Шаги обновления</summary>
      <ol>{#each run.steps as step, index (index)}<li>{step.text}</li>{/each}</ol>
    </details>
  {/if}
  <details data-host-instructions open={!!later && flow.blocked}>
    <summary>Как проверить на хосте</summary>
    {#if later && flow.blocked}<p>{HOST_INSTRUCTIONS}</p>{/if}
    <p>В каталоге установки посмотрите журнал обновлялки.</p>
    <pre>docker compose logs updater</pre>
    <a href={UPDATE_DOCS_URL} target="_blank" rel="external noreferrer">Как читать итог обновления</a>
  </details>
</div>

<style>
  h4 { margin: var(--s0) var(--s0) var(--s4); font-size: var(--fs-body); }
  p { margin: var(--s0) var(--s0) var(--s4); }
  .versions { color: var(--secondary); font-family: var(--font-mono); font-size: var(--fs-sm); }
  ol { padding-left: var(--s8); color: var(--secondary); font-size: var(--fs-sm); }
  summary, a { align-content: center; display: block; min-height: var(--target); cursor: pointer; color: var(--accent); }
  summary { display: list-item; }
  pre { white-space: pre-wrap; padding: var(--s4); background: var(--raised); font-family: var(--font-mono); font-size: var(--fs-sm); }
</style>
