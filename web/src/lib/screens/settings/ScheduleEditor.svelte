<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import { createSchedule, getRoutingPolicy, getScheduleDefaults, getSchedule, patchSchedule, previewSchedule, previewScheduleAuto } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError } from '#lib/api/http.js';
  import { catalogModelLabel } from '#lib/format/modelResolution.js';
  import { DEFAULT_PERMISSION_MODE, effortLabel, permissionLabel, permissionPickerHint } from '#lib/format/labels.js';
  import ModelPicker from '#lib/models/ModelPicker.svelte';
  import type { Runtime } from '#lib/app/runtime.js';
  import type { SchedulesStore } from '#lib/stores/schedules.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import Select from '#lib/ui/Select.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import WorkdirField from '../sessions/WorkdirField.svelte';
  import GoSubscriptionPicker from '#lib/go/GoSubscriptionPicker.svelte';
  import { getGoAccounts, goAccountsUnavailable } from '#lib/go/api.js';
  import { goControlsEnabled } from '#lib/go/release.js';
  import type { components } from '#lib/api/generated/openapi.js';
  import type { PolicyTask } from '#lib/go/nativeAuto.js';
  import type { GoAccountsView, ScheduleChoice } from '#lib/go/types.js';
  import { projectGoViewForSchedule } from '#lib/routing/goView.js';
  import { keptHarness, machineProblem, workdirProblem } from '../sessions/newSessionModel.js';
  import { sortPresets, type PresetSummaryLike } from '../presets/presetsModel.js';
  import { sessionMachines } from '../machines/runner.js';
  import {
    CRON_PRESETS, OVERLAP_OPTIONS, defaultTimezone, fireTime, parseCron,
    scheduleGoCreateValue, scheduleGoPatchValue, scheduleGoState, sessionGoAccount,
    type Schedule, type ScheduleTarget
  } from './schedules.js';

  let { schedule = null, runtime, store, done, cancel, goEnabled = goControlsEnabled() }: {
    schedule: Schedule | null;
    runtime: Runtime;
    store: SchedulesStore;
    done: (scheduleId: string) => void;
    cancel: () => void;
    goEnabled?: boolean;
  } = $props();

  const browserZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  // Форма живёт одной правкой: пропс читаем только один раз при открытии редактора.
  const initial = untrack(() => {
    const target = schedule?.target;
    const isNew = target?.kind === 'new_session';
    return {
      name: schedule?.name ?? '',
      cron: schedule?.cron ?? '0 9 * * *',
      timezone: schedule?.timezone ?? defaultTimezone(null, browserZone),
      prompt: schedule?.prompt ?? '',
      precheck: schedule?.precheck ?? '',
      precheckTimeout: schedule?.precheck_timeout_seconds ?? 60,
      catchUp: schedule?.catch_up_minutes ?? 30,
      overlap: schedule?.overlap ?? 'skip',
      titleTemplate: schedule?.title_template ?? '{name} · {date}',
      targetKind: (target?.kind ?? 'new_session') as 'new_session' | 'existing_session' | 'session_report',
      machineId: isNew && target?.kind === 'new_session' ? target.machine_id : '',
      path: isNew && target?.kind === 'new_session' ? target.workdir : '',
      executorMode: (isNew && target?.kind === 'new_session' && target.executor ? 'explicit' : 'route') as 'route' | 'explicit',
      taskType: isNew && target?.kind === 'new_session' ? (target.route?.task_type ?? '') : '',
      level: isNew && target?.kind === 'new_session' ? (target.route?.level ?? '') : '',
      harness: isNew && target?.kind === 'new_session' ? (target.executor?.harness ?? '') : '',
      modelId: isNew && target?.kind === 'new_session' ? (target.executor?.model ?? '') : '',
      effort: isNew && target?.kind === 'new_session' ? (target.executor?.effort ?? '') : '',
      presetId: isNew && target?.kind === 'new_session' ? (target.preset ?? 'clean') : 'clean',
      permission: isNew && target?.kind === 'new_session' ? (target.permission_mode ?? '') : '',
      groupId: isNew && target?.kind === 'new_session' ? (target.group_id ?? '') : '',
      sessionId: target?.kind === 'existing_session' || target?.kind === 'session_report' ? target.conversation_id : '',
      wasExistingTarget: target?.kind === 'existing_session',
      initialExistingSessionId: target?.kind === 'existing_session' ? target.conversation_id : '',
      baseRevision: schedule?.revision ?? 0
    };
  });
  const initialGo = untrack(() =>
    schedule ? scheduleGoState(schedule) : { choice: { kind: 'absent' } as ScheduleChoice },
  );
  let goChoice = $state<ScheduleChoice>(initialGo.choice);
  let goRaw = $state<unknown>(initialGo.raw);
  let goTouched = $state(false);
  let goRefused = $state(false);
  let goField: HTMLDivElement | undefined = $state();
  let goView = $state<GoAccountsView | null>(null);
  let goLoading = $state(false);
  let goUnavailable = $state(false);
  let goLoaded = false;
  let name = $state(initial.name);
  let cron = $state(initial.cron);
  let timezone = $state(initial.timezone);
  let prompt = $state(initial.prompt);
  let precheck = $state(initial.precheck);
  let precheckTimeout = $state<number | null>(initial.precheckTimeout);
  let catchUp = $state<number | null>(initial.catchUp);
  let overlap = $state(initial.overlap);
  let titleTemplate = $state(initial.titleTemplate);
  let targetKind = $state(initial.targetKind);
  let machineId = $state(initial.machineId);
  let path = $state(initial.path);
  let executorMode = $state(initial.executorMode);
  let taskType = $state(initial.taskType);
  let level = $state(initial.level);
  let harness = $state(initial.harness);
  let modelId = $state(initial.modelId);
  let effort = $state(initial.effort);
  let presetId = $state(initial.presetId);
  let permission = $state(initial.permission);
  let groupId = $state(initial.groupId);
  let sessionId = $state(initial.sessionId);
  let policyTasks = $state<Record<string, PolicyTask>>({});
  const selectedSessionRow = $derived(
    sessionId ? (runtime.list.items.get(sessionId) as { go_account?: unknown } | undefined) : undefined,
  );
  const pinnedAccount = $derived(sessionGoAccount(selectedSessionRow));
  const existingBinding = $derived.by(() => {
    if (pinnedAccount) return 'bound' as const;
    if (!selectedSessionRow) return 'missing' as const;
    const raw = selectedSessionRow.go_account;
    if (raw === null) return 'unbound' as const;
    if (typeof raw === 'string' && raw.trim() === '') return 'unbound' as const;
    if (raw !== undefined) return 'unbound' as const;
    return 'incomplete' as const;
  });
  const existingTargetChanged = $derived(
    targetKind === 'existing_session' &&
      (!initial.wasExistingTarget || sessionId !== initial.initialExistingSessionId),
  );
  const goCandidates = $derived.by(() => {
    const items = policyTasks[taskType]?.candidates ?? [];
    return items.map((item) => {
      const candidate = item && typeof item === 'object' ? (item as Record<string, unknown>) : {};
      return {
        harness: typeof candidate.harness === 'string' ? candidate.harness : '',
        model: typeof candidate.model === 'string' ? candidate.model : '',
        effort: typeof candidate.effort === 'string' ? candidate.effort : '',
        levels: Array.isArray(candidate.levels)
          ? candidate.levels.filter((value): value is string => typeof value === 'string')
          : [],
      };
    });
  });
  const goProjection = $derived(projectGoViewForSchedule(goView, machineId, goCandidates, level));
  type AutoPreview = components['schemas']['ScheduleAutoPreview'];
  let autoPreview = $state.raw<AutoPreview | null>(null);
  let autoFailed = $state(false);
  let autoRetry = $state(0);
  let selectedRevision = $state<string | null>(null);
  const autoAvailable = $derived(Boolean(autoPreview?.revision && autoPreview.candidates.length));
  const autoConfirmed = $derived(autoAvailable && selectedRevision === autoPreview?.revision);
  const nativeChosen = $derived(goChoice.kind === 'native_auto');
  const nativeChoice = $derived(targetKind === 'new_session' && executorMode === 'route' &&
    (nativeChosen || (schedule && goChoice.kind === 'explicit' && goProjection.nativeLabels?.includes(goChoice.account))));
  const goTargetProblem = $derived.by(() => {
    const hasChoice = goChoice.kind !== 'absent' || goRaw !== undefined;
    if (!hasChoice) return '';
    if (nativeChosen) {
      if (targetKind !== 'new_session' || executorMode !== 'route') return 'Авто с профилями Go доступно только для нового чата по маршруту.';
      if (presetId && presetId !== 'clean') return 'Для Авто с профилями Go выберите «Без инструкций».';
      if ((goTouched || goRefused) && !autoConfirmed) return 'Перед сохранением снова выберите Авто для текущих условий запуска.';
    }
    if (
      targetKind === 'session_report' ||
      (targetKind === 'new_session' && executorMode !== 'route')
    ) {
      return 'Для этой цели нельзя выбрать подписку Go. Очистите выбор или вернитесь к маршруту, чтобы сохранить расписание.';
    }
    if (targetKind !== 'existing_session' || !sessionId) return '';
    if (pinnedAccount) {
      if (goChoice.kind === 'explicit' && goChoice.account !== pinnedAccount) {
        return `Чат закреплён за аккаунтом ${pinnedAccount}, а в расписании выбран аккаунт ${goChoice.account}. Сервер отклонит сохранение расписания: очистите выбор или выберите чат с другим закреплённым аккаунтом.`;
      }
      return '';
    }
    if (existingBinding === 'unbound') {
      return 'В выбранном чате нет закреплённой подписки Go. Сервер отклонит сохранение расписания с выбором Go: очистите выбор или выберите чат с закреплённой подпиской.';
    }
    if (!existingTargetChanged) return '';
    if (existingBinding === 'missing') {
      return 'Выбранного чата нет в списке. Пока привязка Go не подтверждена, сохранение недоступно. Дождитесь загрузки чата, очистите выбор или выберите другой чат.';
    }
    return 'В списке нет сведений о закреплённом аккаунте Go. Пока привязка не подтверждена, сохранение недоступно. Очистите выбор или выберите чат с подтверждённой привязкой.';
  });
  // Отказ хаба по цели (`details.field = target`) стоит у поля сессии и гаснет, когда цель меняется.
  let targetError = $state('');

  let preview = $state<string[]>([]);
  let previewError = $state('');
  let previewing = $state(false);
  let error = $state('');
  let conflict = $state(false);
  let saving = $state(false);
  let baseRevision = $state(initial.baseRevision);
  let taskTypes = $state<{ key: string; title: string }[]>([]);
  const opKey = crypto.randomUUID();

  const BUILTIN_PRESETS: PresetSummaryLike[] = [
    { id: 'clean', kind: 'clean', purpose: 'instructions', title: 'Без инструкций', description: 'Без личных инструкций владельца', revision: null, text_bytes: null, created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null }, last_edit: null, used_by: 0 },
    { id: 'owner', kind: 'owner', purpose: 'instructions', title: 'Как у владельца', description: 'Конфигурация агента владельца без изменений', revision: null, text_bytes: null, created: { by: 'builtin', conversation_id: null, conversation_title: null, at: null }, last_edit: null, used_by: 0 }
  ];

  // Расписание запускает сессию, а раннеры сессий не принимают: в выборе только обычные машины.
  const machines = $derived(sessionMachines([...runtime.machines.items.values()]));
  const machine = $derived(machines.find((item) => item.id === machineId));
  const harnesses = $derived(machine?.harnesses ?? []);
  const selectedHarness = $derived(harnesses.find((item) => item.id === harness));
  const models = $derived(selectedHarness?.models ?? []);
  const efforts = $derived(models.find((item) => item.id === modelId)?.efforts ?? []);
  // У фиксированного маршрута нет ручного выбора агента. Режим берём у единственного кандидата.
  const permissionHarness = $derived(nativeChoice
    ? harnesses.find((item) => item.id === goCandidates[0]?.harness)
    : selectedHarness);
  const permissions = $derived(nativeChosen
    ? [...new Set(harnesses.filter((item) => goCandidates.some((candidate) => candidate.harness === item.id)).flatMap((item) => item.permission_modes ?? []))]
    : permissionHarness?.permission_modes ?? []);
  // Боковая копия — скрытый читатель родителя: ни отчёт, ни ввод ей не адресуют.
  const sessions = $derived([...runtime.list.items.values()].filter((item) => !item.archived && !item.side_of).sort((a, b) => Date.parse(b.last_activity_at ?? b.created_at) - Date.parse(a.last_activity_at ?? a.created_at)));
  const groups = $derived(runtime.list.groups);
  const presets = $derived(runtime.list.presets.length > 0 ? sortPresets([...runtime.list.presets]) : BUILTIN_PRESETS);

  const machineOptions = $derived([
    { value: '', label: 'Выберите машину' },
    ...machines.map((item) => {
      const problem = machineProblem(item);
      return { value: item.id, label: `${item.name}${problem ? ` · ${problem}` : ''}`, disabled: Boolean(problem) };
    })
  ]);
  const taskOptions = $derived([
    { value: '', label: 'Выберите тип задачи' },
    ...taskTypes.map((item) => ({ value: item.key, label: item.title || item.key }))
  ]);
  const levelOptions = $derived([
    { value: '', label: 'По умолчанию' },
    ...['low', 'medium', 'high', 'xhigh'].map((value) => ({ value, label: value }))
  ]);
  const modelOptions = $derived([{ value: '', label: 'Выбрать' }, ...models.map((item) => ({ value: item.id, label: catalogModelLabel(item), free: item.free, benchmarks: item.benchmarks }))]);
  const effortOptions = $derived([{ value: '', label: 'Выбрать' }, ...efforts.map((item) => ({ value: item, label: effortLabel(item) }))]);
  const permissionOptions = $derived.by(() => {
    const options = permissions.map((value) => ({ value, label: permissionLabel(value) }));
    if (nativeChoice && permission && !permissions.includes(permission)) {
      return [{ value: permission, label: permissionLabel(permission), disabled: true }, ...options];
    }
    return options;
  });
  const presetOptions = $derived(presets.map((item) => ({ value: item.id, label: item.title })));
  const sessionOptions = $derived([
    { value: '', label: 'Выберите сессию' },
    ...sessions.map((item) => ({ value: item.id, label: `${item.title} · ${item.machine.name}` }))
  ]);
  const groupOptions = $derived([
    { value: '', label: 'Без группы' },
    ...groups.map((item) => ({ value: item.id, label: item.name }))
  ]);

  onMount(() => {
    if (goEnabled && !goLoaded) {
      goLoaded = true;
      void loadGoAccounts();
    }
    void getRoutingPolicy().then((response) => {
      const view = response.data as {
        builtin?: { task_types?: Record<string, PolicyTask> };
        policy?: { task_types?: Record<string, PolicyTask> } | null;
      };
      const types = { ...(view.builtin?.task_types ?? {}), ...(view.policy?.task_types ?? {}) };
      policyTasks = types;
      taskTypes = Object.entries(types).map(([key, value]) => ({
        key,
        title: typeof value?.title === 'string' ? value.title : key,
      }));
    }).catch(() => undefined);
    // Новое расписание берёт пояс владельца; сохранённое остаётся при своём поясе.
    if (schedule) { void refreshPreview(); return; }
    void getScheduleDefaults()
      .then((response) => {
        if (timezone === initial.timezone) timezone = defaultTimezone(response.data.timezone, browserZone);
      })
      .catch(() => undefined)
      .finally(() => { void refreshPreview(); });
  });

  $effect(() => { void sessionId; void targetKind; void executorMode; void taskType; void level; targetError = ''; });
  $effect(() => { void machineId; harness = keptHarness(harnesses, harness); });
  $effect(() => { void harness; if (modelId && !models.some((item) => item.id === modelId)) modelId = models[0]?.id ?? ''; });
  $effect(() => {
    const modes = permissions;
    if (nativeChoice) {
      if (!permission) permission = DEFAULT_PERMISSION_MODE;
      return;
    }
    if (modes.length > 0 && !modes.includes(permission)) {
      permission = modes.includes(DEFAULT_PERMISSION_MODE) ? DEFAULT_PERMISSION_MODE : (modes[0] ?? '');
    }
  });

  // Выбор Авто заполняет пустой режим. Для хаба оба значения уже равны.
  const autoPermission = $derived(permission || DEFAULT_PERMISSION_MODE);

  // Только хаб знает происхождение расписания. При изменении цели
  // прежнее подтверждение теряет силу, даже если метки остались теми же.
  $effect(() => {
    void autoRetry;
    selectedRevision = null;
    autoPreview = null;
    autoFailed = false;
    if (!goEnabled || !goView?.native_start_available || targetKind !== 'new_session' ||
        executorMode !== 'route' || !machineId || !taskType || workdirProblem(path.trim())) return;
    const controller = new AbortController();
    const { signal } = controller;
    void previewScheduleAuto({
      target: buildTarget(autoPermission),
      ...(schedule ? { schedule_id: schedule.id, base_revision: baseRevision } : {}),
    }, { signal }).then(({ data }) => {
      if (!signal.aborted) autoPreview = data;
    }).catch((err) => {
      if (signal.aborted) return;
      autoFailed = true;
      if (err instanceof ApiError && err.code === 'schedule_revision_conflict') conflict = true;
    });
    return () => controller.abort();
  });

  function profileText(profile: AutoPreview['candidates'][number]) {
    const harness = profile.harness === 'pi' ? 'Pi' : 'OpenCode';
    return [profile.label, harness, profile.model, effortLabel(profile.effort)].join(' · ');
  }

  async function loadGoAccounts() {
    if (!goEnabled) return;
    goLoading = true;
    try {
      goView = (await getGoAccounts()).data;
      goUnavailable = false;
    } catch (err) {
      goUnavailable = true;
      if (goAccountsUnavailable(err)) goView = null;
    } finally {
      goLoading = false;
    }
  }

  async function refreshPreview() {
    if (!parseCron(cron)) { preview = []; previewError = 'Некорректное выражение cron'; return; }
    previewing = true; previewError = '';
    try {
      preview = (await previewSchedule({ cron: cron.trim(), timezone, count: 5 })).data;
    } catch {
      preview = [];
      previewError = 'Не удалось получить времена запусков. Проверьте выражение cron';
    } finally { previewing = false; }
  }

  function pickPreset(value: string) {
    const preset = CRON_PRESETS.find((item) => item.id === value);
    if (preset) cron = preset.cron;
  }

  function validate(): string | null {
    if (!name.trim()) return 'Укажите название';
    if (!parseCron(cron)) return 'Некорректное выражение cron';
    if (!prompt.trim()) return 'Введите подсказку для запуска';
    if (targetKind === 'new_session') {
      if (!machineId || machineProblem(machine)) return 'Выберите доступную машину';
      if (!path.trim() || workdirProblem(path.trim())) return 'Укажите корректную рабочую папку';
      if (executorMode === 'route') { if (!taskType) return 'Выберите тип задачи'; }
      else if (!harness || !modelId || !effort) return 'Выберите агента, модель и усилие';
    } else if (!sessionId) return 'Выберите сессию';
    if (goTargetProblem) return goTargetProblem;
    if (precheckTimeout !== null && (!Number.isInteger(precheckTimeout) || precheckTimeout < 1 || precheckTimeout > 300)) return 'Таймаут предпроверки: от 1 до 300 секунд';
    if (catchUp !== null && (!Number.isInteger(catchUp) || catchUp < 0 || catchUp > 1440)) return 'Окно догона: от 0 до 1440 минут';
    return null;
  }

  function buildTarget(mode = permission): ScheduleTarget {
    if (targetKind === 'session_report') return { kind: 'session_report', conversation_id: sessionId };
    if (targetKind === 'existing_session') return { kind: 'existing_session', conversation_id: sessionId };
    return {
      kind: 'new_session',
      machine_id: machineId,
      workdir: path.trim().replace(/(?<=.)\/+$/, ''),
      ...(executorMode === 'route'
        ? { route: { task_type: taskType, ...(level ? { level } : {}) } }
        : { executor: { harness, model: modelId, effort } }),
      ...(presetId ? { preset: presetId } : {}),
      ...(mode ? { permission_mode: mode } : {}),
      ...(groupId ? { group_id: groupId } : {})
    };
  }

  async function refresh() {
    if (!schedule) return;
    try {
      const fresh = (await getSchedule(schedule.id)).data;
      baseRevision = fresh.revision;
      name = fresh.name; cron = fresh.cron; timezone = fresh.timezone;
      prompt = fresh.prompt; precheck = fresh.precheck ?? '';
      precheckTimeout = fresh.precheck_timeout_seconds; catchUp = fresh.catch_up_minutes;
      overlap = fresh.overlap; titleTemplate = fresh.title_template;
      targetKind = fresh.target.kind;
      if (fresh.target.kind === 'new_session') {
        machineId = fresh.target.machine_id; path = fresh.target.workdir;
        executorMode = fresh.target.executor ? 'explicit' : 'route';
        taskType = fresh.target.route?.task_type ?? ''; level = fresh.target.route?.level ?? '';
        harness = fresh.target.executor?.harness ?? ''; modelId = fresh.target.executor?.model ?? '';
        effort = fresh.target.executor?.effort ?? '';
        presetId = fresh.target.preset ?? 'clean'; permission = fresh.target.permission_mode ?? '';
        groupId = fresh.target.group_id ?? '';
      } else sessionId = fresh.target.conversation_id;
      const freshGo = scheduleGoState(fresh);
      goChoice = freshGo.choice;
      goRaw = freshGo.raw;
      goTouched = false;
      goRefused = false;
      conflict = false; error = '';
      void refreshPreview();
    } catch { error = 'Не удалось обновить расписание. Повторите при восстановлении связи'; }
  }

  async function save() {
    if (saving) return;
    error = ''; conflict = false;
    const problem = validate();
    if (problem) { error = problem; return; }
    saving = true;
    const body = {
      name: name.trim(), cron: cron.trim(), timezone, prompt: prompt.trim(),
      ...(nativeChosen && goTouched && selectedRevision ? { native_auto_revision: selectedRevision } : {}),
      target: buildTarget(), precheck: precheck.trim() || null,
      precheck_timeout_seconds: precheckTimeout ?? 60,
      catch_up_minutes: catchUp ?? 30, overlap, title_template: titleTemplate.trim() || '{name} · {date}'
    };
    try {
      if (schedule) {
        const patch = {
          ...body,
          base_revision: baseRevision,
          ...(goTouched ? { go_intent: scheduleGoPatchValue({ choice: goChoice }) } : {}),
        };
        await patchSchedule(schedule.id, patch, opKey);
        await store.load();
        done(schedule.id);
      } else {
        const goValue = goRaw === undefined ? scheduleGoCreateValue({ choice: goChoice }) : null;
        const created = await createSchedule(
          { ...body, ...(goValue ? { go_intent: goValue } : {}) },
          opKey,
        );
        await store.load();
        done(created.data.id);
      }
    } catch (err) {
      if (err instanceof ApiError && err.code === 'schedule_revision_conflict') {
        conflict = true;
      } else if (err instanceof ApiError && err.code === 'schedule_invalid' && err.details?.field === 'go_intent' && goField) {
        goRefused = true;
        if (nativeChosen) autoRetry += 1;
        await tick();
        goField?.querySelector('select')?.focus();
        goField?.scrollIntoView?.({ block: 'center' });
      } else if (err instanceof ApiError && err.code === 'schedule_invalid' && err.details?.field === 'target') {
        targetError = err.message.trim() || errorText(err, 'Некорректная цель расписания');
      } else {
        error = errorText(err, 'Не удалось сохранить расписание. Повторите при восстановлении связи');
      }
    } finally { saving = false; }
  }

  function chooseGo(next: ScheduleChoice): void {
    if (next.kind === 'native_auto' && !autoAvailable) return;
    selectedRevision = next.kind === 'native_auto' ? autoPreview?.revision ?? null : null;
    goChoice = next;
    goRaw = undefined;
    goTouched = true;
    goRefused = false;
    targetError = '';
  }

  function number(value: string): number | null {
    if (value.trim() === '') return null;
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
</script>

<section data-schedule-editor class="editor" aria-label="Редактор расписания">
  <a class="back" href="#/schedules" onclick={(event) => { event.preventDefault(); cancel(); }}>К расписанию</a>
  <h2>{schedule ? 'Правка расписания' : 'Новое расписание'}</h2>
  {#if conflict}
    <p class="error" role="alert">Расписание изменено с другого устройства. Обновите и повторите правку.</p>
    <Button onclick={() => void refresh()}>Обновить</Button>
  {/if}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  <div class="fields">
    <Field label="Название">
      {#snippet children({ id })}<input {id} bind:value={name} placeholder="Например, разбор коммитов" />{/snippet}
    </Field>

    <Segmented name="cron-preset" label="Шаблон расписания"
      options={[{ value: '', label: 'Своё' }, ...CRON_PRESETS.map((item) => ({ value: item.id, label: item.label }))]}
      value={CRON_PRESETS.find((item) => item.cron === cron)?.id ?? ''}
      onchange={(value) => pickPreset(value)} />
    <Field label="Cron (5 полей)" hint="Минута, час, день, месяц, день недели. Не чаще одного раза в 5 минут">
      {#snippet children({ id })}<input {id} bind:value={cron} class="mono" spellcheck={false} />{/snippet}
    </Field>
    <div class="preview" data-role="schedule-preview">
      <div class="preview-head"><span>Следующие 5 запусков · {timezone}</span><Button onclick={() => void refreshPreview()}>Показать</Button></div>
      {#if previewError}<p class="error" role="alert">{previewError}</p>{/if}
      {#if previewing}<p class="note">Считаю времена…</p>{/if}
      {#if preview.length > 0}
        <ul>{#each preview as item (item)}<li>{fireTime(item, timezone)}</li>{/each}</ul>
      {/if}
    </div>
    <Field label="Часовой пояс" hint="IANA-имя, например Europe/Moscow">
      {#snippet children({ id })}<input {id} bind:value={timezone} spellcheck={false} />{/snippet}
    </Field>

    <h3>Цель запуска</h3>
    <Segmented name="schedule-target" label="Цель запуска"
      options={[{ value: 'new_session', label: 'Новая сессия' }, { value: 'existing_session', label: 'Сообщение в сессию' }, { value: 'session_report', label: 'Отчёт из сессии' }]}
      bind:value={targetKind} />

    {#if targetKind === 'new_session'}
      <Select label="Машина" options={machineOptions} bind:value={machineId} />
      <WorkdirField {machineId} bind:value={path} />
      <Segmented name="schedule-executor" label="Исполнитель"
        options={[{ value: 'route', label: 'Маршрут' }, { value: 'explicit', label: 'Вручную' }]}
        bind:value={executorMode} />
      {#if executorMode === 'route'}
        <Select label="Тип задачи" options={taskOptions} bind:value={taskType} />
        <Select label="Уровень" options={levelOptions} bind:value={level} hint="Необязательно: влияет на выбор исполнителя политикой" />
      {:else}
        {#if harnesses.length > 0}
          <Segmented name="schedule-harness" label="Агент" options={harnesses.map((item) => ({ value: item.id, label: item.title }))} bind:value={harness} />
        {/if}
        <div class="pair">
          <ModelPicker label="Модель" {harness} options={modelOptions} bind:value={modelId} />
          <Select label="Усилие" options={effortOptions} bind:value={effort} />
        </div>
      {/if}
      {#if goEnabled && targetKind === 'new_session' && executorMode === 'route' && (goView || goLoading || goUnavailable || goChoice.kind !== 'absent' || goRaw !== undefined)}
        <div class="go-schedule" data-schedule-go bind:this={goField}>
          <GoSubscriptionPicker
            enabled
            view={goProjection.view}
            scope={goProjection.scope}
            nativeLabels={goProjection.nativeLabels ?? []}
            nativeAuto={autoAvailable}
            {nativeChosen}
            onNativeAuto={() => chooseGo({ kind: 'native_auto' })}
            value={goChoice.kind === 'native_auto' ? { kind: 'absent' } : goChoice}
            onchange={chooseGo}
            loading={goLoading}
            unavailable={goUnavailable}
          />
          {#if nativeChosen && autoPreview}
            <p class="note">{autoPreview.origin === 'delegate' ? 'Расписание создано агентом. Действуют разрешения для делегатов.' : 'Действуют разрешения владельца.'}</p>
            {#if autoPreview.saved.length}
              <p class="note" data-auto-saved>Сохранено ранее — {autoPreview.saved.map(profileText).join(', ')}.</p>
            {/if}
            {#if autoAvailable}
              <p class="note" data-auto-candidates>{autoConfirmed ? 'Выбрано для сохранения' : 'При повторном выборе'} — {autoPreview.candidates.map(profileText).join(', ')}.</p>
              {#if !autoConfirmed}
                <Button onclick={() => chooseGo({ kind: 'native_auto' })}>Снова выбрать Авто для профилей Go</Button>
              {/if}
            {:else}
              <p class="note">Нет подходящих профилей для нового выбора. Проверьте маршрут и разрешения.</p>
              <Button onclick={() => autoRetry += 1}>Обновить список профилей</Button>
            {/if}
          {:else if autoFailed && nativeChosen}
            <p class="note">Не удалось проверить доступные профили.</p>
            <Button onclick={() => autoRetry += 1}>Повторить проверку</Button>
          {/if}
          {#if goRefused}
            <p class="error" role="alert">Расписание не сохранено. Выберите подписку Go заново для новых условий запуска.</p>
            {#if nativeChoice && goChoice.kind === 'explicit' && !goLoading && !goUnavailable}
              <Button onclick={() => chooseGo(goChoice)}>Снова выбрать «{goChoice.account}»</Button>
            {/if}
          {:else if nativeChoice && goTouched && (!nativeChosen || autoConfirmed)}
            <p class="note" role="status">{nativeChosen ? 'Выбрано Авто.' : 'Подписка выбрана.'} Сохраните расписание.</p>
          {/if}
          {#if goRaw !== undefined}
            <p class="note" role="status" data-role="schedule-go-unknown">Сохранённый выбор подписки Go не распознан. Он сохранится без изменений, пока вы не выберете другой.</p>
          {/if}
        </div>
      {/if}
      <Select label="Инструкции" options={presetOptions} bind:value={presetId} hint={presets.find((item) => item.id === presetId)?.description} />
      {#if permissionOptions.length > 0}
        <Select label="Режим разрешений" options={permissionOptions} bind:value={permission} hint={permissionPickerHint(permission, permissionHarness?.provider ?? 'claude', permissionHarness?.sandbox_unavailable)} />
      {/if}
      <Select label="Группа" options={groupOptions} bind:value={groupId} />
    {:else}
      <Select label="Сессия" options={sessionOptions} bind:value={sessionId} error={targetError || undefined}
        hint={targetKind === 'existing_session' ? 'Подсказка придёт в очередь выбранной сессии как обычный ввод' : undefined} />
    {/if}
    {#if goEnabled && goTargetProblem}
      <div class="go-schedule go-incompatible" data-role="schedule-go-incompatible" role="alert">
        <p class="warning">{goTargetProblem}</p>
        <span data-role="schedule-go-clear"><Button onclick={() => chooseGo({ kind: 'absent' })}>Очистить выбор подписки Go</Button></span>
      </div>
    {:else if goEnabled && targetKind === 'existing_session' && sessionId}
      {#if pinnedAccount}
        <p class="note" role="status" data-role="schedule-go-pinned">
          Существующий чат продолжается в закреплённом аккаунте {pinnedAccount}; аккаунт не меняется.{goRaw !== undefined
            ? ' Сохранённый выбор расписания не распознан и не заменён.'
            : goChoice.kind === 'auto'
              ? ' Выбор расписания — Авто.'
              : goChoice.kind === 'explicit'
                ? ` В расписании выбран аккаунт ${goChoice.account}.`
                : ''}
        </p>
      {:else if goChoice.kind !== 'absent' || goRaw !== undefined}
        <p class="note" role="status" data-role="schedule-go-pinned">
          Привязка чата в списке не подтверждена; сохранённый выбор расписания {#if goChoice.kind === 'explicit'}(аккаунт {goChoice.account}){:else if goChoice.kind === 'auto'}— Авто{:else}не распознан и не заменён{/if}, аккаунт не меняется.
        </p>
      {/if}
    {/if}
    {#if targetError && targetKind === 'new_session'}
      <p class="error" role="alert" data-role="schedule-target-error">{targetError}</p>
    {/if}

    <Textarea label="Подсказка" bind:value={prompt} rows={4}
      hint={targetKind === 'session_report' ? 'Копия сессии только читает её историю и отвечает на этот промпт; ответ придёт карточкой в ленту сессии.' : undefined} />
    <Textarea label="Предпроверка" bind:value={precheck} rows={2} hint="Необязательная команда: ненулевой код отменяет запуск" mono />
    <div class="pair">
      <Field label="Таймаут предпроверки, с">
        {#snippet children({ id })}<input {id} type="number" min="1" max="300" value={precheckTimeout ?? ''} oninput={(event) => precheckTimeout = number(event.currentTarget.value)} />{/snippet}
      </Field>
      <Field label="Окно догона, мин.">
        {#snippet children({ id })}<input {id} type="number" min="0" max="1440" value={catchUp ?? ''} oninput={(event) => catchUp = number(event.currentTarget.value)} />{/snippet}
      </Field>
    </div>
    <Segmented name="schedule-overlap" label="Пересечения" options={[...OVERLAP_OPTIONS].map((item) => ({ value: item.value, label: item.label }))} bind:value={overlap} />
    <Field label={targetKind === 'session_report' ? 'Заголовок карточки' : 'Заголовок нового сеанса'} hint={targetKind === 'session_report' ? 'Карточка в ленте покажет его как «Рутина · …»; подставятся название и дата запуска' : 'В шаблоне подставятся название и дата запуска'}>
      {#snippet children({ id })}<input {id} bind:value={titleTemplate} />{/snippet}
    </Field>

    <div class="actions">
      <Button variant="primary" {...(saving ? { disabled: true as const, reason: 'Сохраняю…' } : { disabled: false as const })} onclick={() => void save()}>Сохранить</Button>
      <Button onclick={cancel}>Отмена</Button>
    </div>
  </div>
</section>

<style>
  .editor { display: grid; gap: var(--s4); }
  .back { min-height: var(--target); display: inline-flex; align-items: center; color: var(--accent-link); }
  h2 { margin: var(--s0); font-size: var(--fs-title); font-weight: var(--weight-semibold); }
  h3 { margin: var(--s4) var(--s0) var(--s0); font-size: var(--fs-body); }
  .error { margin: var(--s0); color: var(--danger); }
  .note { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); }
  .warning { margin: var(--s0); color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .fields { display: grid; gap: var(--s5); }
  .go-schedule { overflow-wrap: anywhere; display: grid; gap: var(--s2); min-width: 0; }
  .go-schedule :global(button) { overflow-wrap: anywhere; }
  .go-incompatible { justify-items: start; }
  .go-incompatible > * { max-width: 100%; }
  .go-incompatible :global(button) { max-width: 100%; white-space: normal; }
  .pair { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--gauge-width)), 1fr)); gap: var(--s4); }
  .mono { font-family: var(--font-mono); font-size: var(--fs-meta); }
  .preview { display: grid; gap: var(--s2); padding: var(--s5); border-radius: var(--radius-card); background: var(--surface); }
  .preview-head { display: flex; align-items: center; justify-content: space-between; gap: var(--s4); color: var(--secondary); font-size: var(--fs-sm); }
  .preview ul { display: flex; flex-wrap: wrap; gap: var(--s2) var(--s5); margin: var(--s0); padding: var(--s0); list-style: none; }
  .preview li { color: var(--text); font-size: var(--fs-sm); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s3); }
</style>
