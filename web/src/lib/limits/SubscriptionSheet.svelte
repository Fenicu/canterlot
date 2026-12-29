<script lang="ts">
  import { onDestroy } from 'svelte';
  import { resolve } from '$app/paths';
  import Sheet from '#lib/ui/Sheet.svelte';
  import { goRemaining } from './goSubscription.js';
  import GoSubscriptionInfo from './GoSubscriptionInfo.svelte';
  import Gauge from '#lib/ui/Gauge.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import { LimitsRefresh } from '#lib/stores/limitsRefresh.svelte.js';
  import { resetPhrase } from '#lib/format/countdown.js';
  import { fmt } from '#lib/format/ru.js';
  import SubscriptionLogo from './SubscriptionLogo.svelte';
  import type { Pair, WindowView } from './subscriptions.js';
  import type { WarningView } from './warnings.js';

  let {
    pairs,
    single,
    updated,
    updatedAt,
    onclose,
    warnings = []
  }: {
    pairs: Pair[];
    /** Лист одной пары; иначе список всех подписок. */
    single: boolean;
    updated: string;
    updatedAt: number;
    onclose: () => void;
    warnings?: WarningView[];
  } = $props();

  const only = $derived(single ? pairs[0] : undefined);
  const subtitle = $derived(only?.subscription
    ? only.subscription.harnesses.join(' · ')
    : (only ? only.updated : updated) || 'данных пока нет');
  const refresher = new LimitsRefresh();
  // Неудавшийся опрос тоже завершает ожидание, но не меняет время последнего замера.
  const refreshAt = $derived(Math.max(updatedAt, only?.subscription?.failureAt ?? 0));
  $effect(() => refresher.observe(refreshAt));
  onDestroy(() => refresher.dispose());

  function value(window: WindowView): string {
    if (window.state === 'absent') return 'у провайдера нет такого окна';
    return window.state === 'live' ? `осталось ${window.meter.text}` : window.meter.text;
  }
</script>

