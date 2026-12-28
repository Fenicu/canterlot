<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import { onDestroy, onMount } from 'svelte';
  import { SvelteMap, SvelteSet } from 'svelte/reactivity';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { getGoAccounts } from '#lib/go/api.js';
  import { goControlsEnabled } from '#lib/go/release.js';
  import { goPollSummary } from '#lib/go/text.js';
  import type { GoAccountView } from '#lib/go/types.js';
  import GoTrialWindows from '#lib/go/GoTrialWindows.svelte';
  import { limitsHistory } from '#lib/api/client.js';
  import { ApiError } from '#lib/api/http.js';
  import { loadConfig } from '#lib/api/config.js';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import type { components } from '#lib/api/generated/openapi.js';
  import { clock } from '#lib/clock.js';
  import { connectionStale } from '#lib/sync/stale.svelte.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import SecondaryHeader from '../SecondaryHeader.svelte';
  import UsageChart from './UsageChart.svelte';
  import CurrentLimits from './CurrentLimits.svelte';
  import UsageTable from './UsageTable.svelte';
  import SpeedTable from './SpeedTable.svelte';
  import Button from '#lib/ui/Button.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import { limitStrip } from '../sessions/limitsText.js';
  import { accountOf, limitKey, multiAccountProviders } from '#lib/stores/limits.js';
  import type { LimitPair, LimitsHistoryChange } from '#lib/stores/list.svelte.js';
  import { LimitsRefresh } from '#lib/stores/limitsRefresh.svelte.js';
  import { limitsSubtitle, sevenDays, usageRows, usageGroups, historyRange, speedRows, currentBlocks, historyCharts, alignCharts, providersWithWeekly } from './model.js';
  import { goMissingMachines, GO_MISSING_HINT } from '#lib/limits/warnings.js';
  import '../secondary.css';
  let runtime = $state<Runtime | null>(null);
  type Series = components['schemas']['ProviderSeries'];
  const historyProviders = ['claude', 'codex', 'opencode'];
  const seriesKey = (item: Series | LimitPair) => limitKey(item.provider, item.account);
  let series = $state<Series[]>([]);
  let usage = $state<components['schemas']['UsageDay'][]>([]);
  let speed = $state<components['schemas']['ModelSpeedSummary'][]>([]);
  let days = $state<string[]>([]); let zone = $state(''); let error = $state(''); let loading = $state(true);
  const now = $derived.by(() => { void ticker.second; return connectionStale.now(); });
  const weekly = $derived(providersWithWeekly(runtime?.list.limits ?? []));
  /** Провайдеры с несколькими учётными записями: графики и расход подписываются именем записи так же, как карточки. */
  const accounts = $derived(multiAccountProviders(runtime?.list.limits ?? []));
  const groups = $derived(usageGroups(usageRows(usage, days.at(-1) ?? '', runtime?.list.items ?? new Map(), weekly), accounts));
  const machineRecords = $derived(runtime ? [...runtime.machines.items.values()] : []);
  const catalogWarnings = $derived(goMissingMachines(machineRecords));
  const blocks = $derived(currentBlocks(runtime?.list.limits ?? [], now, limitThresholds, machineRecords));
  const charts = $derived(alignCharts(historyCharts(series, days, zone, accounts), blocks));
  const strip = $derived(limitStrip(runtime?.list.limits ?? [], now, limitThresholds));
  let trials = $state<GoAccountView[]>([]);
  const subtitle = $derived(limitsSubtitle([...(runtime?.list.limits ?? []), ...(trials.length ? [{ provider: "opencode" }] : [])]));
  let refreshTrials = $state(0);
  const minute = $derived(Math.floor(ticker.second / 60));
  $effect(() => {
    if (!runtime || !goControlsEnabled()) return;
    void minute;
    void refreshTrials;
    const request = new AbortController();
    void getGoAccounts({ signal: request.signal }).then(({ data }) => {
      if (!request.signal.aborted) {
        trials = data.accounts.filter(a => a.lifecycle.mode === 'legacy' && a.evidence === 'trial' && a.windows);
      }
    }).catch(() => {
      if (!request.signal.aborted) trials = [];
    });
    return () => request.abort();
  });
  const refresher = new LimitsRefresh();
  $effect(() => refresher.observe(strip.updatedAt));
  const lifetime = new AbortController();
  const scoped = new SvelteMap<string, { pair: LimitPair; request: AbortController }>();
  const invalidated = new SvelteSet<string>();
  type AcceptsPair = Extract<LimitsHistoryChange, { kind: 'providers' }>['accepts'];
  let offered: AcceptsPair | undefined;
  let offersDuringLoad: AcceptsPair[] | undefined;
  let snapshotSeen = false;
  let stopHistory: (() => void) | undefined;
  let range: ReturnType<typeof historyRange>;
  onDestroy(() => {
    refresher.dispose();
    stopHistory?.();
    lifetime.abort();
    for (const { request } of scoped.values()) request.abort();
    scoped.clear();
  });
  // Пока ждём показания, кнопка остаётся в порядке табуляции и объясняет себя подписью.
  const refreshState = $derived(refresher.pending ? { 'aria-disabled': true } : {});

  function hidePair(key: string) {
    invalidated.add(key);
    scoped.get(key)?.request.abort();
    scoped.delete(key);
    series = series.filter(item => seriesKey(item) !== key);
  }

  async function loadPair(pair: LimitPair) {
    if (!historyProviders.includes(pair.provider) || offered?.(pair) === false) return;
    const key = seriesKey(pair);
    hidePair(key);
    const request = new AbortController();
    scoped.set(key, { pair, request });
    try {
      const { data } = await limitsHistory({ ...pair, ...range, tz: zone }, { signal: request.signal });
      if (!request.signal.aborted) {
        series = [...series, ...data.series.filter(item => seriesKey(item) === key)];
      }
    } catch {
      // После ошибки график остаётся скрытым до следующего авторитетного чтения.
    } finally {
      if (scoped.get(key)?.request === request) scoped.delete(key);
    }
  }

  function historyChanged(change: LimitsHistoryChange) {
    if (change.kind === 'snapshot' || (change.kind === 'invalidated' && change.pair.provider === 'opencode')) {
      trials = [];
      refreshTrials++;
    }
    switch (change.kind) {
      case 'invalidated':
        hidePair(seriesKey(change.pair));
        break;
      case 'ready':
        void loadPair(change.pair);
        break;
      case 'providers':
        offered = change.accepts;
        offersDuringLoad?.push(offered);
        series = series.filter(offered);
        for (const [key, { pair }] of scoped) {
          if (!offered(pair)) hidePair(key);
        }
        break;
      case 'snapshot':
        // Снимок не сообщает, принадлежит ли прежнее имя той же подписке.
        snapshotSeen = true;
        offered = undefined;
        series = [];
        for (const { request } of scoped.values()) request.abort();
        scoped.clear();
        for (const row of runtime?.list.limits ?? []) {
          void loadPair({ provider: row.provider, account: accountOf(row) });
        }
        break;
    }
  }

  async function load() {
    loading = true; error = '';
    try {
      const [rt] = await Promise.all([browserRuntime(), loadConfig()]);
      if (lifetime.signal.aborted) return;
      runtime = rt;
      if (!stopHistory) {
        const date = new Date(clock.serverNow());
        zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
        days = sevenDays(date);
        range = historyRange(date);
        stopHistory = rt.list.onLimitsHistoryChanged(historyChanged);
      }
      const offers = offered ? [offered] : [];
      offersDuringLoad = offers;
      // История, расход и скорость — по всем провайдерам.
      const replies = await Promise.all(historyProviders.map(provider =>
        limitsHistory({ provider, ...range, tz: zone }, { signal: lifetime.signal })));
      if (lifetime.signal.aborted) return;
      if (!snapshotSeen) {
        const fresh = replies.flatMap(r => r.data.series).filter(item =>
          !invalidated.has(seriesKey(item)) && offers.every(accepts => accepts(item)));
        series = [...series, ...fresh];
      }
      usage = replies.flatMap(r => r.data.usage);
      speed = replies.flatMap(r => r.data.speed ?? []);
    } catch (err) {
      if (!lifetime.signal.aborted) error = err instanceof ApiError ? `История недоступна: ${err.message}` : 'История недоступна: нет связи с хабом';
    } finally {
      offersDuringLoad = undefined;
      if (!lifetime.signal.aborted) loading = false;
    }
  }
  onMount(() => { void load(); return ticker.retain(); });
