<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import { benchmarkErrorText, errorText } from '#lib/api/errors.js';
  import { benchmarkLine, BENCHMARK_SOURCE, BENCHMARK_SOURCE_URL, groupModels, recentModels, rememberModel, searchModels, type ModelOption } from './picker.js';
  import { benchmarkRefresh, benchmarkService, benchmarkUpdated, type BenchmarkStatus } from './benchmarks.js';

  // Лист длинного списка моделей грузится куском при первом открытии: поиск, группы и недавние
  // нужны только внутри него, а не во входном маршруте.
  let {
    label,
    harness,
    choices,
    current,
    onchoose,
    onclose
  }: {
    label: string;
    /** Недавние модели запоминаются отдельно для каждого харнесса. */
    harness: string;
    choices: ModelOption[];
    current: string;
    onchoose: (value: string) => void;
    onclose: () => void;
  } = $props();

  const uid = $props.id();
  let query = $state('');
  // Лист монтируется заново на каждое открытие: недавние читаются один раз при открытии.
  let recent = $state<ModelOption[]>(untrack(() => recentModels(harness, choices)));
  // Статус справочных данных: без службы (в тестах) кнопки нет, как и в старом хабе.
  let benchmark = $state<BenchmarkStatus | null>(null);
  let busy = $state(false);
  let failure = $state('');
  const refresh = $derived(benchmarkRefresh(benchmark));
  const updated = $derived(benchmarkUpdated(benchmark));
  // Недоступная кнопка остаётся в фокусе и читается вместе с причиной.
  const inert = $derived(refresh.disabled || busy ? { 'aria-disabled': true } : {});

  onMount(() => {
    const service = benchmarkService();
    if (service) void load(service);
  });

  async function load(service = benchmarkService()) {
    if (!service) return;
    try {
      benchmark = await service.status();
    } catch {
      // Статус не пришёл: строки и кнопки просто нет.
      benchmark = null;
    }
  }

  async function refreshNow() {
    const service = benchmarkService();
    if (!service || busy || refresh.disabled) return;
    busy = true;
    failure = '';
    try {
      const next = await service.refresh();
      benchmark = next;
      if (next.last_error) failure = 'Не удалось обновить данные Artificial Analysis';
      // Новые числа уже на хабе: перечитываем снимок машин, а не ждём события.
      service.reload?.();
    } catch (error) {
      failure = benchmarkErrorText(error) ?? errorText(error, 'Не удалось обновить данные');
      void load(service);
    } finally {
      busy = false;
    }
  }

  const found = $derived(searchModels(choices, query));
  const sections = $derived([
    ...(query.trim() === '' && recent.length > 0 ? [{ key: 'recent', heading: 'Недавние', items: recent }] : []),
    ...groupModels(found, current).map((group) => ({
      key: `provider:${group.provider}${group.vendor ? `:vendor:${group.vendor}` : ''}`,
      heading: group.provider ? `${group.provider}${group.vendor ? ` · ${group.vendor}` : ''}` : '',
      items: group.items
    }))
  ]);

  function choose(next: string) {
    rememberModel(harness, next);
    onchoose(next);
  }

  function keydown(event: KeyboardEvent) {
    // Лист может стоять внутри формы настроек: Enter в поиске не должен её сохранять.
    if (event.key === 'Enter') event.preventDefault();
    // Иначе первый Escape в непустом поле поиска только очищает его.
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      onclose();
    }
  }
</script>

<Sheet open title={label} routeKey={`model-picker-${uid}`} {onclose}>
  <div class="sheet">
    <div class="head">
      <input type="search" class="search" aria-label="Поиск модели" placeholder="Поиск" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="search" data-sheet-focus bind:value={query} onkeydown={keydown} />
    </div>
    {#each sections as section (section.key)}
      <section aria-label={section.heading || label}>
        {#if section.heading}<h3>{section.heading}</h3>{/if}
        <ul>
          {#each section.items as item (item.value)}
            <li>
              <button type="button" class="option" data-model={item.value} aria-current={item.value === current ? 'true' : undefined} onclick={() => choose(item.value)}>
                <span class="text">
                  <span class="name">{item.label}</span>
                  {#if benchmarkLine(item.benchmarks)}<span class="bench">{benchmarkLine(item.benchmarks)}</span>{/if}
                </span>
                {#if item.free === true}<span class="free">бесплатно</span>{/if}
              </button>
            </li>
          {/each}
        </ul>
      </section>
    {/each}
    {#if found.length === 0}<p class="empty" role="status">Ничего не нашлось</p>{/if}
    {#if choices.some((item) => benchmarkLine(item.benchmarks))}
      <p class="source"><a href={BENCHMARK_SOURCE_URL} target="_blank" rel="external noopener noreferrer">{BENCHMARK_SOURCE}</a></p>
    {/if}
    {#if refresh.visible}
      <div class="refresh">
        {#if updated}<span class="updated">{updated}</span>{/if}
        <button type="button" class="inline" {...inert} onclick={refreshNow}>
          {busy ? 'Обновляю…' : 'Обновить'}
        </button>
      </div>
      {#if refresh.reason}<p class="reason">{refresh.reason}</p>{/if}
    {/if}
    {#if failure}<p class="reason" role="status">{failure}</p>{/if}
  </div>
</Sheet>

<style>
  /* Высота не зависит от числа найденного: иначе поле поиска прыгало бы под пальцем. */
  .sheet { min-height: calc(var(--sheet-max) - var(--target) * 2); }
  /* Подложка закрывает и полосу растворения тела листа: иначе строки видны над полем поиска. */
  .head { position: sticky; top: calc(-1 * var(--s6)); z-index: 1; margin-top: calc(-1 * var(--s6)); padding-block: var(--s6) var(--s2); background: var(--surface); }
  .search { display: block; width: 100%; min-height: var(--target); padding: var(--s5) var(--s8); border: 0; border-radius: var(--radius-pill); background: var(--raised); font-size: var(--fs-input); color: inherit; white-space: nowrap; }
  h3 { margin: var(--s8) var(--s5) var(--s3); color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  ul { list-style: none; margin: var(--s0); padding: var(--s0); }
  section:not(:has(h3)) { margin-top: var(--s4); }
  .option { display: flex; align-items: center; gap: var(--s5); width: 100%; min-height: var(--target); padding: var(--s2) var(--s5); border: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--text); font-size: var(--fs-body); text-align: left; }
  @media (hover: hover) and (pointer: fine) { .option:hover { background: var(--popover-hover); } }
  .option[aria-current='true'] { background: var(--selected); color: var(--accent-link); font-weight: var(--weight-medium); }
  .text { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: var(--s1); }
  .name { overflow-wrap: anywhere; }
  .bench { color: var(--muted); font-size: var(--fs-sm); }
  .source { margin: var(--s6) var(--s5) 0; color: var(--muted); font-size: var(--fs-sm); text-align: center; }
  .source a { color: inherit; }
  .refresh { display: flex; align-items: center; justify-content: center; gap: var(--s3); margin-top: var(--s2); }
  .updated { color: var(--muted); font-size: var(--fs-sm); }
  .inline { min-height: var(--target); padding-inline: var(--s2); border: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-meta); white-space: nowrap; }
  .inline[aria-disabled='true'] { color: var(--muted); }
  .reason { margin: var(--s1) var(--s5) 0; color: var(--muted); font-size: var(--fs-sm); text-align: center; }
  .free { flex: none; color: var(--muted); font-size: var(--fs-sm); }
  .empty { color: var(--muted); text-align: center; }
</style>
