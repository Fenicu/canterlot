<script lang="ts">
  // «Авто» новой сессии: тип задачи, уровень и выбор, который политика сделала бы сейчас.
  import { getRoutingPolicy, previewRouting } from '#lib/api/client.js';
  import type { PolicyTask } from '#lib/go/nativeAuto.js';
  import { withGoIntent } from '#lib/go/intent.js';
  import { goRefusalText } from '#lib/go/text.js';
  import type { GoChoice } from '#lib/go/types.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import { effortLabel } from '#lib/format/labels.js';
  import { chosenText, pairName, type Considered, type ModelTitles, type RouteDecision, asDecision } from '#lib/routing/decision.js';
  import { autoRouteCandidateText, goAutoScoreText } from '#lib/routing/goText.js';
  import { reasonText } from '#lib/routing/reasons.js';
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
    level = $bindable('medium'),
    goChoice = { kind: 'absent' },
    native = false,
    onTask = undefined,
    ondecision = undefined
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
    goChoice?: GoChoice;
    native?: boolean;
    onTask?: (task: PolicyTask | undefined) => void;
    ondecision?: (decision: RouteDecision | null) => void;
  } = $props();

  /** Набор пути не должен слать запрос на каждую букву. */
  const DEBOUNCE_MS = 300;

  interface GoAccountTrace {
    account?: string;
    outcome?: string;
    basis?: string | null;
    refusal?: { code?: string; detail?: string } | null;
    score?: unknown;
  }
  interface GoCandidateTrace {
    harness?: string;
    model?: string;
    account_intent?: string;
    verdict?: string;
    reason?: string;
    selected_account?: string | null;
    accounts?: GoAccountTrace[];
  }
  interface GoTrace {
    turn_cost?: number;
    selected?: { account?: string; pricing?: string; intent?: string; basis?: string } | null;
    candidates?: GoCandidateTrace[];
  }

  type Result =
    | { kind: 'chosen'; decision: RouteDecision; violations: string[]; go: GoTrace | null }
    | { kind: 'refused'; candidates: Considered[] }
    | { kind: 'error'; text: string };

  function parseGoTrace(value: unknown): GoTrace | null {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
    const source = value as Record<string, unknown>;
    const selected =
      source.selected && typeof source.selected === 'object'
        ? (source.selected as GoTrace['selected'])
        : null;
    const candidates = Array.isArray(source.candidates)
      ? (source.candidates as GoCandidateTrace[])
      : [];
    return {
      turn_cost: typeof source.turn_cost === 'number' ? source.turn_cost : undefined,
      selected,
      candidates
    };
  }

  let tasks = $state.raw<Record<string, PolicyTask>>({});
  $effect(() => onTask?.(tasks[taskType]));
  let types = $state<{ key: string; title: string }[]>([]);
  let typesError = $state('');
  let result = $state<Result | null>(null);

  const typeOptions = $derived(types.map((item) => ({ value: item.key, label: item.title })));
  const levelOptions = LEVELS.map((value) => ({ value, label: effortLabel(value) }));

  $effect(() => {
    void revision;
    // Тот же список, что отдаёт route_preview: сохранённая политика, иначе встроенная, по ключам.
    let current = true;
    tasks = {};
    getRoutingPolicy()
      .then((answer) => {
        if (!current) return;
        const policy = (answer.data.policy ?? answer.data.builtin) as { task_types?: Record<string, PolicyTask> } | null;
        tasks = policy?.task_types ?? {};
        types = Object.entries(tasks)
          .map(([key, task]) => ({ key, title: task.title || key }))
          .sort((a, b) => (a.key < b.key ? -1 : 1));
        typesError = '';
        if (!types.some((item) => item.key === untrack(() => taskType))) taskType = types[0]?.key ?? '';
      })
      .catch((err) => {
        if (!current) return;
        typesError = errorText(err, 'Не удалось загрузить типы задач');
      });
    return () => { current = false; };
  });

  const choiceKey = $derived(
    goChoice.kind === 'explicit' ? `explicit:${goChoice.account}` : goChoice.kind
  );

  $effect(() => {
    void revision;
    void refresh;
    void choiceKey;
    const path = workdir.trim();
    const body = withGoIntent(
      { task_type: taskType, level, workdir: path || null, machine_id: machineId, permission_mode: permission || null },
      goChoice
    );
    result = null;
    untrack(() => ondecision?.(null));
    if (native || !body.machine_id || !body.task_type) return;
    // Ответ на прежний ввод, пришедший позже, не должен занять место нового.
    let current = true;
    const timer = setTimeout(async () => {
      try {
        const answer = await previewRouting(body);
        const decision = asDecision(answer.data.decision);
        const guard = answer.data.guard as { blocked?: boolean; violations?: string[] };
        if (current && decision) {
          result = {
            kind: 'chosen',
            decision,
            violations: guard.blocked ? (guard.violations ?? []) : [],
            go: parseGoTrace(answer.data.go)
          };
          ondecision?.(decision);
        }
      } catch (err) {
        if (!current) return;
        if (err instanceof ApiError && err.code === 'no_executor_available') {
          result = { kind: 'refused', candidates: (err.details as { candidates?: Considered[] } | undefined)?.candidates ?? [] };
        } else result = { kind: 'error', text: routeRefusalText(err, titles, 'Не удалось проверить маршрут') };
        ondecision?.(null);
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
          {@const candidate = autoRouteCandidateText(entry.verdict, entry.reason)}
          <li data-verdict={entry.verdict}>
            <span>{pairName(entry.harness, entry.model, titles)}</span>
            <span class="verdict">{candidate.verdict}</span>
            {#if candidate.reason}<span class="why">{candidate.reason}</span>{/if}
          </li>
        {/each}
      </ol>
    </details>
  {/if}
{/snippet}

<Select label="Тип задачи" options={typeOptions} bind:value={taskType} disabled={types.length === 0} error={typesError || undefined} />
<Select label="Уровень" options={levelOptions} bind:value={level} />
{#if !native}
<div class="preview" data-role="auto-preview" aria-live="polite">
  {#if !machineId}
    <p class="muted">Выберите машину, чтобы увидеть исполнителя</p>
  {:else if result?.kind === 'chosen'}
    <p>
      <span class="muted">Сейчас выберет</span> <strong>{chosenText(result.decision, titles)}</strong>{#if result.decision.go_account}<span data-role="auto-go-account">{result.decision.go_account ? ' · Подписка Go: ' : ''}<strong>{result.decision.go_account}</strong>{result.decision.go_pricing === 'free' ? ' · бесплатно' : ''}</span>{/if}
    </p>
    {#if result.violations.length > 0}
      <p class="warning">Машине не хватает ресурсов, сессия сейчас не создастся: {result.violations.map((item) => reasonText(item)).join('; ')}</p>
    {/if}
    {@render candidates(result.decision.considered)}
    {#if result.go?.candidates && result.go.candidates.length > 0}
      <details class="go-trace" data-role="auto-go-trace">
        <summary>Подписки Go{result.go.turn_cost != null ? ` · запас на ход ${result.go.turn_cost}` : ''}</summary>
        {#each result.go.candidates as candidate, index (index)}
          <div class="go-candidate" data-go-model={candidate.model ?? ''}>
            <span>{candidate.model ?? ''}</span>
            {#if candidate.selected_account}<strong>{` · ${candidate.selected_account}`}</strong>{/if}
            {#if candidate.accounts && candidate.accounts.length > 0}
              <ul>
                {#each candidate.accounts as account, accountIndex (accountIndex)}
                  {@const score = goAutoScoreText(account, candidate.account_intent)}
                  <li data-go-account={account.account ?? ''} data-go-outcome={account.outcome ?? ''}>
                    <span>{account.account ?? ''}</span>
                    <span class="muted">
                      {account.outcome === 'selected'
                        ? account.basis === 'explicit'
                          ? 'выбрана явно'
                          : account.basis === 'auto_free'
                            ? 'выбрана в бесплатном Авто'
                            : 'выбрана в Авто'
                        : 'отклонена'}
                    </span>
                    {#if score}
                      <span class="muted">{score}</span>
                    {/if}
                    {#if account.refusal?.code}
                      <span class="why">{goRefusalText(account.refusal.code)}</span>
                    {/if}
                  </li>
                {/each}
              </ul>
            {/if}
          </div>
        {/each}
      </details>
    {/if}
  {:else if result?.kind === 'refused'}
    <p class="warning">Сейчас ни один исполнитель не подходит</p>
    {@render candidates(result.candidates)}
  {:else if result?.kind === 'error'}
    <p class="warning">{result.text}</p>
  {:else}
    <p class="muted">Подбираю исполнителя…</p>
  {/if}
</div>
{/if}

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
  .go-trace { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .go-trace ul { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-left: var(--s6); }
  .go-trace li { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s3); align-items: baseline; }
  .go-candidate { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
</style>
