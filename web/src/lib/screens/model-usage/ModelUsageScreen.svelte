<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import { clock } from '#lib/clock.js';
  import { styleProperty } from '#lib/ui/style-property.js';
  import SecondaryHeader from '../SecondaryHeader.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';
  import Button from '#lib/ui/Button.svelte';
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

  let period = $state<ModelUsagePeriod>('all');
  let sort = $state<ModelUsageSort>('total');
  let withCache = $state(true);
  let report = $state<ModelUsageReport | null>(null);
  let loading = $state(true);
  let failed = $state(false);
  let expanded = $state<Record<string, boolean>>({});

  // Ответ старого периода не должен заменить новый: поколение запроса и его отмена.
  let generation = 0;
  let controller: AbortController | null = null;

  const view = $derived(report ? buildUsageView(report, { withCache, sort }) : null);

  async function load(): Promise<void> {
    generation += 1;
    const mine = generation;
    controller?.abort();
    controller = new AbortController();
    loading = true;
    failed = false;
    report = null;
    expanded = {};
    try {
      const range = periodRange(period, now());
      const data = await loadUsage(range, controller.signal);
      if (mine !== generation) return;
      // Битый счётчик хаба — ошибка загрузки, а не молчаливые нули на экране.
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
    expanded = { ...expanded, [model]: !expanded[model] };
  }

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
        <p class="empty">Сохранённых данных о расходе ещё нет</p>
      {:else}
        <section class="summary" aria-label="Итоги за период">
          <div class="sum-metric in">
            <span class="sum-label">Вход</span>
            <span class="sum-value">{view.exactTotals.input}</span>
          </div>
          <div class="sum-metric out">
            <span class="sum-label">Выход</span>
            <span class="sum-value">{view.exactTotals.output}</span>
          </div>
          <p class="sum-total">
            Всего {view.exactTotals.total} токенов · {view.modelCount} {fmt.plural(view.modelCount, ['модель', 'модели', 'моделей'])}
          </p>
        </section>

        <div class="toggles">
          <Toggle
            label="С кэшем"
            hint={withCache ? 'чтение и запись кэша во входе' : 'только вход без кэша'}
            bind:checked={withCache}
          />
          <div class="sort-control">
            <Segmented
              name="model-usage-sort"
              label="Сортировка"
              value={sort}
              options={[
                { value: 'total', label: 'Сумма' },
                { value: 'input', label: 'Вход' },
                { value: 'output', label: 'Выход' },
              ]}
              onchange={(value) => (sort = value as ModelUsageSort)}
            />
          </div>
        </div>

        <ol class="rating" aria-label="Модели по убыванию выбранной меры">
          {#each view.rows as row, index (row.model)}
            <li data-model-row={row.model}>
              <button
                type="button"
                class="rowhead"
                data-row-head={row.model}
                aria-expanded={Boolean(expanded[row.model])}
                aria-controls={`model-usage-detail-${index}`}
                onclick={() => toggleRow(row.model)}
              >
                <span class="rank" aria-hidden="true">{index + 1}</span>
                <span class="name">
                  <span class="model-name">{row.label}</span>
                  {#if row.providerHint}<span class="provider-hint">{row.providerHint}</span>{/if}
                </span>
                <span class="metric">
                  <small>Вход</small>
                  <span class="num" aria-hidden="true">{row.compact.input}</span>
                  <span class="sr-only">Вход {row.exact.input}</span>
                </span>
                <span class="metric">
                  <small>Выход</small>
                  <span class="num" aria-hidden="true">{row.compact.output}</span>
                  <span class="sr-only">Выход {row.exact.output}</span>
                </span>
                <span class="track" aria-hidden="true">
                  <span
                    class="track-fill"
                    class:input-track={sort !== 'output'}
                    class:output-track={sort === 'output'}
                    use:styleProperty={{ name: '--share', value: `${row.share}` }}
                  ></span>
                </span>
              </button>
              {#if expanded[row.model]}
                <div class="detail" id={`model-usage-detail-${index}`} data-detail-for={row.model}>
                  <dl>
                    <div><dt>Вход без кэша</dt><dd>{row.exact.inputRaw}</dd></div>
                    <div><dt>Чтение кэша</dt><dd>{row.exact.cacheRead}</dd></div>
                    <div><dt>Запись в кэш</dt><dd>{row.exact.cacheWrite}</dd></div>
                    <div><dt>Выход</dt><dd>{row.exact.output}</dd></div>
                  </dl>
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
  .model-usage { container: model-usage / inline-size; min-width: 0; }
  .controls { margin-block-end: var(--s8); }

  /* Сводка одной строкой без плашек: вход и выход — двумя равными колонками, сумма тише ниже. */
  .summary { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); column-gap: var(--s8); padding-block: var(--s6) var(--s4); border-block-end: var(--hairline) solid var(--control-line); }
  .sum-metric { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .sum-metric.out { align-items: flex-end; text-align: right; }
  .sum-label { color: var(--muted); font-size: var(--fs-sm); font-weight: var(--weight-medium); }
  .sum-metric.in .sum-label { color: var(--accent-link); }
  .sum-metric.out .sum-label { color: var(--chart-secondary); }
  /* Точное число в телефоне не влезает в одну строку: переносится между группами разрядов. */
  .sum-value { font-size: clamp(var(--fs-title), 5cqw, var(--fs-heading)); font-weight: var(--weight-semibold); line-height: var(--lh-tight); font-variant-numeric: tabular-nums; overflow-wrap: break-word; }
  .sum-total { grid-column: 1 / -1; margin: var(--s3) 0 0; color: var(--muted); font-size: var(--fs-meta); font-variant-numeric: tabular-nums; }

  .toggles { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: var(--s4) var(--s10); padding-block: var(--s6); }
  .sort-control { flex: 1 1 calc(var(--gauge-width) * 2); min-width: 0; max-width: calc(var(--gauge-width) * 3.5); }

  /* Рейтинг — цельный список с разделителями, не стопка карточек. */
  .rating { list-style: none; margin: 0; padding: 0; }
  .rating li { border-block-start: var(--hairline) solid var(--control-line); min-width: 0; }
  .rating li:first-child { border-block-start: 0; }
  /* Правила кнопок secondary.css специфичнее одиночного класса: строка рейтинга описывается через .rating. */
  .rating .rowhead {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
    column-gap: var(--s8);
    width: 100%;
    min-height: var(--target);
    padding: var(--s6) var(--s2);
    border: 0;
    border-radius: 0;
    background: transparent;
    color: var(--text);
    text-align: left;
    white-space: normal;
    cursor: pointer;
    font-size: var(--fs-body);
    min-width: 0;
  }
  .rating .rowhead:hover { background: var(--hover); }
  .rating .rowhead:active { background: var(--selected); }
  .rating .rowhead:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: calc(-1 * var(--focus-width)); }
  .rank { display: none; }
  .name { grid-column: 1 / -1; display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s4); min-width: 0; padding-block-end: var(--s2); }
  .model-name { font-weight: var(--weight-semibold); min-width: 0; overflow-wrap: anywhere; }
  .provider-hint { color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .metric { display: flex; flex-direction: column; min-width: 0; font-variant-numeric: tabular-nums; }
  .metric small { color: var(--muted); font-size: var(--fs-sm); }
  .metric .num { font-size: var(--fs-title); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .metric:last-of-type { text-align: right; align-items: flex-end; }
  /* Полоска выбранной меры от лидера: тонкая, цвет не несёт значения без подписи над столбцами. */
  .track { grid-column: 1 / -1; display: flex; margin-block-start: var(--s4); height: var(--s2); background: var(--raised); overflow: hidden; white-space: nowrap; border-radius: var(--radius-pill); }
  .track-fill { width: calc(var(--share) * 100%); min-width: var(--s1); height: 100%; white-space: nowrap; border-radius: var(--radius-pill); }
  .input-track { background: var(--accent); }
  .output-track { background: var(--chart-secondary); }

  .detail { padding: var(--s2) var(--s4) var(--s8); background: var(--surface); border-radius: 0 0 var(--radius-sm) var(--radius-sm); }
  .detail dl { margin: 0; display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: var(--s4) var(--s8); }
  .detail dt { color: var(--muted); font-size: var(--fs-sm); }
  .detail dd { margin: 0; font-variant-numeric: tabular-nums; overflow-wrap: break-word; }
  .full-id { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s6) 0 0; color: var(--muted); font-size: var(--fs-sm); }
  .full-id code { font-family: var(--font-mono); font-size: var(--fs-meta); color: var(--text); overflow-wrap: anywhere; }

  .loading-note { padding-block: var(--s10); }
  .empty { margin: 0; padding: var(--s8); color: var(--muted); font-size: var(--fs-meta); }
  .coverage { padding-block-start: var(--s6); }

  /* Широкий экран: имя и числа в один ряд, подписи столбцов над числами остаются. */
  @container model-usage (min-width: 40rem) {
    .rating .rowhead { grid-template-columns: var(--s10) minmax(0, 1.6fr) minmax(0, 1fr) minmax(0, 1fr); align-items: baseline; column-gap: var(--s8); }
    .rank { display: block; grid-column: 1; color: var(--muted); font-variant-numeric: tabular-nums; }
    .name { grid-column: 2; padding-block-end: 0; }
    .track { grid-column: 2 / -1; }
    .detail { margin-inline-start: calc(var(--s10) + var(--s8)); }
  }
</style>