<Sheet open title={only?.name ?? 'Лимиты'} {subtitle} routeKey="limits" {onclose}>
  {#snippet actions()}
    <span class="refresh" class:pending={refresher.pending}><IconButton icon="retry" label={refresher.pending ? 'Обновляю лимиты' : 'Обновить лимиты'} inert={refresher.pending} onclick={() => refresher.run(refreshAt)} /></span>
  {/snippet}
  <p class="refresh-note" role="status">{refresher.note}</p>
  {#if warnings.length}
    <section class="warnings" data-limits-warnings-details aria-label="Предупреждения">
      {#each warnings as warning (warning.key)}
        <div class="warning" data-warning-kind={warning.kind} data-tone={warning.tone}>
          {#if warning.url}
            <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -- внешняя страница статуса провайдера -->
            <a href={warning.url} target="_blank" rel="noopener noreferrer">{warning.text}</a>
          {:else}
            <p>{warning.text}</p>
          {/if}
          {#if warning.detail}<p class="detail">{warning.detail}</p>{/if}
          {#if warning.hint}<p class="detail">{warning.hint}</p>{/if}
        </div>
      {/each}
    </section>
  {/if}
  {#each pairs as pair (pair.key)}
    <section class="pair" data-pair={pair.key}>
      <!-- Лист одной пары называет её в своей шапке: здесь остаются только пометки. -->
      {#if !single || pair.reserve || pair.estimated || pair.stale}
        <div class="head">
          {#if !single}
            <SubscriptionLogo vendor={pair.vendor} name={pair.name} size="small" />
            <h3>{pair.name}</h3>
          {/if}
          {#if pair.reserve}<span class="mark reserve">резерв недели</span>{/if}
          {#if pair.estimated}<span class="mark">оценка</span>{/if}
          {#if pair.stale}<span class="mark">{pair.subscription ? 'Данные устарели' : 'устарело'}</span>{/if}
        </div>
      {/if}
      {#if pair.status}
        <div class="status" data-status-tone={pair.status.tone}>
          <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -- внешняя страница статуса провайдера -->
          <a href={pair.status.url} target="_blank" rel="noopener noreferrer" title={pair.status.title}>{pair.status.company}: {pair.status.text}</a>
          {#if pair.status.description}<span>{pair.status.description}</span>{/if}
          {#each pair.status.incidents as incident, index (index)}
            {#if incident.url}
              <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -- внешняя страница инцидента -->
              <a href={incident.url} target="_blank" rel="noopener noreferrer">{incident.name}</a>
            {:else}<span>{incident.name}</span>{/if}
          {/each}
        </div>
      {/if}
      {#if pair.trial}<p class="block line">Пробный замер показывает остаток. Для запуска с этой подпиской нужна отдельная привязка.</p>{/if}
      {#if pair.subscription}<div class="block"><GoSubscriptionInfo details={pair.subscription} showHarnesses={!single} /></div>
      {:else if pair.reloadMessage}<p class="block line" data-tone="warning">{pair.reloadMessage}</p>{/if}
      {#if pair.poll}
        <div class="block poll" data-poll>
          <p class="poll-line">Опрашивает: {pair.poll.poller ?? 'не назначен'}</p>
          <p class="poll-line">Расходуют: {pair.poll.consumers.length ? pair.poll.consumers.map((item) => item.label).join(', ') : 'нет объявленных харнессов'}</p>
          {#if pair.poll.started}<p class="poll-line">Запрос начат: {pair.poll.started}</p>{/if}
          {#if pair.poll.fetched}<p class="poll-line">Ответ воркера: {pair.poll.fetched}</p>{/if}
          {#if pair.poll.received}<p class="poll-line">Получен хабом: {pair.poll.received}</p>{/if}
          {#if pair.poll.inFlight}<p class="poll-line">Идёт опрос…</p>{/if}
          {#if pair.poll.failure}<p class="poll-line poll-failure" data-poll-failure>Ошибка опроса: {pair.poll.failure}{pair.poll.failureTime ? ` · ${pair.poll.failureTime}` : ''}{pair.poll.retryText ? ` · ${pair.poll.retryText}` : ''}</p>{/if}
        </div>
      {/if}
      {#each pair.windows as window (window.id)}
        <div class="block" data-window={window.id} data-state={window.state} data-tone={window.tone}>
          <div class="row"><span>{window.label}{#if window.meter.limited}<span class="limited" data-window-status="rate_limited">&#32;· ограничено</span>{/if}</span><b>{pair.subscription ? goRemaining(window.meter, pair.subscription) : value(window)}{pair.subscription && !pair.stale && window.state === 'stale' ? ' · устарело' : ''}</b></div>
          {#if window.state === 'live' || window.state === 'stale'}
            <span class="gauge"><Gauge value={window.meter.fill} tone={window.tone} quiet dim={window.state === 'stale'} label="{pair.name}, {window.label}" /></span>
          {/if}
          {#if (pair.subscription ? window.meter.resetLong : window.meter.reset) || window.meter.forecast}
            <p class="meta">
              {#if pair.subscription && window.meter.resetLong}
                <time datetime={new Date(window.meter.resetAt).toISOString()}>{window.meter.resetLong}</time>
              {:else if window.meter.reset}<span title={fmt.fullStamp(window.meter.resetAt)}>{resetPhrase(window.meter.reset)}</span>{/if}
              {#if window.meter.forecast}<span class="forecast" data-before={window.meter.forecast.before || undefined}>{window.meter.forecast.text} · {window.meter.forecast.pace}</span>{/if}
            </p>
          {/if}
        </div>
      {/each}
      {#each pair.credentials as line, index (index)}<p class="block line" data-credential data-tone={line.tone}>{line.text}</p>{/each}
      {#if pair.credits.length}
        <ul class="block" aria-label="Сбросы лимитов">
          {#each pair.credits as credit, index (index)}
            <li>{credit.title}{credit.machine ? ` (${credit.machine})` : ''}{credit.expiresAt === null ? '' : ` — сгорит ${fmt.numericDate(credit.expiresAt)}`}</li>
          {/each}
        </ul>
      {/if}
      {#if pair.payment}<div class="block row" data-payment data-tone={pair.payment.tone}><span>Оплата</span><span class="when">{pair.payment.text}</span></div>{/if}
    </section>
  {/each}
  <a class="history" href={resolve('limits')}>История лимитов</a>
</Sheet>

<style>
  .refresh { display: inline-flex; }
  .refresh.pending :global(svg) { animation: spin var(--duration-stage-spin) var(--ease-stage-spin) infinite; }
  @keyframes spin { to { transform: rotate(-360deg); } }
  .refresh-note { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .refresh-note:empty { display: none; }
  .warnings { display: flex; flex-direction: column; gap: var(--s4); margin: var(--s4) var(--s0); }
  .warning { padding: var(--s4) var(--s5); border-radius: var(--radius-card); background: var(--surface); color: var(--warning); overflow-wrap: anywhere; }
  .warning[data-tone='danger'] { color: var(--danger); }
  .warning p { margin: var(--s0); }
  .warning a { display: inline-flex; align-items: center; min-height: var(--target); color: inherit; }
  .warning .detail { color: var(--secondary); font-size: var(--fs-sm); margin-top: var(--s2); }
  .pair + .pair { margin-top: var(--s10); }
  :global(dialog):has(.pair) :global(h2), h3 { overflow-wrap: anywhere; }
  .head { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); padding-bottom: var(--s4); }
  h3 { margin: var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .mark { color: var(--muted); font-size: var(--fs-sm); }
  .reserve { color: var(--warning); }
  .status { display: flex; flex-direction: column; align-items: flex-start; gap: var(--s1); padding-bottom: var(--s4); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .status a { display: inline-flex; align-items: center; min-height: var(--target); color: var(--accent-link); }
  .status[data-status-tone='warning'] > a:first-child { color: var(--warning); }
  .status[data-status-tone='danger'] > a:first-child { color: var(--danger); }
  .block { margin: var(--s0); padding: var(--s5) var(--s0); border-top: var(--hairline) solid var(--line); }
  .row { display: flex; justify-content: space-between; align-items: baseline; gap: var(--s4); }
  b { font-weight: var(--weight-semibold); font-variant-numeric: tabular-nums; text-align: end; }
  [data-state='stale'] b, [data-state='unknown'] b, [data-state='absent'] b { color: var(--muted); font-weight: var(--weight-normal); }
  [data-tone='warning'] b, [data-tone='warning'] .when, .line[data-tone='warning'] { color: var(--warning); }
  [data-tone='danger'] b, .line[data-tone='danger'] { color: var(--danger); }
  .gauge { display: flex; margin-top: var(--s3); --gauge-width: 100%; }
  .meta { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s4); margin: var(--s3) var(--s0) var(--s0); color: var(--muted); font-size: var(--fs-sm); }
  .forecast[data-before] { color: var(--warning); }
  .line { color: var(--secondary); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .poll-line { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .poll-failure { color: var(--warning); }
  .limited { color: var(--danger); font-weight: var(--weight-semibold); }
  ul { list-style: none; color: var(--secondary); font-size: var(--fs-meta); }
  .when { color: var(--secondary); text-align: end; }
  .history { display: inline-flex; align-items: center; min-height: var(--target); color: var(--accent-link); }
</style>
