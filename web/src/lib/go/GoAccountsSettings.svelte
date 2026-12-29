<script lang="ts">
  import { onMount } from 'svelte';
  import { ApiError, NetworkError } from '#lib/api/http.js';
  import Button from '#lib/ui/Button.svelte';
  import Field from '#lib/ui/Field.svelte';
  import { fmt } from '#lib/format/ru.js';
  import { harnessTitle } from '#lib/format/labels.js';
  import { intents } from '#lib/ops/intent.js';
  import {
    confirmGoConversion,
    getGoAccounts,
    goAccountsUnavailable,
    previewGoConversion,
    putGoNativePair,
    putGoLegacyDecision,
    putGoPermissions,
    putGoSelectionSettings
  } from '#lib/go/api.js';
  import GoTrialWindows from './GoTrialWindows.svelte';
  import LegacyPolling from './LegacyPolling.svelte';
  import GoNativePair from './GoNativePair.svelte';
  import { goControlsEnabled } from '#lib/go/release.js';
  import {
    GO_CONFIRM_STALE_NOTICE,
    GO_PREVIEW_STALE_NOTICE,
    goConversionCanConfirm,
    goConversionConfirmBody,
    goConversionKind,
    goConversionPreviewBody,
    goErrorText,
    goViewSignature
  } from './conversion.js';
  import { goMachineOptions } from './inventory.js';
  import { goBlockerText, goPollSummary, goStatusText } from './text.js';
  import type {
    GoAccountView,
    GoAccountsView,
    GoConversionKind,
    GoConversionPreviewView,
    GoLegacyScopeView,
    GoMachineOption,
    GoLegacyDecision,
    GoNativePairDecision
  } from './types.js';

  let {
    enabled = goControlsEnabled(),
    machines = []
  }: { enabled?: boolean; machines?: GoMachineOption[] } = $props();

  interface ConversionState {
    account: string;
    kind: GoConversionKind;
    token: number;
    machineId: string;
    preview: GoConversionPreviewView | null;
    previewBase: string | null;
    sameSubscription: boolean;
    state: 'idle' | 'loading' | 'ready' | 'error';
    error: string;
    warning: string;
    confirmError: string;
    saving: boolean;
  }

  interface ActiveOperation {
    id: number;
    kind: 'legacy' | 'native' | 'load' | 'preview' | 'permission' | 'turn-cost' | 'confirm';
    label: string;
  }

  let view = $state<GoAccountsView | null>(null);
  let loading = $state(true);
  let unsupported = $state(false);
  let loadError = $state('');
  let unavailable = $state(false);
  let turnDraft = $state('5');
  let turnError = $state('');
  let accountErrors = $state<Record<string, string>>({});
  let success = $state('');
  let pairWarning = $state('');
  let conversion = $state<ConversionState | null>(null);
  let activeOp = $state<ActiveOperation | null>(null);

  let operationSeq = 0;
  let loadSeq = 0;
  let viewEpoch = 0;
  let conversionToken = 0;
  let conversionSeq = 0;

  const surfaceBusy = $derived(activeOp !== null);
  const busyLabel = $derived(activeOp?.label ?? '');
  const conversionAccount = $derived(
    conversion && view
      ? view.accounts.find((account) => account.account === conversion?.account) ?? null
      : null
  );
  const conversionMachineOptions = $derived(
    conversionAccount
      ? goMachineOptions(conversionAccount, machines).map((machine) => ({
          value: machine.id,
          label: machine.name
        }))
      : []
  );

  function beginOperation(kind: ActiveOperation['kind'], label: string): ActiveOperation | null {
    if (activeOp) return null;
    operationSeq += 1;
    const op: ActiveOperation = { id: operationSeq, kind, label };
    activeOp = op;
    return op;
  }

  function endOperation(op: ActiveOperation): void {
    if (activeOp?.id === op.id) activeOp = null;
  }

  function scopeLabel(scope: GoLegacyScopeView): string {
    const machine = scope.machine_name ?? machineName(scope.machine_id);
    return `${machine} · ${harnessTitle(scope.harness)}`;
  }

  function machineName(id: string, declared?: string | null): string {
    return machines.find((machine) => machine.id === id)?.name ?? declared ?? 'Машина вне каталога';
  }

  function accountMachineName(account: GoAccountView, id: string): string {
    const declared =
      account.sources.find((item) => item.machine_id === id)?.machine_name ??
      account.consumers.find((item) => item.machine_id === id)?.machine_name ??
      account.legacy_scopes.find((item) => item.machine_id === id)?.machine_name;
    return machineName(id, declared);
  }

  function clockText(value: string | null | undefined): string {
    if (!value) return '';
    const at = Date.parse(value);
    return Number.isFinite(at) ? fmt.whenTime(at, Date.now()) : '';
  }

  function acceptView(next: GoAccountsView): void {
    viewEpoch += 1;
    const signature = goViewSignature(next);
    const previousTurn = view?.turn_cost.turn_cost;
    const draftDirty = previousTurn !== undefined && turnDraft.trim() !== String(previousTurn);
    view = next;
    unavailable = false;
    unsupported = false;
    if (!draftDirty) turnDraft = String(next.turn_cost.turn_cost);
    if (
      conversion &&
      conversion.preview &&
      conversion.previewBase !== null &&
      conversion.previewBase !== signature
    ) {
      conversionSeq += 1;
      conversion = {
        ...conversion,
        preview: null,
        previewBase: null,
        state: 'idle',
        error: '',
        confirmError: '',
        saving: false,
        warning: GO_PREVIEW_STALE_NOTICE
      };
    }
  }

  async function performLoad(): Promise<void> {
    const seq = ++loadSeq;
    const epochAtStart = viewEpoch;
    loadError = '';
    try {
      const answer = await getGoAccounts();
      if (seq !== loadSeq || epochAtStart !== viewEpoch) return;
      acceptView(answer.data);
    } catch (error) {
      if (seq !== loadSeq) return;
      if (goAccountsUnavailable(error)) {
        unsupported = true;
        loadError = '';
      } else if (!view) {
        loadError = 'Не удалось загрузить подписки Go. Повторите при восстановлении связи.';
      } else {
        unavailable = true;
        loadError =
          'Не удалось обновить подписки Go. Сохранённые данные показаны, но действия недоступны до повтора.';
      }
    }
  }

  async function loadView(initial = false): Promise<void> {
    if (!enabled) return;
    const op = beginOperation(
      'load',
      initial && !view ? 'Загружаю подписки Go…' : 'Обновляю данные…'
    );
    if (!op) return;
    pairWarning = '';
    if (initial) loading = true;
    success = '';
    try {
      await performLoad();
    } finally {
      if (initial) loading = false;
      endOperation(op);
    }
  }

  onMount(() => {
    if (!enabled) return;
    void loadView(true);
  });

  async function saveLegacy(body: GoLegacyDecision): Promise<void> {
    if (unavailable) return;
    const op = beginOperation('legacy', 'Проверяю состояние старого опроса…');
    if (!op) return;
    pairWarning = '';
    success = '';
    try {
      const scope = `go-legacy:${body.machine_id}:${body.action}:${body.revision}`;
      try {
        await intents.run(scope, (key) => putGoLegacyDecision(body, key));
      } catch (error) {
        pairWarning = error instanceof ApiError && error.code === 'go_accounts_conflict'
          ? 'Условия изменились или срок проверки истёк. Проверьте машину заново.'
          : 'Нет подтверждения от хаба. Сверьте состояние перед повтором.';
      }
      await performLoad();
    } finally {
      endOperation(op);
    }
  }

  async function savePair(body: GoNativePairDecision): Promise<void> {
    if (unavailable) return;
    const op = beginOperation('native', 'Сверяю решение по профилю…');
    if (!op) return;
    pairWarning = '';
    success = '';
    try {
      const scope = `go-native-pair:${body.action}:${body.revision}`;
      try {
        await intents.run(scope, (key) => putGoNativePair(body, key));
      } catch (error) {
        if (error instanceof ApiError && error.code === 'go_accounts_conflict') {
          pairWarning = 'Пара или права изменились. Проверьте данные перед новым подтверждением.';
        } else if (error instanceof NetworkError) {
          pairWarning = 'Ответ на запрос не получен. Проверьте сохранённое решение.';
        } else {
          pairWarning = 'Не удалось изменить доступ к профилю. Проверьте сохранённое решение.';
        }
      }
      // Даже точный повтор возвращает квитанцию прошлого решения. Действующее
      // состояние показываем только по заново прочитанному обзору.
      await performLoad();
    } finally {
      endOperation(op);
    }
  }

  function setAccountError(account: string, message: string): void {
    accountErrors = { ...accountErrors, [account]: message };
  }

  async function togglePermission(
    account: GoAccountView,
    field: 'auto_enabled' | 'delegates_allowed',
    input: HTMLInputElement
  ): Promise<void> {
    const current = account.permissions;
    const currentValue = field === 'auto_enabled' ? current.auto_enabled : current.delegates_allowed;
    if (unavailable) {
      input.checked = currentValue;
      return;
    }
    const op = beginOperation('permission', 'Сохраняю права…');
    if (!op) {
      input.checked = currentValue;
      return;
    }
    const nextValue = input.checked;
    const body = {
      auto_enabled: field === 'auto_enabled' ? nextValue : current.auto_enabled,
      delegates_allowed: field === 'delegates_allowed' ? nextValue : current.delegates_allowed,
      base_revision: current.revision
    };
    const scope = `go-permissions:${account.account}:${body.base_revision}:${body.auto_enabled}:${body.delegates_allowed}`;
    setAccountError(account.account, '');
    success = '';
    try {
      const answer = await intents.run(scope, (key) => putGoPermissions(account.account, body, key));
      const saved = answer.data;
      if (view) {
        acceptView({
          ...view,
          accounts: view.accounts.map((item) =>
            item.account === account.account && item.permissions.revision <= saved.revision
              ? { ...item, permissions: saved }
              : item
          )
        });
      }
    } catch (error) {
      input.checked = currentValue;
      if (error instanceof ApiError && error.code === 'go_accounts_conflict') {
        setAccountError(
          account.account,
          'Настройки подписки уже изменились. Данные обновлены — повторите действие.'
        );
        await performLoad();
      } else if (error instanceof NetworkError) {
        setAccountError(
          account.account,
          'Связь прервалась. Повторите переключатель в ближайшее время — запрос уйдёт с тем же ключом.'
        );
      } else {
        setAccountError(account.account, goErrorText(error, 'Не удалось сохранить права подписки.'));
      }
    } finally {
      endOperation(op);
    }
  }

  async function saveTurnCost(): Promise<void> {
    const text = turnDraft.trim();
    if (!/^\d+$/.test(text)) {
      turnError = 'Введите целое число от 0 до 100';
      return;
    }
    const value = Number(text);
    if (!Number.isInteger(value) || value < 0 || value > 100) {
      turnError = 'Введите целое число от 0 до 100';
      return;
    }
    if (!view || unavailable) return;
    if (value === view.turn_cost.turn_cost) {
      turnError = 'Значение уже сохранено';
      return;
    }
    const op = beginOperation('turn-cost', 'Сохраняю запас на ход…');
    if (!op) return;
    const currentView = view;
    const baseRevision = currentView.turn_cost.revision;
    const scope = `go-turn-cost:${baseRevision}:${value}`;
    turnError = '';
    success = '';
    try {
      const answer = await intents.run(scope, (key) =>
        putGoSelectionSettings({ turn_cost: value, base_revision: baseRevision }, key)
      );
      if (view && view.turn_cost.revision === baseRevision) {
        acceptView({ ...view, turn_cost: answer.data });
        turnDraft = String(answer.data.turn_cost);
      } else {
        await performLoad();
      }
      success = 'Запас на ход сохранён.';
    } catch (error) {
      if (error instanceof ApiError && error.code === 'go_accounts_conflict') {
        turnError = 'Настройка уже изменилась. Данные обновлены — проверьте значение и сохраните снова.';
        await performLoad();
      } else if (error instanceof NetworkError) {
        turnError =
          'Связь прервалась. Нажмите «Сохранить K» ещё раз в ближайшее время — запрос уйдёт с тем же ключом.';
      } else {
        turnError = goErrorText(error, 'Не удалось сохранить запас на ход.');
      }
    } finally {
      endOperation(op);
    }
  }

  function openConversion(account: GoAccountView): void {
    const kind = goConversionKind(account);
    if (!kind || unavailable || activeOp) return;
    conversionToken += 1;
    conversionSeq += 1;
    const machineId = goMachineOptions(account, machines)[0]?.id ?? '';
    conversion = {
      account: account.account,
      kind,
      token: conversionToken,
      sameSubscription: false,
      machineId,
      preview: null,
      previewBase: null,
      state: 'idle',
      error: '',
      warning: '',
      confirmError: '',
      saving: false
    };
    success = '';
  }

  function closeConversion(): void {
    if (activeOp) return;
    conversionToken += 1;
    conversionSeq += 1;
    conversion = null;
  }

  function changeMachine(next: string): void {
    const current = conversion;
    if (!current || current.saving || activeOp) return;
    conversionSeq += 1;
    conversion = {
      ...current,
      machineId: next,
      preview: null,
      previewBase: null,
      state: 'idle',
      error: '',
      warning: '',
      confirmError: '',
      saving: false
    };
  }

  function handleMachineChange(event: Event & { currentTarget: HTMLSelectElement }): void {
    const current = conversion;
    if (!current || current.saving || activeOp) {
      event.currentTarget.value = current?.machineId ?? '';
      return;
    }
    changeMachine(event.currentTarget.value);
  }

  async function runPreview(): Promise<void> {
    const current = conversion;
    if (!current || unavailable || !view) return;
    const op = beginOperation('preview', 'Проверяю условия…');
    if (!op) return;
    try {
      const account = view.accounts.find((item) => item.account === current.account);
      if (!account) return;
      const kind = goConversionKind(account);
      if (!kind || kind !== current.kind) return;
      const machineId = current.machineId || goMachineOptions(account, machines)[0]?.id || '';
      if (!machineId) {
        conversion = {
          ...current,
          state: 'error',
          error: 'Нет объявленной машины источника для опроса подписки.'
        };
        return;
      }
      const token = current.token;
      const seq = ++conversionSeq;
      const base = goViewSignature(view);
      conversion = {
        ...current,
        machineId,
        preview: null,
        previewBase: null,
        state: 'loading',
        error: '',
        warning: '',
        confirmError: '',
        saving: false
      };
      try {
        const answer = await previewGoConversion(goConversionPreviewBody(account, machineId));
        const now = conversion;
        if (!now || now.token !== token || now.account !== current.account || conversionSeq !== seq) return;
        if (!view || goViewSignature(view) !== base) {
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'idle',
            error: '',
            warning: GO_PREVIEW_STALE_NOTICE,
            confirmError: '',
            saving: false
          };
          return;
        }
        conversion = {
          ...now,
          preview: answer.data,
          sameSubscription: false,
          previewBase: base,
          state: 'ready',
          error: '',
          warning: '',
          confirmError: '',
          saving: false
        };
      } catch (error) {
        const now = conversion;
        if (!now || now.token !== token || conversionSeq !== seq) return;
        if (error instanceof ApiError && error.code === 'go_accounts_conflict') {
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'idle',
            error: '',
            warning: GO_PREVIEW_STALE_NOTICE,
            confirmError: '',
            saving: false
          };
          await performLoad();
        } else if (error instanceof NetworkError) {
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'error',
            error: 'Связь прервалась. Нажмите «Проверить условия» ещё раз.',
            warning: '',
            confirmError: '',
            saving: false
          };
        } else {
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'error',
            error: goErrorText(error, 'Не удалось проверить условия перевода.'),
            warning: '',
            confirmError: '',
            saving: false
          };
        }
      }
    } finally {
      endOperation(op);
    }
  }

  async function confirmConversion(): Promise<void> {
    const current = conversion;
    if (
      !current ||
      !current.preview ||
      current.preview.kind !== current.kind ||
      (current.kind === 'recovery' && !current.sameSubscription) ||
      current.state !== 'ready' ||
      current.saving ||
      unavailable
    ) {
      return;
    }
    const op = beginOperation('confirm', 'Подтверждаю…');
    if (!op) return;
    const token = current.token;
    try {
      if (!view || current.previewBase !== goViewSignature(view)) {
        conversionSeq += 1;
        conversion = {
          ...current,
          preview: null,
          previewBase: null,
          state: 'idle',
          error: '',
          warning: GO_PREVIEW_STALE_NOTICE,
          confirmError: '',
          saving: false
        };
        return;
      }
      if (!goConversionCanConfirm(current.preview)) return;
      const body = goConversionConfirmBody(current.preview, current.sameSubscription);
      const kind = current.kind;
      const scope = `go-conversion-confirm:${body.kind}:${body.account}:${body.preview_id}:${body.confirmation_id}`;
      conversion = { ...current, saving: true, confirmError: '', warning: '' };
      try {
        const answer = await intents.run(scope, (key) => confirmGoConversion(body, key));
        const data = answer.data;
        if (conversion?.token !== token) return;
        const needsPreview = !!view?.legacy_polling;
        acceptView(data);
        if (needsPreview) await performLoad();
        conversionToken += 1;
        conversionSeq += 1;
        conversion = null;
        success =
          kind === 'recovery'
            ? `Подписка ${body.account} восстановлена. Завершите проверку старого опроса, дождитесь нового замера и отдельно подтвердите привязку запуска. После этого нужен ещё один замер.`
            : kind === 'conversion'
            ? `Прежний вход переведён в именованный режим: ${body.account}. Чаты и расписания не переносились автоматически.`
            : `Новая подписка подключена: ${body.account}. Проверьте права и при необходимости включите «Участвует в Авто».`;
      } catch (error) {
        const now = conversion;
        if (!now || now.token !== token) return;
        if (error instanceof ApiError && error.code === 'go_accounts_conflict') {
          conversionSeq += 1;
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'idle',
            error: '',
            warning: GO_CONFIRM_STALE_NOTICE,
            confirmError: '',
            saving: false
          };
          await performLoad();
        } else if (error instanceof NetworkError) {
          conversion = {
            ...now,
            saving: false,
            confirmError:
              'Связь прервалась. Нажмите «Подтвердить» ещё раз в ближайшее время — запрос уйдёт с тем же ключом.',
            warning: ''
          };
        } else if (error instanceof ApiError && error.code === 'go_accounts_invalid') {
          conversionSeq += 1;
          conversion = {
            ...now,
            preview: null,
            previewBase: null,
            state: 'idle',
            error: '',
            warning: 'Подтверждение не принято. Постройте предпросмотр заново.',
            confirmError: '',
            saving: false
          };
        } else {
          conversion = {
            ...now,
            saving: false,
            confirmError: goErrorText(error, 'Не удалось подтвердить перевод.'),
            warning: ''
          };
        }
      }
    } finally {
      endOperation(op);
    }
  }
