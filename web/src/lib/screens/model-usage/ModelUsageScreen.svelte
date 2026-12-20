<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import { clock } from '#lib/clock.js';
  import { onDestroy } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { styleProperty } from '#lib/ui/style-property.js';
  import SecondaryHeader from '../SecondaryHeader.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';
  import Button from '#lib/ui/Button.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import {
    buildUsageView,
    periodRange,
    type ModelUsagePeriod,
    type ModelUsageRange,
    type ModelUsageReport,
    type ModelUsageSort,
  } from './model.js';
  import '../secondary.css';

  let {
    loadUsage,
    now = () => clock.serverNow(),
  }: {
    loadUsage: (range: ModelUsageRange | undefined, signal: AbortSignal) => Promise<ModelUsageReport>;
    now?: () => number;
  } = $props();

  const sortId = $props.id();
  let period = $state<ModelUsagePeriod>('all');
  let sort = $state<ModelUsageSort>('total');
  let withCache = $state(true);
  let report = $state<ModelUsageReport | null>(null);
  let loading = $state(true);
  let failed = $state(false);
  let summaryExactOpen = $state(false);
  // Set, а не объект: имена моделей «constructor» и «__proto__» не должны читаться как открытые.
  const expanded = new SvelteSet<string>();

  // Ответ старого периода не должен заменить новый: поколение запроса и его отмена.
  let generation = 0;
  let controller: AbortController | null = null;

  const view = $derived(report ? buildUsageView(report, { withCache, sort }) : null);
  // Сводка округлена в компактную запись — точные итоги показываются раскрытием, не только для читалки.
  const summaryRounded = $derived(
    view !== null &&
      (view.summary.input !== view.exactTotals.input ||
        view.summary.output !== view.exactTotals.output ||
        view.summary.total !== view.exactTotals.total),
  );

  async function load(): Promise<void> {
    generation += 1;
    const mine = generation;
    controller?.abort();
    controller = new AbortController();
    loading = true;
    failed = false;
    report = null;
    summaryExactOpen = false;
    expanded.clear();
    try {
      const range = periodRange(period, now());
      const data = await loadUsage(range, controller.signal);
      if (mine !== generation) return;
      // Битый или неполный ответ хаба — ошибка загрузки, а не молчаливые нули на экране.
      buildUsageView(data, { withCache: true, sort: 'total' });
      report = data;
    } catch {
      if (mine !== generation) return;
      failed = true;
    } finally {
      if (mine === generation) loading = false;
    }
  }

  // Смена периода перезапускает эффект ниже чтением period внутри load().
  function selectPeriod(value: string): void {
    period = value as ModelUsagePeriod;
  }

  function toggleRow(model: string): void {
    if (expanded.has(model)) expanded.delete(model);
    else expanded.add(model);
  }

  onDestroy(() => {
    generation += 1;
    controller?.abort();
  });

  $effect(() => {
    void load();
  });
</script>

