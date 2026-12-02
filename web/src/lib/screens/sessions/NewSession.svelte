<script lang="ts">
  import { errorText } from '#lib/api/errors.js';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { loadConfig } from '#lib/api/config.js';
  import { claudeHistories } from '#lib/api/client.js';
  import { fmt } from '#lib/format/ru.js';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { isTouchPrimary } from '#lib/composer/sendRules.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import { catalogModelLabel } from '#lib/format/modelResolution.js';
  import ModelResolutionNote from './ModelResolutionNote.svelte';
  import { DEFAULT_PERMISSION_MODE, NO_MODELS_HINT, effortLabel, modelImagesNote, permissionHint, permissionLabel } from '#lib/format/labels.js';
  import Button from '#lib/ui/Button.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Select from '#lib/ui/Select.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';
  import { onMount, untrack } from 'svelte';
  import { unconfirmed, type Op } from '#lib/ops/journal.js';
  import { CreateCancelled, defaultModelId, historySize, keptHarness, machineProblem, NewSessionModel, pendingCreate, prefillWorkdir, soleEffort, soleMachine } from './newSessionModel';
  import { latestSession, prefillFromSession, shortenHomePath } from './newSessionPrefill';
  import WorkdirField from './WorkdirField.svelte';
  import { sortPresets, type PresetSummaryLike } from '../presets/presetsModel.js';
  import { sessionMachines } from '../machines/runner.js';

  const touch = isTouchPrimary();
  let runtime = $state<Runtime | null>(null);
  let model = $state<NewSessionModel | null>(null);
  let machineId = $state('');
  let path = $state('');
  let harness = $state('');
  let modelId = $state('');
  let effort = $state('');
  let permission = $state('');
  let profile = $state('clean');
  let crunch = $state(false);
  let resume = $state('');
  let recent = $state<string[]>([]);
  let error = $state('');
  let resumeOpen = $state(false);
  let resumeLoading = $state(false);
  let resumeError = $state('');
  let resumeItems = $state<{ id: string; modified_at_ms: number; size: number; preview: string }[]>([]);
  let resumeNativeId = $state('');
  let resumeFor = $state('');
  let collapsed = $state(false);
  let prefillDone = $state(false);
  let prefillModelBlock = $state('');
  let touched = $state(false);
  const groupId = page.url.searchParams.get('group') ?? '';

  // Раннеры исполняют только задачи: сессию на них не начать, поэтому в выборе их нет.
  const machines = $derived(runtime ? sessionMachines([...runtime.machines.items.values()]) : []);
  const machine = $derived(machines.find((item) => item.id === machineId));
  const home = $derived(machine?.home_dir ?? '');
  const harnesses = $derived(machine?.harnesses ?? []);
  const selectedHarness = $derived(harnesses.find((item) => item.id === harness));
  const provider = $derived(selectedHarness?.provider ?? 'claude');
  const models = $derived(selectedHarness?.models ?? []);
  const efforts = $derived(models.find((item) => item.id === modelId)?.efforts ?? []);
  const permissions = $derived(selectedHarness?.permission_modes ?? []);
  const BUILTIN_PRESETS: PresetSummaryLike[] = [
    {
      id: 'clean',
      kind: 'clean',
      purpose: 'instructions',
      title: 'Без инструкций',
      description: 'Агент запускается без личных инструкций владельца: без его глобальных CLAUDE.md и AGENTS.md и без автопамяти. Инструкции самого репозитория, вход, MCP-серверы и плагины владельца остаются.',
      revision: null,
      text_bytes: null,
      created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null },
      last_edit: null,
      used_by: 0
    },
    {
      id: 'owner',
      kind: 'owner',
      purpose: 'instructions',
      title: 'Как у владельца',
      description: 'Конфигурация агента владельца без изменений: его CLAUDE.md, AGENTS.md и автопамять.',
      revision: null,
      text_bytes: null,
      created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null },
      last_edit: null,
      used_by: 0
    }
  ];
  const presets = $derived(runtime && runtime.list.presets.length > 0 ? sortPresets([...runtime.list.presets]) : BUILTIN_PRESETS);
  const selectedPreset = $derived(presets.find((item) => item.id === profile) ?? BUILTIN_PRESETS[0]);
  const machineOptions = $derived([
    { value: '', label: 'Выберите машину' },
    ...machines.map((item) => {
      const problem = machineProblem(item);
      return { value: item.id, label: `${item.name}${problem ? ` · ${problem}` : ''}`, disabled: Boolean(problem) };
    })
  ]);
  const modelOptions = $derived([{ value: '', label: 'Выбрать' }, ...models.map((item) => ({ value: item.id, label: catalogModelLabel(item) }))]);
  const effortOptions = $derived([{ value: '', label: 'Выбрать' }, ...efforts.map((item) => ({ value: item, label: effortLabel(item) }))]);
  const presetOptions = $derived(presets.map((item) => ({ value: item.id, label: item.title })));
  const permissionOptions = $derived(permissions.map((value) => ({ value, label: permissionLabel(value) })));
  const canResume = $derived(
    Boolean(
      machine?.capabilities?.includes('claude_histories_v1') &&
        (selectedHarness?.id === 'claude_code' || selectedHarness?.provider === 'claude')
    )
  );
  const imagesNote = $derived(modelImagesNote(models.find((item) => item.id === modelId)?.images));
  const summaryModel = $derived(models.find((item) => item.id === modelId));
  const summary = $derived([
    'Как в прошлый раз',
    machine?.name ?? '',
    shortenHomePath(path, machine?.home_dir ?? ''),
    summaryModel ? catalogModelLabel(summaryModel) : modelId,
    effortLabel(effort)
  ].join(' · '));
  const gate = $derived.by(() => {
    if (!model) return { ok: false as const, reason: 'Открываю форму' };
    model.machineId = machineId;
    model.workdir = path;
    model.harness = harness;
    model.model = modelId;
    model.effort = effort;
    model.permission = permission;
    model.profile = profile;
    model.crunch = crunch;
    model.resumeText = resume;
    model.resumeNativeId = resumeNativeId;
    return model.canSubmit;
  });

  onMount(() => {
    let alive = true;
    void browserRuntime().then(async (value) => {
      const config = await loadConfig().catch(() => null);
      if (!alive) return;
      runtime = value;
      const fallback = {
        defaults: { crunch_resume_text: 'продолжи с места остановки' },
        limit_thresholds: limitThresholds
      };
      model = new NewSessionModel(value.machines, (config ?? fallback) as never, value.journal);
      resume = model.resumeText;
    });
    return () => {
      alive = false;
    };
  });

  // Прошлые настройки берутся один раз, когда список уже пришёл; тронутая форма не переписывается.
  $effect(() => {
    const current = runtime;
    if (!current || prefillDone || touched) return;
    const status = current.list.status;
    if (status !== 'live' && status !== 'degraded') return;
    prefillDone = true;
    const previous = prefillFromSession(
      latestSession(current.list.items.values(), groupId),
      current.machines.items.values()
    );
    if (!previous) return;
    machineId = previous.machineId;
    harness = previous.harness;
    path = previous.workdir;
    modelId = previous.modelId;
    effort = previous.effort;
    // Модель прошлой сессии ушла из каталога: поле остаётся пустым, а не берёт первую попавшуюся.
    prefillModelBlock = previous.machineId && previous.harness && !previous.modelId ? `${previous.machineId}|${previous.harness}` : '';
    collapsed = Boolean(previous.machineId && previous.harness && previous.workdir && previous.modelId && previous.effort);
  });

  // Другой агент может не знать выбранный режим: тогда снова действует значение по умолчанию.
  $effect(() => {
    const modes = permissions;
    if (modes.length === 0 || modes.includes(permission)) return;
    permission = modes.includes(DEFAULT_PERMISSION_MODE) ? DEFAULT_PERMISSION_MODE : (modes[0] ?? '');
  });

  $effect(() => {
    const current = model;
    const id = machineId;
    if (!current) return;
    current.machineId = id;
    void current.refreshRecent().then(() => {
      recent = current.recent;
    });
  });

  // Каталог приходит позже формы: подбор живёт в эффектах и срабатывает, когда данные появятся.
  $effect(() => {
    const only = soleMachine(machines);
    if (only && !machineId) machineId = only;
  });

  // Другая машина, агент или папка — другая история: выбранная не переезжает молча.
  let resumeKey = '';
  $effect(() => {
    const key = `${machineId}|${harness}|${path}`;
    untrack(() => {
      if (resumeKey === key) return;
      resumeKey = key;
      resumeNativeId = '';
      resumeItems = [];
      resumeFor = '';
      resumeError = '';
    });
  });

  $effect(() => {
    if (!resumeOpen || !canResume || !machineId || !path) return;
    const key = `${machineId}|${path.trim().replace(/(?<=.)\/+$/, '')}`;
    if (resumeFor === key) return;
    resumeFor = key;
    void loadHistories();
  });

  async function loadHistories() {
    const target = machineId;
    const workdir = path.trim().replace(/(?<=.)\/+$/, '');
    if (!target || !workdir) return;
    resumeLoading = true;
    resumeError = '';
    try {
      const response = await claudeHistories(target, workdir);
      if (machineId !== target || path.trim().replace(/(?<=.)\/+$/, '') !== workdir) return;
      resumeItems = response.data.histories;
    } catch {
      resumeError = 'Не удалось загрузить истории Claude Code';
    } finally {
      resumeLoading = false;
    }
  }

  function chooseHistory(id: string) {
    resumeNativeId = resumeNativeId === id ? '' : id;
  }

  let prefilled = '';
  $effect(() => {
    const next = home;
    untrack(() => {
      path = prefillWorkdir(path, prefilled, next);
    });
    prefilled = next;
  });

  $effect(() => {
    const list = harnesses;
    untrack(() => {
      harness = keptHarness(list, harness);
    });
  });

  $effect(() => {
    const list = models;
    untrack(() => {
      if (prefillModelBlock && prefillModelBlock === `${machineId}|${harness}` && !modelId) return;
      modelId = defaultModelId(list, modelId);
    });
  });

  $effect(() => {
    const list = efforts;
    untrack(() => {
      effort = soleEffort(list, effort);
    });
  });

  let creating = $state(false);
  let mounted = true;
  let deskHeading = $state<HTMLHeadingElement | null>(null);
  onMount(() => {
    if (!touch) deskHeading?.focus({ preventScroll: true });
    return () => { mounted = false; };
  });

  // Немодальный диалог стола: Escape закрывает его так же, как «Отмена», возвращая список.
  function deskKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape') return;
    event.preventDefault();
    void goto(resolve('sessions'));
  }

  // Создание, которое ещё не дошло до хаба: своё или оставшееся в журнале от закрытой формы и от перезагрузки.
  // Пока оно есть, «Создать» занята: второе нажатие завело бы вторую сессию, когда связь вернётся.
  const pending = $derived(runtime ? pendingCreate(runtime.journal.ops.values()) : null);
  const stalled = $derived(unconfirmed(pending ?? undefined));

  async function open(conversationId: string) {
    const share = page.url.searchParams.get('share');
    if (share) await goto(resolve(`/share?id=${encodeURIComponent(share)}&conversation=${encodeURIComponent(conversationId)}` as '/share'));
    else await goto(resolve(`/c/${conversationId}` as '/'));
  }

  async function send() {
    if (!model || !gate.ok || creating || pending) return;
    error = '';
    creating = true;
    try {
      const created = await model.submit();
      // Форму закрыли, пока создание ждало связи: владелец уже в другом месте, и переносить его нельзя.
      if (mounted) await open(created.conversationId);
    } catch (err) {
      if (!(err instanceof CreateCancelled)) error = errorText(err, 'Не удалось создать сессию');
    } finally {
      creating = false;
    }
  }

  // Создание из прошлого открытия формы доводится до конца так же, как своё: готовая сессия открывается.
  let adopted = $state.raw<Op | null>(null);
  $effect(() => {
    if (pending && !creating) adopted = pending;
  });
  $effect(() => {
    const op = adopted;
    if (!op || op.state !== 'committed') return;
    adopted = null;
    const id = (op.result as { conversation_id?: string } | undefined)?.conversation_id;
    if (id) void open(id);
  });

  function cancelCreate() {
    if (pending) runtime?.journal.discard(pending.key);
    adopted = null;
  }