</script>

{#if enabled && !unsupported && !(view && view.accounts.length === 0 && !view.legacy_polling)}
  <section class="go-settings" data-go-settings>
    <div class="head">
      <h2>Подписки OpenCode Go</h2>
      {#if surfaceBusy || loading}
        <div><Button disabled reason={busyLabel || 'Загружаю подписки Go…'}>Обновить данные</Button></div>
      {:else}
        <div><Button onclick={() => void loadView(false)}>Обновить данные</Button></div>
      {/if}
    </div>

    {#if activeOp}<p class="note" role="status" data-go-busy>{activeOp.label}</p>{/if}
    {#if success}<p class="status" role="status" data-go-success>{success}</p>{/if}
    {#if pairWarning}<p class="warning" role="alert">{pairWarning}</p>{/if}
    {#if loadError}
      <div class="load-error">
        <p class="error" role="alert">{loadError}</p>
        {#if surfaceBusy || loading}
          <div><Button disabled reason={busyLabel || 'Загружаю подписки Go…'}>Повторить</Button></div>
        {:else}
          <div><Button onclick={() => void loadView(!view)}>Повторить</Button></div>
        {/if}
      </div>
    {/if}

    {#if view}
      {#if view.legacy_polling}
        {#key view.legacy_polling}
          <LegacyPolling polling={view.legacy_polling} blocked={unavailable || surfaceBusy}
            onsave={saveLegacy} refresh={() => void loadView(false)} />
        {/key}
      {/if}
      <div class="cards">
        {#each view.accounts as account (account.account)}
          {@const pairs = view.native_start_available === true
            ? view.native_pairs?.filter((pair) => pair.usage_source === account.account) ?? []
            : []}
          {@const poll = goPollSummary(account, Date.now())}
          {@const kind = goConversionKind(account)}
          <article class="card account-card" data-go-account={account.account} data-status={account.status}>
            <div class="card-head">
              <h3>{account.account}</h3>
              <span class="badge">{account.status === 'missing' && account.evidence === 'trial' && account.windows ? 'Запуск недоступен' : goStatusText(account.status)}</span>
            </div>
            <p class="line">
              Режим: {account.lifecycle.mode === 'named' ? 'Именованная подписка' : kind === 'recovery' ? 'После отката' : 'Прежний вход'} · {pairs.length && account.evidence === 'none' ? 'Нет данных опроса' : poll.evidence}
            </p>
            <GoTrialWindows {account} now={Date.now()} />
            <p class="line" data-go-freshness={poll.freshness}>
              {poll.freshnessText}{poll.lastGood ? ` · ${poll.lastGood}` : ''}
            </p>
            {#if poll.times.length > 0}
              <p class="line muted">{poll.times.join(' · ')}</p>
            {/if}
            <p class="line">Опрашивает: {poll.poller ?? 'не назначен'}</p>
            <p class="line">
              {pairs.length ? 'Управляемый запуск' : 'Расходуют'}: {poll.consumers.length > 0 ? poll.consumers.join(', ') : 'нет объявленных харнессов'}
            </p>
            {#if poll.failure}
              <p class="line warning" data-go-poll-failure>Ошибка опроса: {poll.failure}</p>
            {/if}
            {#if account.blockers.length > 0}
              <ul class="blockers" aria-label="Препятствия подписки">
                {#each account.blockers as blocker (`${blocker.code}:${blocker.harness ?? ''}:${blocker.machine_id ?? ''}`)}
                  <li>
                    {goBlockerText(blocker.code)}{blocker.harness ? ` · ${harnessTitle(blocker.harness)}` : ''}
                  </li>
                {/each}
              </ul>
            {/if}

            {#each pairs as pair (pair)}
              <GoNativePair {pair} blocked={unavailable || surfaceBusy} onsave={savePair} />
            {/each}
            {#if pairs.length}
              <p class="note">Переключатели ниже относятся к управляемому запуску. Они не дают доступа к подготовленным профилям.</p>
            {/if}
            <div class="switches">
              <label class="switch-row">
                <span>
                  <b>Участвует в Авто</b>
                  <small>Авто владельца выбирает подписку для новых чатов. По умолчанию выключено</small>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  aria-label="Участвует в Авто"
                  checked={account.permissions.auto_enabled}
                  disabled={unavailable || surfaceBusy}
                  onchange={(event) =>
                    void togglePermission(account, 'auto_enabled', event.currentTarget)}
                />
              </label>
              <label class="switch-row">
                <span>
                  <b>Разрешён делегатам</b>
                  <small>
                    Разрешает делегатам явно выбирать подписку; Авто делегата требует оба переключателя.
                    Владелец может выбрать подписку явно, даже если делегатам она не разрешена
                  </small>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  aria-label="Разрешён делегатам"
                  checked={account.permissions.delegates_allowed}
                  disabled={unavailable || surfaceBusy}
                  onchange={(event) =>
                    void togglePermission(account, 'delegates_allowed', event.currentTarget)}
                />
              </label>
            </div>
            {#if accountErrors[account.account]}
              <p class="error" role="alert">{accountErrors[account.account]}</p>
            {/if}

            {#if kind === 'conversion'}
              {#if surfaceBusy}
                <div><Button disabled reason={busyLabel}>Перевести прежний вход…</Button></div>
              {:else if unavailable}
                <div>
                  <Button disabled reason="Данные временно недоступны — обновите список">Перевести прежний вход…</Button>
                </div>
              {:else}
                <div><Button onclick={() => openConversion(account)}>Перевести прежний вход…</Button></div>
              {/if}
            {:else if kind === 'recovery'}
              {#if surfaceBusy || unavailable}
                <div><Button disabled reason={surfaceBusy ? busyLabel : 'Обновите список'}>Восстановить подписку…</Button></div>
              {:else}
                <div><Button onclick={() => openConversion(account)}>Восстановить подписку…</Button></div>
              {/if}
            {:else if kind === 'fresh'}
              {#if surfaceBusy}
                <div><Button disabled reason={busyLabel}>Зарегистрировать новую подписку…</Button></div>
              {:else if unavailable}
                <div>
                  <Button disabled reason="Данные временно недоступны — обновите список">Зарегистрировать новую подписку…</Button>
                </div>
              {:else}
                <div><Button onclick={() => openConversion(account)}>Зарегистрировать новую подписку…</Button></div>
              {/if}
            {/if}

            {#if conversion && conversion.account === account.account && conversion.kind === kind}
              {@const title = kind === 'recovery' ? 'Восстановление подписки' : kind === 'conversion' ? 'Перевод прежнего входа' : 'Новая подписка'}
              <section class="conversion" data-go-conversion aria-label={title}>
                <div class="conversion-head">
                  <h4>
                    {title} · {account.account}
                  </h4>
                  {#if surfaceBusy}
                    <div><Button disabled reason={busyLabel}>Закрыть</Button></div>
                  {:else}
                    <div><Button onclick={closeConversion}>Закрыть</Button></div>
                  {/if}
                </div>
                <p class="note">
                  {kind === 'recovery'
                    ? 'Сверьте машину и исходный профиль. Замеры до отката подтверждают источник опроса, но по ним нельзя проверить, что подписка осталась той же.'
                    : kind === 'conversion'
                    ? 'Прежний вход Go переводится в именованный режим только после явного подтверждения. Чаты, правила и расписания не переносятся и не переназначаются автоматически.'
                    : 'Новая подписка OpenCode Go регистрируется только после явного подтверждения. Существующие чаты, правила и расписания не меняются.'}
                </p>
                <Field label="Машина опроса">
                  {#snippet children({ id, describedby, invalid })}
                    <select
                      {id}
                      aria-describedby={describedby}
                      aria-invalid={invalid}
                      disabled={surfaceBusy}
                      onchange={handleMachineChange}
                    >
                      {#each conversionMachineOptions as option (option.value)}
                        <option value={option.value} selected={option.value === conversion?.machineId}>{option.label}</option>
                      {/each}
                    </select>
                  {/snippet}
                </Field>
                {#if conversion.kind === 'conversion'}
                  <p class="line">
                    Области прежнего входа:
                    {account.legacy_scopes.length > 0
                      ? account.legacy_scopes.map(scopeLabel).join(', ')
                      : 'нет'}
                  </p>
                {/if}
                {#if conversionMachineOptions.length === 0}
                  <p class="warning">Нет объявленной машины источника для опроса подписки.</p>
                {/if}
                {#if conversion.warning}<p class="warning" role="alert">{conversion.warning}</p>{/if}
                {#if conversion.error}<p class="error" role="alert">{conversion.error}</p>{/if}
                {#if conversion.confirmError}<p class="error" role="alert">{conversion.confirmError}</p>{/if}

                {#if conversion.state === 'ready' && conversion.preview}
                  {@const preview = conversion.preview}
                  <div class="preview" data-go-preview data-preview-id={preview.preview_id}>
                    <p class="line">
                      Статус: {goStatusText(preview.status)} · Машина опроса:
                      {preview.polling_machine_name ?? machineName(preview.polling_machine_id)}
                    </p>
                    {#if preview.blockers.length > 0}
                      <ul class="blockers" aria-label="Препятствия предпросмотра">
                        {#each preview.blockers as blocker (`${blocker.code}:${blocker.harness ?? ''}:${blocker.machine_id ?? ''}`)}
                          <li>{goBlockerText(blocker.code)}</li>
                        {/each}
                      </ul>
                    {/if}
                    {#if conversion.kind === 'conversion'}
                      <p class="line">
                        Подтверждённые области: {preview.legacy_scopes.length > 0
                          ? preview.legacy_scopes.map(scopeLabel).join(', ')
                          : 'нет'}
                      </p>
                    {/if}
                    <p class="line">
                      Права: ревизия {preview.expected.permission_revision} · Запас на ход: ревизия
                      {preview.expected.turn_cost_revision}
                    </p>
                    <p class="line">
                      Поколение каталога:
                      {preview.expected.launches.length > 0
                        ? preview.expected.launches.map((launch) => `${harnessTitle(launch.harness)} ${launch.generation}`).join(', ')
                        : 'нет'}
                    </p>
                    <p class="line muted">
                      Снимок: {preview.expected.snapshot_attempt == null
                        ? 'нет'
                        : `попытка ${preview.expected.snapshot_attempt}`}{preview.expected.snapshot_hub_started_at
                        ? ` · ${clockText(preview.expected.snapshot_hub_started_at)}`
                        : ''}
                    </p>
                    {#if kind === 'recovery'}
                      <p class="note">История расхода и запреты сохранятся. Права сбросятся. Для запуска нужны отдельная привязка и новые замеры. Старый опрос не отключается автоматически.</p>
                      {#if goConversionCanConfirm(preview)}
                        <label class="switch-row">
                          <span>Я проверил, что {account.account} на этой машине использует ту же подписку, что и до отката.</span>
                          <input type="checkbox" data-go-recovery bind:checked={conversion.sameSubscription} disabled={surfaceBusy || unavailable} />
                        </label>
                      {/if}
                    {:else}
                    <div class="affected">
                      <h5>Затронутые чаты ({preview.affected.chats.length})</h5>
                      {#if preview.affected.chats.length === 0}
                        <p class="note">Чаты не затрагиваются.</p>
                      {:else}
                        <ul class="list">
                          {#each preview.affected.chats as chat (chat.conversation_id)}
                            <li>
                              {chat.title} · {chat.machine_name ?? accountMachineName(account, chat.machine_id)} ·
                              {harnessTitle(chat.harness)} · {chat.model}
                            </li>
                          {/each}
                        </ul>
                      {/if}
                      <h5>Правила источников ({preview.affected.rules.length})</h5>
                      {#if preview.affected.rules.length === 0}
                        <p class="note">Правила не затрагиваются.</p>
                      {:else}
                        <ul class="list">
                          {#each preview.affected.rules as rule (`${rule.machine_id}:${rule.harness}:${rule.group_kind}:${rule.provider_group}`)}
                            <li>
                              {accountMachineName(account, rule.machine_id)} · {harnessTitle(rule.harness)} ·
                              {rule.group_kind === 'prefix' ? `${rule.provider_group}/*` : 'Штатные модели'} →
                              {rule.target_kind === 'pair'
                                ? `Подписка Go${rule.target_account ? ` · ${rule.target_account}` : ''}`
                                : 'Вне подписки'}
                            </li>
                          {/each}
                        </ul>
                      {/if}
                      <h5>Расписания ({preview.affected.schedules.length})</h5>
                      {#if preview.affected.schedules.length === 0}
                        <p class="note">Расписания не затрагиваются.</p>
                      {:else}
                        <ul class="list">
                          {#each preview.affected.schedules as schedule (schedule.schedule_id)}
                            <li>{schedule.name} · {schedule.enabled ? 'включено' : 'выключено'}</li>
                          {/each}
                        </ul>
                      {/if}
                    </div>
                    <p class="note">
                      Подтверждение только переводит или регистрирует подписку. Оно не переносит чаты и не
                      переназначает их, не меняет правила и расписания автоматически: старые чаты остаются
                      доступны для чтения, а запуски и расписания нужно выбрать заново. Другие провайдеры не
                      затрагиваются. Ключи и профили остаются локально на машине.
                    </p>
                    {/if}
                  </div>
                {/if}

                <div class="actions">
                  {#if surfaceBusy}
                    <div><Button disabled reason={busyLabel}>Проверить условия</Button></div>
                  {:else if unavailable}
                    <div><Button disabled reason="Данные временно недоступны — обновите список">Проверить условия</Button></div>
                  {:else}
                    <div><Button onclick={() => void runPreview()}>Проверить условия</Button></div>
                  {/if}
                  {#if kind === 'recovery'}
                    {#if surfaceBusy || unavailable}
                      <div><Button disabled reason={surfaceBusy ? busyLabel : 'Обновите список'}>Подтвердить восстановление</Button></div>
                    {:else if !conversion.preview || !goConversionCanConfirm(conversion.preview)}
                      <div><Button disabled reason="Сначала проверьте условия и устраните препятствия">Подтвердить восстановление</Button></div>
                    {:else if !conversion.sameSubscription}
                      <div><Button disabled reason="Подтвердите совпадение подписки">Подтвердить восстановление</Button></div>
                    {:else}
                      <div><Button onclick={() => void confirmConversion()}>Подтвердить восстановление</Button></div>
                    {/if}
                  {:else if conversion.kind === 'conversion'}
                    {#if surfaceBusy}
                      <div><Button disabled reason={busyLabel}>Подтвердить перевод</Button></div>
                    {:else if unavailable}
                      <div><Button disabled reason="Данные временно недоступны — обновите список">Подтвердить перевод</Button></div>
                    {:else if conversion.state === 'ready' && conversion.preview && !goConversionCanConfirm(conversion.preview)}
                      <div>
                        <Button disabled reason="Устраните препятствия и постройте предпросмотр заново">Подтвердить перевод</Button>
                      </div>
                    {:else if conversion.state === 'ready' && conversion.preview}
                      <div><Button onclick={() => void confirmConversion()}>Подтвердить перевод</Button></div>
                    {:else}
                      <div>
                        <Button disabled reason={conversion.warning ? 'Постройте предпросмотр заново' : 'Сначала постройте предпросмотр'}>Подтвердить перевод</Button>
                      </div>
                    {/if}
                  {:else}
                    {#if surfaceBusy}
                      <div><Button disabled reason={busyLabel}>Подтвердить регистрацию</Button></div>
                    {:else if unavailable}
                      <div><Button disabled reason="Данные временно недоступны — обновите список">Подтвердить регистрацию</Button></div>
                    {:else if conversion.state === 'ready' && conversion.preview && !goConversionCanConfirm(conversion.preview)}
                      <div>
                        <Button disabled reason="Устраните препятствия и постройте предпросмотр заново">Подтвердить регистрацию</Button>
                      </div>
                    {:else if conversion.state === 'ready' && conversion.preview}
                      <div><Button onclick={() => void confirmConversion()}>Подтвердить регистрацию</Button></div>
                    {:else}
                      <div>
                        <Button disabled reason={conversion.warning ? 'Постройте предпросмотр заново' : 'Сначала постройте предпросмотр'}>Подтвердить регистрацию</Button>
                      </div>
                    {/if}
                  {/if}
                </div>
              </section>
            {/if}
          </article>
        {/each}
      </div>

      <p class="notice" data-go-notice>
        Extra Usage должен быть выключен в OpenCode Console: Canterlot не меняет Console и не проверяет его через
        API. Ключи остаются на машине и в хаб не передаются.
      </p>
      <details class="more" data-go-more>
        <summary>Подробнее о подписках и локальных ключах</summary>
        <p class="note">
          Один ключ — одна подписка; не заводите два имени на одну квоту. Ключи и пути профилей остаются на
          машине и не передаются в хаб. Именованная подписка OpenCode работает в отдельном каталоге: проектный конфиг
          отключён, MCP подключается только по доверенной конфигурации владельца или профиля. Это ограничение
          профиля, а не проверка содержимого проектных файлов.
        </p>
      </details>

      <div class="card k-card" data-go-turn-cost-card>
        <label class="field">
          <span>Запас на ход, K — целое от 0 до 100</span>
          <input
            data-go-turn-cost
            type="number"
            min="0"
            max="100"
            step="1"
            inputmode="numeric"
            value={turnDraft}
            disabled={unavailable || surfaceBusy}
            oninput={(event) => {
              turnDraft = event.currentTarget.value;
              turnError = '';
              success = '';
            }}
          />
        </label>
        <p class="line" data-go-confirmed-k>Сейчас подтверждено: {view.turn_cost.turn_cost}</p>
        <details class="more">
          <summary>Как считается запас на ход</summary>
          <p class="note">
            Авто вычитает из запаса подписки K процентных пунктов за каждый активный и ожидающий отражения ход и
            ещё K за следующий ход. По умолчанию K = 5: даже без нагрузки нужен запас больше 5 п.п. При K=0
            учитывается только положительный запас. Явный выбор подписки этот запас не уменьшает.
          </p>
        </details>
        {#if turnError}<p class="error" role="alert">{turnError}</p>{/if}
        {#if surfaceBusy}
          <div><Button disabled reason={busyLabel}>Сохранить K</Button></div>
        {:else if unavailable}
          <div><Button disabled reason="Данные временно недоступны — обновите список">Сохранить K</Button></div>
        {:else}
          <div><Button onclick={() => void saveTurnCost()}>Сохранить K</Button></div>
        {/if}
      </div>
    {/if}
  </section>
{/if}

<style>
  .go-settings { display: grid; gap: var(--s6); min-width: 0; min-height: 0; margin-bottom: var(--s10); }
  .head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--s4); min-width: 0; }
  .head h2 { margin: var(--s0); }
  .notice { margin: var(--s0); padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--raised); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .note { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .line { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .muted { color: var(--muted); }
  .status { margin: var(--s0); padding: var(--s5) var(--s8); border-radius: var(--radius-card); background: var(--surface); color: var(--success); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .error { margin: var(--s0); color: var(--danger); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .warning { margin: var(--s0); color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .load-error { display: grid; gap: var(--s4); justify-items: start; }
  .cards { display: grid; gap: var(--s4); min-width: 0; }
  .card { display: grid; gap: var(--s4); min-width: 0; padding: var(--s6) var(--s7); border-radius: var(--radius-card); background: var(--surface); }
  .k-card { gap: var(--s4); }
  .field { display: grid; gap: var(--s2); min-width: 0; }
  .field span { color: var(--secondary); font-size: var(--fs-meta); }
  .field input { width: 100%; max-width: var(--gauge-width); box-sizing: border-box; min-height: var(--target); padding: var(--s5) var(--s8); background: var(--raised); color: inherit; border: var(--s0); border-radius: var(--radius); font-size: var(--fs-input); }
  .card-head { display: flex; align-items: center; justify-content: space-between; gap: var(--s4); min-width: 0; }
  .card-head h3 { margin: var(--s0); min-width: 0; overflow-wrap: anywhere; }
  .badge { flex: none; display: inline-flex; align-items: center; padding: var(--s1) var(--s4); border-radius: var(--radius-pill); background: var(--raised); color: var(--secondary); font-size: var(--fs-xs); font-weight: var(--weight-medium); white-space: nowrap; }
  .blockers { display: grid; gap: var(--s2); margin: var(--s0); padding: var(--s0) var(--s0) var(--s0) var(--s6); list-style: disc; color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .switches { display: grid; gap: var(--s4); min-width: 0; }
  .switch-row { display: flex; align-items: center; justify-content: space-between; gap: var(--s4); min-height: var(--target); min-width: 0; cursor: pointer; }
  .switch-row > span { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .switch-row b { font-size: var(--fs-meta); font-weight: var(--weight-medium); }
  .switch-row small { color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .switch-row input { flex: none; width: var(--s8); height: var(--s8); margin: var(--s0); accent-color: var(--accent); }
  .conversion { display: grid; gap: var(--s4); min-width: 0; padding-top: var(--s4); border-top: var(--hairline) solid var(--line); }
  .conversion-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--s4); min-width: 0; }
  .conversion-head h4 { margin: var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  .preview { display: grid; gap: var(--s3); min-width: 0; }
  .affected { display: grid; gap: var(--s3); min-width: 0; }
  .affected h5 { margin: var(--s0); font-size: var(--fs-meta); font-weight: var(--weight-semibold); color: var(--secondary); }
  .list { display: grid; gap: var(--s2); margin: var(--s0); padding: var(--s0) var(--s0) var(--s0) var(--s6); list-style: disc; color: var(--secondary); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .actions { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s4); min-width: 0; }
  .actions :global(.reason) { margin-block: var(--s0); }
  .more { min-width: 0; }
  .more summary { display: flex; align-items: center; min-height: var(--target); color: var(--secondary); font-size: var(--fs-sm); cursor: pointer; }
  .more p { margin-top: var(--s0); }
</style>