</script>
<main id="main" class="limits-screen" tabindex="-1" data-secondary-ready={!loading ? '' : undefined}>
  <SecondaryHeader title="Лимиты" subtitle={subtitle} />
  <div class="secondary-body"><div class="secondary-content limits">
    <!-- Три вопроса сверху вниз: сколько осталось и когда сброс, как шла неделя, что съело сегодня. -->
    <section class="now" data-region="now">
      <div class="section-head">
        <h2>Сейчас</h2>
        {#if blocks.length}<span class="meta">{strip.updated || 'данных пока нет'}</span>
          <button type="button" class="refresh" class:pending={refresher.pending} aria-label={refresher.pending ? 'Обновляю лимиты' : 'Обновить лимиты'} {...refreshState} onclick={() => { refreshTrials++; refresher.run(strip.updatedAt); }}><Icon name="retry" />{refresher.pending ? 'Обновляю' : 'Обновить'}</button>{/if}
      </div>
      <p class="note status" role="status">{refresher.note}</p>
      {#if catalogWarnings.length && !blocks.some(block => block.provider === 'opencode' && block.catalogWarnings.length)}
        <section class="now-warnings" data-limits-catalog-warnings aria-label="Предупреждения каталога">
          {#each catalogWarnings as warning (warning.key)}
            <p data-catalog-warning>{warning.text} <span>{GO_MISSING_HINT}</span></p>
          {/each}
        </section>
      {/if}
      <!-- Текущие лимиты приходят со снимком списка и видны, даже когда история не загрузилась. -->
      {#if blocks.length}<CurrentLimits {blocks} />{:else if !loading && !trials.length}<p class="empty">Хаб ещё не прислал лимитов</p>{/if}
      {#each trials as account (account.account)}
        {@const poll = goPollSummary(account, now)}
        <article class="trial">
          <h3>OpenCode Go · {account.account}</h3>
          <GoTrialWindows {account} {now} />
          <p class="note">{poll.freshness === 'fresh' ? '' : `${poll.freshnessText} · `}{poll.lastGood ?? poll.evidence}</p>
        </article>
      {/each}
      {#if trials.length}<p class="note">Пробные замеры не участвуют в Авто и не разрешают расход.</p>{/if}
    </section>
    <section class="week" data-region="week">
      <div class="section-head"><h2>История лимитов</h2>{#if !loading && !error}<span class="meta">{fmt.dayRange(days[0], days.at(-1))} · остаток недели на конец дня</span>{/if}</div>
      {#if loading}<p class="note">Загружаю историю лимитов…</p>{:else if error}<p class="error" role="alert">{error}</p><Button onclick={load}>Повторить</Button>
      {:else if charts.length}<UsageChart {charts} thresholds={limitThresholds} />
      {:else}<p class="empty" data-history-empty>Снимков лимитов за эти дни ещё нет</p>{/if}
    </section>
    {#if !loading && !error}
      <div class="today">
        <section class="usage" data-region="usage"><UsageTable {groups} /></section>
        <section class="speed" data-region="speed"><SpeedTable rows={speedRows(speed)} /></section>
      </div>
    {/if}
  </div></div>
</main>
<style>
  .trial { margin-block-start: var(--s4); display: grid; gap: var(--s3); padding: var(--s4); border: var(--hairline) solid var(--line); border-radius: var(--radius-card); overflow-wrap: anywhere; }
  .trial h3 { margin: var(--s0); }
  /* Экран лимитов — сводка, а не текст: колонка шире колонки чтения, шапка расширяется вместе с ней. */
  .limits-screen { --reading-max: calc(var(--index-max) * 4 / 3); }
  .limits { container: limits / inline-size; --limits-column: calc(var(--gauge-width) * 1.75); }
  .limits section { min-width: 0; }
  .section-head { display: flex; flex-wrap: wrap; align-items: center; column-gap: var(--s6); row-gap: var(--s1); margin-block: var(--s10) var(--s4); }
  .now .section-head { margin-top: var(--s4); }
  .section-head h2 { margin: var(--s0); }
  /* На телефоне время показания уходит под заголовок, а кнопка остаётся в его строке. */
  @container limits (max-width: 30rem) {
    .now .section-head .meta { order: 3; flex-basis: 100%; }
  }
  .meta { color: var(--muted); font-size: var(--fs-meta); font-variant-numeric: tabular-nums; }
  /* Кнопка обновления стоит в конце строки заголовка: рядом со временем показания, которое она освежает. */
  .secondary-content .refresh { display: inline-flex; align-items: center; gap: var(--s3); margin-inline-start: auto; padding-inline: var(--s6) var(--s8); font-size: var(--fs-meta); }
  .refresh :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  .refresh.pending { color: var(--muted); cursor: default; }
  .refresh.pending :global(svg) { animation: spin var(--duration-stage-spin) var(--ease-stage-spin) infinite; }
  @keyframes spin { to { transform: rotate(-360deg); } }
  .secondary-content .status { margin-block: var(--s0); }
  .secondary-content .status:not(:empty) { margin-block-end: var(--s4); }
  .now-warnings { display: flex; flex-direction: column; gap: var(--s2); margin-block: var(--s4); color: var(--warning); font-size: var(--fs-sm); }
  .now-warnings p { margin: var(--s0); overflow-wrap: anywhere; }
  .now-warnings span { color: var(--secondary); }
  .empty { margin: var(--s0); padding: var(--s8); background: var(--surface); border-radius: var(--radius-card); color: var(--muted); font-size: var(--fs-meta); }
  /* Сегодняшний расход и скорость: на широком экране рядом, расход шире — в нём больше колонок. */
  .today { display: grid; grid-template-columns: minmax(0, 1fr); column-gap: var(--s12); }
  .today :global(h2) { margin-block: var(--s10) var(--s4); }
  @container limits (min-width: 50rem) {
    .today { grid-template-columns: minmax(0, 2fr) minmax(0, 1fr); }
  }
</style>
