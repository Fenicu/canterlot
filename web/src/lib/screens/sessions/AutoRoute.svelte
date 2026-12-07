<script lang="ts">
  // «Авто» новой сессии: тип задачи, уровень и выбор, который политика сделала бы сейчас.
  import { getRoutingPolicy, previewRouting } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import { effortLabel } from '#lib/format/labels.js';
  import { chosenText, pairName, type Considered, type ModelTitles, type RouteDecision, asDecision } from '#lib/routing/decision.js';
  import { reasonText, verdictLabel } from '#lib/routing/reasons.js';
  import Select from '#lib/ui/Select.svelte';
  import { untrack } from 'svelte';
  import { LEVELS } from '../settings/routingPolicy.js';
  import { routeRefusalText } from './routeRefusal';

  let {
    machineId,
    workdir,
    permission,
    revision = null,
    refresh = 0,
    titles,
    taskType = $bindable(''),
    level = $bindable('medium')
  }: {
    machineId: string;
    workdir: string;
    permission: string;
    /** Ревизия политики из списка: после правки типы и выбор читаются заново. */
    revision?: number | null;
    /** Растёт после отказа создания: выбор проверяется ещё раз. */
    refresh?: number;
    titles?: ModelTitles;
    taskType?: string;
    level?: string;
  } = $props();

  /** Набор пути не должен слать запрос на каждую букву. */
  const DEBOUNCE_MS = 300;

  type Result =
    | { kind: 'chosen'; decision: RouteDecision; violations: string[] }
    | { kind: 'refused'; candidates: Considered[] }
    | { kind: 'error'; text: string };

  let types = $state<{ key: string; title: string }[]>([]);
  let typesError = $state('');
  let result = $state<Result | null>(null);

  const typeOptions = $derived(types.map((item) => ({ value: item.key, label: item.title })));
  const levelOptions = LEVELS.map((value) => ({ value, label: effortLabel(value) }));

  $effect(() => {
    void revision;
    // Тот же список, что отдаёт route_preview: сохранённая политика, иначе встроенная, по ключам.
    getRoutingPolicy()
      .then((answer) => {
        const policy = (answer.data.policy ?? answer.data.builtin) as { task_types?: Record<string, { title?: string }> } | null;
        types = Object.entries(policy?.task_types ?? {})
          .map(([key, task]) => ({ key, title: task.title || key }))
          .sort((a, b) => (a.key < b.key ? -1 : 1));
        typesError = '';
        if (!types.some((item) => item.key === untrack(() => taskType))) taskType = types[0]?.key ?? '';
      })
      .catch((err) => {
        typesError = errorText(err, 'Не удалось загрузить типы задач');
      });
  });

  $effect(() => {
    void revision;
    void refresh;
    const path = workdir.trim();
    const body = { task_type: taskType, level, workdir: path || null, machine_id: machineId, permission_mode: permission || null };
    result = null;
    if (!body.machine_id || !body.task_type) return;
    // Ответ на прежний ввод, пришедший позже, не должен занять место нового.
    let current = true;
    const timer = setTimeout(async () => {
      try {
        const answer = await previewRouting(body);
        const decision = asDecision(answer.data.decision);
        const guard = answer.data.guard as { blocked?: boolean; violations?: string[] };
        if (current && decision) result = { kind: 'chosen', decision, violations: guard.blocked ? (guard.violations ?? []) : [] };
      } catch (err) {
        if (!current) return;
        if (err instanceof ApiError && err.code === 'no_executor_available') {
          result = { kind: 'refused', candidates: (err.details as { candidates?: Considered[] } | undefined)?.candidates ?? [] };
        } else result = { kind: 'error', text: routeRefusalText(err, titles, 'Не удалось проверить маршрут') };
      }
    }, DEBOUNCE_MS);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  });
</script>

{#snippet candidates(list: Considered[])}
  {#if list.length > 0}
    <details>
      <summary>почему</summary>
      <ol>
        {#each list as entry, index (index)}
          <li data-verdict={entry.verdict}>
            <span>{pairName(entry.harness, entry.model, titles)}</span>
            <span class="verdict">{verdictLabel(entry.verdict)}</span>
            {#if entry.reason}<span class="why">{reasonText(entry.reason)}</span>{/if}
          </li>
        {/each}
      </ol>
    </details>
  {/if}
{/snippet}

<Select label="Тип задачи" options={typeOptions} bind:value={taskType} disabled={types.length === 0} error={typesError || undefined} />
<Select label="Уровень" options={levelOptions} bind:value={level} />
<div class="preview" data-role="auto-preview" aria-live="polite">
  {#if !machineId}
    <p class="muted">Выберите машину, чтобы увидеть исполнителя</p>
  {:else if result?.kind === 'chosen'}
    <p><span class="muted">Сейчас выберет</span> <strong>{chosenText(result.decision, titles)}</strong></p>
    {#if result.violations.length > 0}
      <p class="warning">Машине не хватает ресурсов, сессия сейчас не создастся: {result.violations.map((item) => reasonText(item)).join('; ')}</p>
    {/if}
    {@render candidates(result.decision.considered)}
  {:else if result?.kind === 'refused'}
    <p class="warning">Сейчас ни один исполнитель не подходит</p>
    {@render candidates(result.candidates)}
  {:else if result?.kind === 'error'}
    <p class="warning">{result.text}</p>
  {:else}
    <p class="muted">Подбираю исполнителя…</p>
  {/if}
</div>

<style>
  .preview { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s4) var(--s6); border-radius: var(--radius-card); background: var(--raised); }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  strong { font-weight: var(--weight-semibold); }
  .muted { color: var(--secondary); }
  .warning { color: var(--warning); }
  summary { min-height: var(--target); cursor: pointer; color: var(--secondary); font-size: var(--fs-sm); }
  ol { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding-left: var(--s8); }
  li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s4); font-size: var(--fs-meta); }
  .verdict { color: var(--secondary); font-size: var(--fs-sm); }
  li[data-verdict='chosen'] .verdict { color: var(--success); }
  .why { flex-basis: 100%; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
