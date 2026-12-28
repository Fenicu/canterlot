<script lang="ts">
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
  import ModelPickers from './ModelPickers.svelte';
  import AutoRoute from './AutoRoute.svelte';
  import { routeRefusalText } from './routeRefusal';
  import OpenCodeLoginSheet from '../machines/OpenCodeLoginSheet.svelte';
  import StepUpPrompt from '#lib/auth/StepUpPrompt.svelte';
  import { authApi } from '#lib/auth/api.js';
  import { ApiError } from '#lib/api/http.js';
  import { catalogTitles, type RouteDecision } from '#lib/routing/decision.js';
  import NativeAutoPreview from '#lib/go/NativeAutoPreview.svelte';
  import { autoRefusal, autoResult } from '#lib/go/nativeAutoText.js';
  import { autoAllowed, nativeRoute, type AutoBody, type AutoReceipt, type PolicyTask } from '#lib/go/nativeAuto.js';
  import NativeGoPicker from '#lib/go/NativeGoPicker.svelte';
  import { nativeCatalog, nativeChoicesFor, selectionMatches, type NativeSelection } from '#lib/go/native.js';
  import GoSubscriptionPicker from '#lib/go/GoSubscriptionPicker.svelte';
  import { getGoAccounts, goAccountsUnavailable } from '#lib/go/api.js';
  import { goControlsEnabled } from '#lib/go/release.js';
  import { goDeclaredModels, goOffersFor } from '#lib/go/inventory.js';
  import type { GoAccountsView, GoChoice, GoConsumerScope } from '#lib/go/types.js';
  import { GO_ISOLATION_NOTE, goScopeFor, isGoCandidate, mergeGoModels } from '#lib/goBinding.js';
  import { DEFAULT_PERMISSION_MODE, effortLabel, permissionLabel, permissionPickerHint } from '#lib/format/labels.js';
  import Button from '#lib/ui/Button.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Select from '#lib/ui/Select.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import Toggle from '#lib/ui/Toggle.svelte';
  import { onMount, untrack } from 'svelte';
  import { nativeCreate, unconfirmed, type Op } from '#lib/ops/journal.js';
  import { AUTO_HARNESS, autoPermissions, CreateCancelled, defaultModelId, historySize, keptHarness, machineProblem, NewSessionModel, pendingCreate, prefillWorkdir, submittedWorkdir, soleEffort, soleMachine } from './newSessionModel';
  import { latestSession, prefillFromSession, shortenHomePath } from './newSessionPrefill';
  import WorkdirField from './WorkdirField.svelte';
  import { BUILTIN_PRESETS, sortPresets } from '../presets/presetsModel.js';
  import { sessionMachines } from '../machines/runner.js';

  let { goEnabled = goControlsEnabled() }: { goEnabled?: boolean } = $props();

  const touch = isTouchPrimary();
  let runtime = $state<Runtime | null>(null);
  let model = $state<NewSessionModel | null>(null);
  let machineId = $state('');
  let path = $state('');
  let harness = $state('');
  let modelId = $state('');
  let effort = $state('');
  let taskType = $state('');
  let level = $state('medium');
  // Растёт после отказа создания: «Авто» проверяет выбор заново.
  let routeCheck = $state(0);
  let permission = $state('');
  let profile = $state('clean');
  let crunch = $state(false);
  let resume = $state('');
  let recent = $state<string[]>([]);
  let error = $state('');
  let loginRequired = $state(false);
  let loginOpen = $state(false);
  let methods = $state({ password: false, passkey: false });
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
  let goView = $state<GoAccountsView | null>(null);
  let goChoice = $state<GoChoice>({ kind: 'absent' });
  let nativeSelection = $state.raw<NativeSelection | 'native_auto' | 'stale' | null>(null);
  let routeTask = $state.raw<PolicyTask>();
  let chosenScope = $state('');
  let createdAuto = $state.raw<AutoReceipt>();
  let goLoading = $state(false);
  let goUnavailable = $state(false);
  let goEpoch = 0;
  let routeDecision = $state.raw<RouteDecision | null>(null);
  let stickyGoModel = $state<{ id: string; title: string; efforts: string[] } | null>(null);
  const groupId = page.url.searchParams.get('group') ?? '';

  // Раннеры исполняют только задачи: сессию на них не начать, поэтому в выборе их нет.
  const machines = $derived(runtime ? sessionMachines([...runtime.machines.items.values()]) : []);
  const machine = $derived(machines.find((item) => item.id === machineId));
  const home = $derived(machine?.home_dir ?? '');
  const harnesses = $derived(machine?.harnesses ?? []);
  const selectedHarness = $derived(harnesses.find((item) => item.id === harness));
  const provider = $derived(selectedHarness?.provider ?? 'claude');
  const baseModels = $derived(selectedHarness?.models ?? []);
  const declaredGo = $derived(
    goEnabled && goView && machineId && harness && harness !== AUTO_HARNESS
      ? goDeclaredModels(goView, machineId, harness)
      : []
  );
  const nativeRows = $derived(goEnabled ? nativeCatalog(goView, machineId, harness) : []);
  const mergedGoModels = $derived(mergeGoModels(baseModels, declaredGo));
  const launchModels = $derived.by(() => {
    if (
      goEnabled &&
      goChoice.kind !== 'absent' &&
      isGoCandidate(harness, modelId) &&
      stickyGoModel &&
      stickyGoModel.id === modelId &&
      !mergedGoModels.some((item) => item.id === modelId)
    ) {
      return [...mergedGoModels, stickyGoModel as (typeof mergedGoModels)[number]];
    }
    return mergedGoModels;
  });
  // Модели профилей видны в списке, но не расширяют каталог обычного запуска.
  const models = $derived(mergeGoModels(launchModels,
    nativeRows.map((row) => ({ model: row.model, efforts: [row.effort] }))
  ));
  const efforts = $derived(models.find((item) => item.id === modelId)?.efforts ?? []);
  const auto = $derived(harness === AUTO_HARNESS);
  const permissions = $derived.by(() => {
    const modes = auto ? autoPermissions(harnesses) : (selectedHarness?.permission_modes ?? []);
    return nativeSelection ? modes.filter((mode) => mode?.trim()) : modes;
  });
  const harnessOptions = $derived(
    harnesses.length > 0 ? [{ value: AUTO_HARNESS, label: 'Авто' }, ...harnesses.map((item) => ({ value: item.id, label: item.title }))] : []
  );
  const modelTitles = $derived(catalogTitles(machines));
  const presets = $derived(runtime && runtime.list.presets.length > 0 ? sortPresets([...runtime.list.presets]) : BUILTIN_PRESETS);
  const selectedPreset = $derived(presets.find((item) => item.id === profile) ?? BUILTIN_PRESETS[0]);
  const machineOptions = $derived([
    { value: '', label: 'Выберите машину' },
    ...machines.map((item) => {
      const problem = machineProblem(item);
      return { value: item.id, label: `${item.name}${problem ? ` · ${problem}` : ''}`, disabled: Boolean(problem) };
    })
  ]);
  const presetOptions = $derived(presets.map((item) => ({ value: item.id, label: item.title })));
  const permissionOptions = $derived.by(() => {
    const options = permissions.map((value) => ({ value, label: permissionLabel(value) }));
    // Даже единственный оставшийся режим нужно выбрать явно.
    if (nativeSelection && !permission && options.length) {
      return [{ value: '', label: 'Выберите режим', disabled: true }, ...options];
    }
    return options;
  });
  const canResume = $derived(
    Boolean(
      machine?.capabilities?.includes('claude_histories_v1') &&
        (selectedHarness?.id === 'claude_code' || selectedHarness?.provider === 'claude')
    )
  );
  const summaryModel = $derived(models.find((item) => item.id === modelId));
  const summary = $derived([
    'Как в прошлый раз',
    machine?.name ?? '',
    shortenHomePath(path, machine?.home_dir ?? ''),
    summaryModel ? catalogModelLabel(summaryModel) : modelId,
    effortLabel(effort)
  ].join(' · '));
  function ambientSupports(
    models: readonly { id: string; efforts: string[] }[],
    model: string,
    effort: string
  ): boolean {
    return models.some((item) => item.id === model && item.efforts.includes(effort));
  }

  const directGoScope = $derived(
    goEnabled && harness !== AUTO_HARNESS
      ? goScopeFor(machineId, harness, modelId, effort)
      : null
  );
  const nativeChoices = $derived(nativeChoicesFor(nativeRows, directGoScope));
  const route = $derived(auto && goEnabled ? nativeRoute(goView, machineId, routeTask, level, path) : null);
  const autoBody = $derived.by((): AutoBody | null => {
    if (!goView?.native_start_available) return null;
    const common = { kind: 'native_auto' as const, machine_id: machineId,
      permission_mode: permission, workdir: submittedWorkdir(path) };
    if (auto) return route ? { ...common, model: route.model, task_type: taskType, level } : null;
    return nativeChoices.some(autoAllowed) ? { ...common, harness, model: modelId, effort } : null;
  });
  const scopeKey = $derived(JSON.stringify(auto
    ? [machineId, taskType, level, route, runtime?.list.routingRevision]
    : [machineId, harness, modelId, effort]));
  function chooseNative(value: NativeSelection | 'native_auto' | null) {
    chosenScope = scopeKey;
    nativeSelection = value;
  }
  const matches = $derived(nativeSelection === 'native_auto'
    ? Boolean(autoBody && scopeKey === chosenScope)
    : Boolean(nativeSelection && nativeSelection !== 'stale' && selectionMatches(nativeSelection, nativeChoices)));
  // При смене цели даже возврат к прежней паре требует нового явного выбора.
  // До сброса нельзя молча отправить форму через другой вход или «Авто».
  $effect(() => {
    if (!creating && !pending && nativeSelection && nativeSelection !== 'stale' &&
        (goUnavailable || !matches)) {
      nativeSelection = 'stale';
    }
  });

  const directNamedOnly = $derived(
    directGoScope !== null &&
      declaredGo.some((entry) => entry.model === modelId) &&
      !ambientSupports(baseModels, modelId, effort)
  );
  const directOfferCount = $derived(
    goView && directGoScope ? goOffersFor(goView, directGoScope).length : 0
  );
  const routeDeclared = $derived(
    goEnabled && goView && machineId && routeDecision
      ? goDeclaredModels(goView, machineId, routeDecision.harness)
      : []
  );
  const routeAmbient = $derived(
    routeDecision
      ? (machine?.harnesses.find((item) => item.id === routeDecision!.harness)?.models ?? [])
      : []
  );
  const routeGoScope = $derived.by(() => {
    if (!goEnabled || !routeDecision || !machineId) return null;
    if (!isGoCandidate(routeDecision.harness, routeDecision.model)) return null;
    const scope = goScopeFor(machineId, routeDecision.harness, routeDecision.model, routeDecision.effort);
    if (!scope) return null;
    if (goView) {
      const offers = goOffersFor(goView, scope);
      if (offers.length > 0 || goChoice.kind !== 'absent' || routeDecision.go_account) return scope;
    }
    return goChoice.kind !== 'absent' ? scope : null;
  });
  const routeNamedOnly = $derived(
    routeGoScope !== null &&
      routeDecision !== null &&
      routeDeclared.some((entry) => entry.model === routeDecision!.model) &&
      !ambientSupports(routeAmbient, routeDecision!.model, routeDecision!.effort)
  );
  const routePickerScope = $derived.by((): GoConsumerScope | null => {
    if (!goEnabled) return null;
    if (goChoice.kind !== 'absent') {
      return routeGoScope ?? {
        machineId,
        harness: routeDecision?.harness ?? '',
        model: routeDecision?.model ?? '',
        effort: routeDecision?.effort ?? ''
      };
    }
    if (!routeGoScope || !goView) return null;
    return goOffersFor(goView, routeGoScope).length > 0 ? routeGoScope : null;
  });
  const effectiveGoChoice = $derived<GoChoice>(
    auto
      ? goEnabled ? goChoice : { kind: 'absent' }
      : directGoScope ? goChoice : { kind: 'absent' }
  );

  function goChoiceProblem(scope: GoConsumerScope | null, namedOnly: boolean): string | null {
    if (!goEnabled || !scope) return null;
    const choice = goChoice;
    if (choice.kind === 'absent') {
      return namedOnly ? 'Выберите подписку Go: прежний путь для этой модели не объявлен' : null;
    }
    if (!goView) return null;
    const offers = goOffersFor(goView, scope, 'owner');
    if (choice.kind === 'explicit') {
      const account = choice.account;
      if (!offers.some((offer) => offer.account === account)) {
        return `Выбранная подписка «${account}» не подходит для этой машины, модели и усилия. Выберите другую или измените выбор.`;
      }
      return null;
    }
    if (!offers.some((offer) => offer.auto)) {
      return 'Авто сейчас недоступно для этой машины, модели и усилия: включите «Участвует в Авто» в настройках или выберите подписку.';
    }
    return null;
  }

  const goProblem = $derived.by(() => {
    if (!goEnabled) return null;
    if (auto) {
      if (goChoice.kind === 'absent') return null;
      if (!routeDecision || !isGoCandidate(routeDecision.harness, routeDecision.model) || !routeGoScope) return null;
      return goChoiceProblem(routeGoScope, routeNamedOnly);
    }
    return goChoiceProblem(directGoScope, directNamedOnly);
  });

  const gate = $derived.by(() => {
    if (!model) return { ok: false as const, reason: 'Открываю форму' };
    model.machineId = machineId;
    model.workdir = path;
    model.harness = harness;
    model.model = modelId;
    model.effort = effort;
    model.taskType = taskType;
    model.level = level;
    model.permission = permission;
    model.profile = profile;
    model.crunch = crunch;
    model.resumeText = resume;
    model.resumeNativeId = resumeNativeId;
    model.goChoice = effectiveGoChoice;
    model.nativeSelection = nativeSelection;
    model.autoBody = nativeSelection === 'native_auto' ? autoBody : null;
    model.effortsOverride = auto ? null : (launchModels.find((item) => item.id === modelId)?.efforts ?? null);
    if (nativeSelection) {
      if (nativeSelection !== 'stale' && goView?.native_start_available !== true) {
        return { ok: false as const, reason: 'Запуск с профилем пока недоступен' };
      }
      if (nativeSelection !== 'stale' && goLoading) {
        return { ok: false as const, reason: 'Дождитесь обновления профилей Go' };
      }
      if (!goUnavailable && matches) {
        return model.canSubmit;
      }
      return { ok: false as const, reason: 'Выбор профиля устарел. Сбросьте его или выберите профиль заново.' };
    }
    if (nativeChoices.length && !directOfferCount && !ambientSupports(baseModels, modelId, effort)) {
      return { ok: false as const, reason: 'Эта модель с выбранным усилием есть только в профиле Go. Выберите профиль.' };
    }
    const basic = model.canSubmit;
    if (!basic.ok) return basic;
    if (goProblem) return { ok: false as const, reason: goProblem };
    return basic;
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

  // При выбранном профиле Go не заменяем отозванный режим даже после его возвращения.
  $effect(() => {
    const modes = permissions;
    if (modes.includes(permission)) return;
    if (nativeSelection) {
      permission = '';
    } else if (modes.length) {
      permission = modes.includes(DEFAULT_PERMISSION_MODE) ? DEFAULT_PERMISSION_MODE : (modes[0] ?? '');
    }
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

  async function loadGoView(): Promise<void> {
    if (!goEnabled) return;
    const epoch = ++goEpoch;
    goLoading = true;
    try {
      const response = await getGoAccounts();
      if (epoch !== goEpoch) return;
      goView = response.data;
      goUnavailable = false;
    } catch (err) {
      if (epoch !== goEpoch) return;
      if (goAccountsUnavailable(err)) goView = null;
      goUnavailable = true;
    } finally {
      if (epoch === goEpoch) goLoading = false;
    }
  }

  onMount(() => {
    if (goEnabled) void loadGoView();
    return () => {
      goEpoch += 1;
    };
  });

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
      // У «Авто» каталога нет: прежняя модель ждёт возвращения к агенту.
      if (harness === AUTO_HARNESS) return;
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

  $effect(() => {
    const current = launchModels.find((item) => item.id === modelId);
    untrack(() => {
      if (current && isGoCandidate(harness, current.id)) {
        const same =
          stickyGoModel !== null &&
          stickyGoModel.id === current.id &&
          stickyGoModel.title === current.title &&
          stickyGoModel.efforts.length === current.efforts.length &&
          stickyGoModel.efforts.every((value, index) => value === current.efforts[index]);
        if (!same) {
          stickyGoModel = { id: current.id, title: current.title, efforts: [...current.efforts] };
        }
      } else if (stickyGoModel && stickyGoModel.id !== modelId) {
        stickyGoModel = null;
      }
    });
  });

  let creating = $state(false);
  let mounted = true;
  let deskHeading = $state<HTMLHeadingElement | null>(null);
  onMount(() => {
    if (!touch) deskHeading?.focus({ preventScroll: true });
    void authApi.methods().then((value) => (methods = value)).catch(() => {});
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

  const nativeReceipt = $derived(
    runtime ? [...runtime.journal.ops.values()].find((op) =>
      nativeCreate(op.kind) && op.state === 'committed') : undefined
  );

  const winner = $derived(nativeReceipt?.kind === 'create_go_native_auto'
    ? nativeReceipt.result as AutoReceipt : createdAuto);

  async function open(conversationId: string) {
    const receipt = nativeReceipt;
    const journal = runtime?.journal;
    const share = page.url.searchParams.get('share');
    if (share) await goto(resolve(`/share?id=${encodeURIComponent(share)}&conversation=${encodeURIComponent(conversationId)}` as '/share'));
    else await goto(resolve(`/c/${conversationId}` as '/'));
    if (receipt && (receipt.result as { conversation_id?: string })?.conversation_id === conversationId) {
      journal?.settle(receipt.key);
    }
  }

  async function send() {
    if (!model || !gate.ok || creating || pending || nativeReceipt) return;
    error = '';
    loginRequired = false;
    creating = true;
    const native = Boolean(nativeSelection);
    try {
      const created = await model.submit();
      // Форму закрыли, пока создание ждало связи: владелец уже в другом месте, и переносить его нельзя.
      if (mounted && created.receipt) createdAuto = created.receipt;
      else if (mounted) await open(created.conversationId);
    } catch (err) {
      if (!(err instanceof CreateCancelled)) {
        const refusal = native && err instanceof ApiError && autoRefusal(err.details?.detail);
        if (refusal) {
          error = refusal;
        } else if (native && err instanceof ApiError && ['go_accounts_conflict', 'capability_missing'].includes(err.code)) {
          nativeSelection = 'stale';
          error = 'Профиль Go недоступен. Обновите список профилей и выберите профиль заново.';
        } else {
          error = routeRefusalText(err, modelTitles, 'Не удалось создать сессию');
        }
        loginRequired = err instanceof ApiError && err.code === 'harness_auth_required';
        routeCheck += 1;
      }
      if (goEnabled) void loadGoView();
    } finally {
      creating = false;
    }
  }

  // Создание из прошлого открытия формы доводится до конца так же, как своё: готовая сессия открывается.
  let adopted = $state.raw<Op | null>(null);
  $effect(() => {
    if (!creating && (nativeReceipt || pending)) adopted = nativeReceipt ?? pending;
  });
  $effect(() => {
    const op = adopted;
    if (!op || op.kind === 'create_go_native_auto' || op.state !== 'committed') return;
    adopted = null;
    const id = (op.result as { conversation_id?: string } | undefined)?.conversation_id;
    if (id) void open(id);
  });

  function cancelCreate() {
    if (pending?.kind === 'create_conversation') runtime?.journal.discard(pending.key);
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
    {#if winner}
      <p class="hint winner" role="status">Чат создан. {autoResult(winner)}. Запуск ещё не подтверждён.</p>
      <Button full variant="primary" onclick={() => open(winner!.conversation_id)}>Открыть чат</Button>
    {:else}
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
      {#if harnessOptions.length > 0}
        <div class="agent">
          <p class="hint">Агент (обязательно)</p>
          <Segmented name="harness" label="Агент" options={harnessOptions} bind:value={harness} />
        </div>
      {/if}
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
      {#if auto}
        <AutoRoute
          {machineId}
          workdir={path}
          permission={permission}
          revision={runtime?.list.routingRevision}
          refresh={routeCheck}
          titles={modelTitles}
          onTask={(task) => { routeTask = task; }}
          native={Boolean(nativeSelection)}
          bind:taskType
          bind:level
          goChoice={goChoice}
          ondecision={(next) => {
            routeDecision = next;
          }}
        />
        {#if route}
          <Select
            label="Профиль Go"
            options={[{ value: '', label: 'Без профиля' }, { value: 'native_auto', label: 'Авто · профили Go' }]}
            value={nativeSelection === 'native_auto' ? nativeSelection : ''}
            disabled={goChoice.kind !== 'absent' || creating || Boolean(pending) || goLoading || goUnavailable}
            onchange={(event) => chooseNative(event.currentTarget.value === 'native_auto' ? 'native_auto' : null)}
          />
          <Button variant="text" busy={goLoading} onclick={loadGoView}>Обновить профили</Button>
        {/if}
        {#if routePickerScope && !nativeSelection}
          <div class="go-choice" data-go-choice-block>
            <GoSubscriptionPicker
              enabled={goEnabled}
              view={goView}
              scope={routePickerScope}
              bind:value={goChoice}
              loading={goLoading && !goView}
              unavailable={goUnavailable && !goView}
              disabled={creating || Boolean(pending)}
              absentLabel="По правилу"
              absentNote="По правилу применяется сохранённый выбор подписки Go у кандидата, пока вы не переопределите его для этого запуска."
            />
            <p class="hint" data-go-isolation-note>{GO_ISOLATION_NOTE}</p>
          </div>
        {/if}
      {:else}
        <ModelPickers {models} {harness} disabled={!selectedHarness} bind:modelId bind:effort />
        {#if nativeChoices.length}
          <NativeGoPicker
            rows={nativeChoices}
            selected={nativeSelection === 'stale' ? null : nativeSelection}
            disabled={goChoice.kind !== 'absent' || creating || Boolean(pending)}
            loading={goLoading}
            unavailable={goUnavailable}
            startAvailable={goView?.native_start_available === true}
            refresh={loadGoView}
            choose={chooseNative}
          />
        {/if}
        {#if !nativeSelection && directGoScope && (goChoice.kind !== 'absent' || directOfferCount > 0)}
          <div class="go-choice" data-go-choice-block>
            <GoSubscriptionPicker
              enabled={goEnabled}
              view={goView}
              scope={directGoScope}
              bind:value={goChoice}
              loading={goLoading && !goView}
              unavailable={goUnavailable && !goView}
              disabled={creating || Boolean(pending)}
            />
            <p class="hint" data-go-isolation-note>{GO_ISOLATION_NOTE}</p>
          </div>
        {/if}
      {/if}
    {/if}
    {#if nativeSelection === 'native_auto' && autoBody && matches}
      {#key JSON.stringify([autoBody, scopeKey, goLoading, gate.ok])}
        <NativeAutoPreview body={autoBody} harnesses={route?.harnesses ?? [harness]} disabled={!gate.ok || creating || Boolean(pending)} />
      {/key}
    {/if}
    {#if nativeSelection && !creating && !pending}
      <Button variant="text" onclick={() => { nativeSelection = null; }}>Сбросить выбор профиля</Button>
    {/if}
    {#if permissionOptions.length > 0}
      <Select
        label="Режим разрешений"
        options={permissionOptions}
        bind:value={permission}
        hint={auto || !permission ? undefined : permissionPickerHint(permission, provider, selectedHarness?.sandbox_unavailable)}
      />
    {/if}
    <Select label="Инструкции" options={presetOptions} bind:value={profile} hint={selectedPreset?.description} />
    <Toggle block label="Кранч" hint="Продолжать после восстановления лимитов" bind:checked={crunch} />
    {#if crunch}<Textarea label="Текст продолжения" bind:value={resume} />{/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    {#if loginRequired && machineId}
      <Button full onclick={() => (loginOpen = true)}>Войти в OpenCode</Button>
    {/if}
    {#if model?.errors.machine}<p class="error">{model.errors.machine}</p>{/if}
    {#if stalled}<p class="hint" role="status" data-role="create-waiting">{nativeCreate(pending?.kind)
      ? 'Ждём подтверждения создания сессии Go. Приложение повторит тот же запрос, когда хаб сможет ответить.'
      : 'Нет связи с хабом. Сессия создастся, когда связь вернётся'}</p>{/if}
    {#if creating || pending || nativeReceipt}
      <Button variant="primary" full disabled reason="Сессия создаётся" onclick={send}>Создаю…</Button>
      {#if stalled && pending?.kind === 'create_conversation'}<Button variant="text" full onclick={cancelCreate}>Отменить создание</Button>{/if}
    {:else if gate.ok}
      <Button variant="primary" full onclick={send}>Создать</Button>
    {:else}
      <div class="blocked">
        <Button variant="primary" full disabled reason={gate.reason}>Создать</Button>
      </div>
    {/if}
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
{#if loginOpen && machineId}
  <OpenCodeLoginSheet {runtime} open={loginOpen} {machineId} machineName={machine?.name ?? 'этой машине'} onclose={() => (loginOpen = false)} />
{/if}
<StepUpPrompt password={methods.password} passkey={methods.passkey} />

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
  .go-choice { display: grid; gap: var(--s2); min-width: 0; }
  .agent { display: grid; gap: var(--s2); }
  /* Под кнопкой причина может оказаться за нижней границей листа. */
  .blocked { display: flex; flex-direction: column-reverse; gap: var(--s2); }
  .blocked :global(.reason) { margin: 0; }
  .summary { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2) var(--s4); }
  .summary-line { flex: 1 1 0; min-width: 0; margin: 0; color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .error { margin: 0; color: var(--danger); }
  .winner { overflow-wrap: anywhere; }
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