<main id="main" class="model-usage-screen" tabindex="-1" aria-busy={loading}>
  <SecondaryHeader title="Использование моделей" />
  <div class="secondary-body">
    <div class="secondary-content model-usage">
      <div class="controls">
        <Segmented
          name="model-usage-period"
          label="Период"
          value={period}
          options={[
            { value: 'today', label: 'Сегодня' },
            { value: '7d', label: '7 дней' },
            { value: '30d', label: '30 дней' },
            { value: 'all', label: 'Всё время' },
          ]}
          onchange={selectPeriod}
        />
      </div>

      {#if loading}
        <p class="note loading-note" role="status">Загружаю использование моделей…</p>
      {:else if failed || !view}
        <p class="error" role="alert">Не удалось загрузить использование моделей</p>
        <p><Button onclick={() => void load()}>Повторить</Button></p>
      {:else if view.rows.length === 0}
        {#if period === 'all'}
          <p class="empty">За всё время сохранённого расхода ещё нет</p>
        {:else}
          <p class="empty">За этот период расхода ещё нет</p>
        {/if}
      {:else}
        <section class="summary" aria-label="Итоги за период">
          <div class="sum-grid">
            <div class="sum-cap">
              <span class="sum-cap-title">Итоги</span>
              <span class="sum-total">
                Всего токенов: {view.summary.total} · {view.modelCount} {fmt.plural(view.modelCount, ['модель', 'модели', 'моделей'])}
              </span>
            </div>
            <div class="sum-values">
              <div class="sum-pair">
                <span class="sum-label lab-in">Вход</span>
                <span class="sum-value val-in" aria-hidden="true">{view.summary.input}</span>
                <span class="sr-only">Вход, точно: {view.exactTotals.input} токенов.</span>
              </div>
              <div class="sum-pair">
                <span class="sum-label lab-out">Выход</span>
                <span class="sum-value val-out" aria-hidden="true">{view.summary.output}</span>
                <span class="sr-only">Выход, точно: {view.exactTotals.output} токенов.</span>
              </div>
            </div>
          </div>
          {#if summaryRounded}
            <button
              type="button"
              class="summary-exact-toggle"
              data-summary-exact-toggle
              aria-expanded={summaryExactOpen}
              aria-controls="model-usage-summary-exact"
              onclick={() => (summaryExactOpen = !summaryExactOpen)}
            >
              Точные значения
              <span class="summary-exact-chev" class:open={summaryExactOpen} aria-hidden="true"><Icon name="down" /></span>
            </button>
            {#if summaryExactOpen}
              <dl class="summary-exact" id="model-usage-summary-exact" data-summary-exact>
                <div><dt>Вход{withCache ? ' (с кэшем)' : ''}</dt><dd>{view.exactTotals.input}</dd></div>
                <div><dt>Выход</dt><dd>{view.exactTotals.output}</dd></div>
                <div><dt>Всего</dt><dd>{view.exactTotals.total}</dd></div>
              </dl>
            {/if}
          {/if}
        </section>

        <div class="controls-row">
          <span class="sort-wrap">
            <label class="sr-only" for={sortId}>Сортировка</label>
            <select
              id={sortId}
              class="sort-select"
              aria-label="Сортировка"
              value={sort}
              onchange={(event) => (sort = event.currentTarget.value as ModelUsageSort)}
            >
              <option value="total">По сумме</option>
              <option value="input">По входу</option>
              <option value="output">По выходу</option>
            </select>
            <span class="sort-chev" aria-hidden="true"><Icon name="down" /></span>
          </span>
          <Toggle label="С кэшем" bind:checked={withCache} />
          <span class="sr-only">С кэшем: чтение и запись кэша входят во вход; без него во входе только входные токены.</span>
        </div>

        <div class="colhead" aria-hidden="true">
          <span class="head-model">Модель</span>
          <span class="head-in">Вход</span>
          <span class="head-out">Выход</span>
        </div>

        <ol class="rating" aria-label="Модели по убыванию выбранной меры">
          {#each view.rows as row, index (row.model)}
            <li data-model-row={row.model}>
              <button
                type="button"
                class="rowhead"
                data-row-head={row.model}
                aria-expanded={expanded.has(row.model)}
                aria-controls={`model-usage-detail-${index}`}
                onclick={() => toggleRow(row.model)}
              >
                <span class="rank" aria-hidden="true">{index + 1}</span>
                <span class="name">
                  <span class="name-line">
                    <span class="model-name">{row.label}</span>
                    {#if row.providerHint}<span class="provider-hint">{row.providerHint}</span>{/if}
                  </span>
                  <span class="track" aria-hidden="true">
                    <span
                      class="track-fill"
                      class:input-track={sort !== 'output'}
                      class:output-track={sort === 'output'}
                      use:styleProperty={{ name: '--share', value: `${row.share}` }}
                    ></span>
                  </span>
                </span>
                <span class="metric metric-in">
                  <span class="num" aria-hidden="true">{row.compact.input}</span>
                  <span class="sr-only">Вход {row.exact.input}</span>
                </span>
                <span class="metric metric-out">
                  <span class="num" aria-hidden="true">{row.compact.output}</span>
                  <span class="sr-only">Выход {row.exact.output}</span>
                </span>
                <span class="chev" class:open={expanded.has(row.model)} aria-hidden="true"><Icon name="down" /></span>
              </button>
              {#if expanded.has(row.model)}
                <div class="detail" id={`model-usage-detail-${index}`} data-detail-for={row.model}>
                  <dl>
                    <div><dt>Вход без кэша</dt><dd>{row.exact.inputRaw}</dd></div>
                    <div><dt>Чтение кэша</dt><dd>{row.exact.cacheRead}</dd></div>
                    <div><dt>Запись в кэш</dt><dd>{row.exact.cacheWrite}</dd></div>
                    <div><dt>Выход</dt><dd>{row.exact.output}</dd></div>
                  </dl>
                  <p class="cache-note">Вход с кэшем — это вход без кэша плюс чтение и запись кэша.</p>
                  <p class="full-id">
                    <span>Полный id</span>
                    <code>{row.model || 'не записан'}</code>
                  </p>
                </div>
              {/if}
            </li>
          {/each}
        </ol>
      {/if}

      {#if !loading && !failed && view}
        <div class="coverage">
          {#if period === 'all'}
            <p class="note">По сохранённым данным. Расход ранее окончательно удалённых основных чатов восстановить нельзя.</p>
            {#if view.hasUndated}
              <p class="note">Часть расхода сохранена без точной даты и уже включена в итоги выше.</p>
            {/if}
          {:else if view.hasUndated}
            <p class="note">Есть сохранённый расход без даты — он виден только в периоде «Всё время».</p>
          {/if}
          {#if view.rows.length > 0}
            <p class="note">Полоска сравнивает строки по выбранной мере с лидером и не является долей квоты.</p>
          {/if}
        </div>
      {/if}
    </div>
  </div>
</main>

<style>
  .model-usage-screen { --reading-max: calc(var(--index-max) * 4 / 3); }
  .model-usage {
    container: model-usage / inline-size;
    min-width: 0;
    --mu-rank: calc(var(--s8) * 1.75);
    --mu-num: calc(var(--s8) * 7);
    --mu-chev: calc(var(--s8) * 1.25);
  }
  .controls { margin-block-end: var(--s6); }

  .colhead, .rating .rowhead {
    display: grid;
    grid-template-columns: var(--mu-rank) minmax(0, 1fr) var(--mu-num) var(--mu-num) var(--mu-chev);
    column-gap: var(--s4);
    min-width: 0;
  }
  .summary { padding-block: var(--s4) var(--s6); border-block-end: var(--hairline) solid var(--control-line); }
  /* Итоги не привязаны к дорожкам рейтинга: пара подпись–значение переносится целиком. */
  .sum-grid { display: flex; flex-wrap: wrap; align-items: flex-end; gap: var(--s4) var(--s8); min-width: 0; padding-inline: var(--s2); }
  .sum-cap { flex: 1 1 calc(var(--s8) * 12); display: flex; flex-direction: column; gap: var(--s1); min-width: 0; align-self: center; }
  .sum-values { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: var(--s4) var(--s6); min-width: 0; max-width: 100%; margin-inline-start: auto; }
  .sum-pair { display: flex; flex-direction: column; align-items: flex-end; gap: var(--s1); min-width: 0; max-width: 100%; }
  .sum-cap-title { color: var(--muted); font-size: var(--fs-sm); font-weight: var(--weight-medium); }
  .sum-total { color: var(--muted); font-size: var(--fs-meta); font-variant-numeric: tabular-nums; overflow-wrap: break-word; }
  .sum-label { font-size: var(--fs-sm); font-weight: var(--weight-medium); text-align: right; white-space: nowrap; }
  .lab-in { color: var(--accent-link); }
  .lab-out { color: var(--chart-secondary); }
  .sum-value { font-size: clamp(var(--fs-meta), 4.8cqw, var(--fs-heading)); font-weight: var(--weight-semibold); line-height: var(--lh-tight); font-variant-numeric: tabular-nums; text-align: right; white-space: nowrap; }

  .summary-exact-toggle { display: inline-flex; align-items: center; gap: var(--s2); min-height: var(--target); margin-block-start: var(--s2); padding: var(--s2) var(--s4); border: 0; border-radius: var(--radius-pill); background: transparent; color: var(--accent-link); font-size: var(--fs-meta); font-weight: var(--weight-medium); white-space: nowrap; cursor: pointer; }
  .summary-exact-toggle:hover { background: var(--hover); }
  .summary-exact-toggle:focus-visible { outline: var(--focus-width) solid var(--accent); }
  .summary-exact-chev { display: inline-flex; color: var(--muted); }
  .summary-exact-chev.open { transform: rotate(180deg); }
  .summary-exact { margin: var(--s2) 0 0; display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: var(--s4) var(--s8); }
  .summary-exact dt { color: var(--muted); font-size: var(--fs-sm); }
  .summary-exact dd { margin: 0; font-variant-numeric: tabular-nums; overflow-wrap: break-word; }

  .controls-row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--s2) var(--s8); padding-block: var(--s4); }
  .sort-wrap { position: relative; display: inline-flex; min-width: 0; }
  .sort-select { appearance: none; min-height: var(--target); padding: var(--s4) var(--s12) var(--s4) var(--s8); border: 0; border-radius: var(--radius-pill); background: var(--raised); color: var(--text); font-size: var(--fs-meta); white-space: nowrap; cursor: pointer; }
  .sort-select:focus-visible { outline: var(--focus-width) solid var(--accent); }
  .sort-chev { position: absolute; top: 50%; right: var(--s6); translate: 0 -50%; color: var(--secondary); pointer-events: none; display: flex; }

  .colhead { grid-template-areas: "model model in out ."; padding: var(--s2); color: var(--muted); font-size: var(--fs-sm); }
  .head-model { grid-area: model; }
  .head-in { grid-area: in; text-align: right; }
  .head-out { grid-area: out; text-align: right; }

  /* Рейтинг — цельный список с разделителями, не стопка карточек. */
  .rating { list-style: none; margin: 0; padding: 0; }
  .rating li { border-block-start: var(--hairline) solid var(--control-line); min-width: 0; }
  /* Правила кнопок secondary.css специфичнее одиночного класса: строка рейтинга описывается через .rating. */
  .rating .rowhead {
    grid-template-areas: "rank name name name chev" "rank in in out chev";
    row-gap: var(--s2);
    align-items: start;
    width: 100%;
    min-height: var(--target);
    padding: var(--s4) var(--s2);
    border: 0;
    border-radius: 0;
    background: transparent;
    color: var(--text);
    text-align: left;
    white-space: normal;
    cursor: pointer;
    font-size: var(--fs-body);
  }
  .rating .rowhead:hover { background: var(--hover); }
  .rating .rowhead:active { background: var(--selected); }
  .rating .rowhead:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: calc(-1 * var(--focus-width)); }
  .rank { grid-area: rank; color: var(--muted); font-variant-numeric: tabular-nums; padding-block-start: var(--s1); }
  .name { grid-area: name; display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .name-line { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s4); min-width: 0; }
  .model-name { font-weight: var(--weight-semibold); min-width: 0; overflow-wrap: anywhere; }
  .provider-hint { color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  /* Полоска выбранной меры от лидера под именем: ноль — пустая дорожка без точки. */
  .track { display: flex; height: var(--s1); background: var(--raised); overflow: hidden; white-space: nowrap; border-radius: var(--radius-pill); }
  .track-fill { width: calc(var(--share) * 100%); height: 100%; white-space: nowrap; border-radius: var(--radius-pill); }
  .input-track { background: var(--accent); }
  .output-track { background: var(--chart-secondary); }
  .metric { min-width: 0; text-align: right; font-variant-numeric: tabular-nums; }
  .metric-in { grid-area: in; }
  .metric-out { grid-area: out; }
  .metric .num { display: block; font-size: clamp(var(--fs-meta), 4.2cqw, var(--fs-title)); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .chev { grid-area: chev; justify-self: end; color: var(--muted); display: flex; padding-block-start: var(--s1); }
  .chev.open { transform: rotate(180deg); }

  .detail { padding: var(--s2) var(--s4) var(--s8); background: var(--surface); border-radius: 0 0 var(--radius-sm) var(--radius-sm); }
  .detail dl { margin: 0; display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: var(--s4) var(--s8); }
  .detail dt { color: var(--muted); font-size: var(--fs-sm); }
  .detail dd { margin: 0; font-variant-numeric: tabular-nums; overflow-wrap: break-word; }
  .cache-note { margin: var(--s6) 0 0; color: var(--muted); font-size: var(--fs-sm); }
  .full-id { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s4) 0 0; color: var(--muted); font-size: var(--fs-sm); }
  .full-id code { font-family: var(--font-mono); font-size: var(--fs-meta); color: var(--text); overflow-wrap: anywhere; }

  .loading-note { padding-block: var(--s10); }
  .empty { margin: 0; padding: var(--s8); color: var(--muted); font-size: var(--fs-meta); }
  .coverage { padding-block-start: var(--s6); }

  /* Широкий экран: имя и числа в один ряд на тех же дорожках. */
  @container model-usage (min-width: 40rem) {
    .model-usage { --mu-num: calc(var(--s8) * 10); }
    .colhead { grid-template-areas: "rank model in out chev"; align-items: center; }
    .rating .rowhead { grid-template-areas: "rank name in out chev"; align-items: center; }
    .detail { margin-inline-start: calc(var(--mu-rank) + var(--s4)); }
  }
</style>