</script>

{#snippet fields()}
  <div
    class="fields"
    data-prefill={prefillDone || touched ? 'done' : 'pending'}
    oninput={() => { touched = true; }}
    onchange={() => { touched = true; }}
  >
    {#if collapsed}
      <div class="summary">
        <p class="summary-line" data-role="new-session-summary">{summary}</p>
        <Button variant="text" onclick={() => { collapsed = false; }}>Изменить</Button>
      </div>
    {:else}
      <Select label="Машина" options={machineOptions} bind:value={machineId} />
      {#if recent.length > 0}
        <div role="group" aria-label="Недавние папки" class="recent">
          <p class="hint">Недавние папки</p>
          {#each recent as item (item)}
            <button type="button" class="recent-item" onclick={() => { path = item; }}>{item}</button>
          {/each}
        </div>
      {/if}
      <WorkdirField {machineId} bind:value={path} />
      <Segmented name="harness" label="Агент" options={harnesses.map((item) => ({ value: item.id, label: item.title }))} bind:value={harness} />
      {#if canResume}
        <details class="resume" bind:open={resumeOpen} data-role="claude-history">
          <summary>Продолжить историю Claude Code</summary>
          {#if resumeLoading}
            <p class="hint">Загружаю истории…</p>
          {:else if resumeError}
            <p class="error" role="alert">{resumeError}</p>
          {:else if resumeItems.length === 0}
            <p class="hint">В этой папке нет историй Claude Code</p>
          {:else}
            <ul class="histories">
              {#each resumeItems as item (item.id)}
                <li>
                  <button
                    type="button"
                    class="history"
                    class:selected={resumeNativeId === item.id}
                    aria-pressed={resumeNativeId === item.id}
                    onclick={() => chooseHistory(item.id)}
                  >
                    <span class="when">{fmt.stamp(item.modified_at_ms, Date.now())}</span>
                    <span class="size">{historySize(item.size)}</span>
                    <span class="preview">{item.preview || 'Без первого сообщения'}</span>
                  </button>
                </li>
              {/each}
            </ul>
          {/if}
        </details>
      {/if}
      <div class="pair">
        <Select label="Модель" options={modelOptions} bind:value={modelId} />
        <Select label="Усилие" options={effortOptions} bind:value={effort} />
      </div>
      <ModelResolutionNote entry={models.find((item) => item.id === modelId)} />
      {#if harness && models.length === 0}<p class="hint">{NO_MODELS_HINT}</p>{/if}
      {#if imagesNote}<p class="hint">{imagesNote}</p>{/if}
    {/if}
    {#if permissionOptions.length > 0}
      <Select label="Режим разрешений" options={permissionOptions} bind:value={permission} hint={permissionHint(permission, provider)} />
    {/if}
    <Select label="Инструкции" options={presetOptions} bind:value={profile} hint={selectedPreset?.description} />
    <Toggle block label="Кранч" hint="Продолжать после восстановления лимитов" bind:checked={crunch} />
    {#if crunch}<Textarea label="Текст продолжения" bind:value={resume} />{/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    {#if model?.errors.machine}<p class="error">{model.errors.machine}</p>{/if}
    {#if stalled}<p class="hint" role="status" data-role="create-waiting">Нет связи с хабом. Сессия создастся, когда связь вернётся</p>{/if}
    {#if creating || pending}
      <Button variant="primary" full disabled reason="Сессия создаётся" onclick={send}>Создаю…</Button>
      {#if stalled}<Button variant="text" full onclick={cancelCreate}>Отменить создание</Button>{/if}
    {:else if gate.ok}
      <Button variant="primary" full onclick={send}>Создать</Button>
    {:else}
      <Button variant="primary" full disabled reason={gate.reason} onclick={send}>Создать</Button>
    {/if}
    {#if !touch}<Button variant="text" full onclick={() => goto(resolve('sessions'))}>Отмена</Button>{/if}
  </div>
{/snippet}

<h1 class="sr-only">Новая сессия</h1>
{#if touch}
  <Sheet
    open
    title="Новая сессия"
    onclose={() => goto(resolve('sessions'))}
  >{@render fields()}</Sheet>
{:else}
  <dialog open aria-label="Новая сессия" onkeydown={deskKeydown}>
    <h2 bind:this={deskHeading} tabindex="-1">Новая сессия</h2>
    {@render fields()}
  </dialog>
{/if}

<style>
  dialog {
    position: static;
    flex-shrink: 0;
    width: min(100%, var(--phone-max));
    margin: var(--s8) auto;
    border: var(--s0);
    border-radius: var(--radius-card);
    background: var(--surface);
    color: var(--text);
    padding: var(--s6) var(--s8) var(--s8);
  }
  h2:focus { outline: none; }
  .fields { display: flex; flex-direction: column; gap: var(--s6); }
  .summary { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2) var(--s4); }
  .summary-line { flex: 1 1 0; min-width: 0; margin: 0; color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .pair { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--gauge-width)), 1fr)); gap: var(--s4); }
  .error { margin: 0; color: var(--danger); }
  .hint { color: var(--muted); font-size: var(--fs-sm); margin: 0; }
  .recent { display: flex; flex-direction: column; gap: var(--s1); }
  .resume { display: flex; flex-direction: column; gap: var(--s3); }
  .resume summary {
    min-height: var(--target);
    cursor: pointer;
    color: var(--secondary);
    font-size: var(--fs-sm);
  }
  .histories { list-style: none; display: flex; flex-direction: column; gap: var(--s2); margin: 0; padding: 0; }
  .history {
    display: grid;
    grid-template-columns: max-content max-content minmax(0, 1fr);
    gap: var(--s1) var(--s4);
    width: 100%;
    min-height: var(--target);
    border: var(--s0);
    border-radius: var(--radius-card);
    background: var(--transparent);
    color: var(--text);
    padding: var(--s3) var(--s4);
    text-align: left;
    align-items: baseline;
  }
  .history.selected { background: var(--raised); outline: var(--s0) solid var(--accent); outline-offset: calc(-1 * var(--s0)); }
  .history .when, .history .size { color: var(--muted); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; white-space: nowrap; }
  .history .preview { grid-column: 1 / -1; color: var(--secondary); font-size: var(--fs-sm); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .recent-item {
    display: block;
    width: 100%;
    min-height: var(--target);
    border: var(--s0);
    border-radius: var(--radius-pill);
    background: var(--raised);
    color: var(--text);
    padding: var(--s2) var(--s4);
    font-family: var(--font-mono);
    font-size: var(--fs-sm);
    text-align: left;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  h2 { margin: 0 0 var(--s4); font-size: var(--fs-title); }
</style>
