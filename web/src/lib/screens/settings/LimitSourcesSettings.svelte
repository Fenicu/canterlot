<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { getLimitSources, previewLimitSource, putLimitSource } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError, NetworkError } from '#lib/api/http.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import { connectionStale } from '#lib/sync/stale.svelte.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import { intents } from '#lib/ops/intent.js';
  import Button from '#lib/ui/Button.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import {
    actionEffectText,
    actionKey,
    actionLabel,
    consumerForRule,
    consumerIsEditable,
    consumerKey,
    consumerOriginLabel,
    consumerRule,
    groupLabel,
    harnessName,
    impactEffectLabel,
    impactSummary,
    impactTargetChange,
    invalidBindingText,
    isSameManualTarget,
    keyId,
    keyStateBrief,
    WAKE_TRUTH_NOTE,
    previewExpiredNotice,
    revisionLabel,
    ruleAvailabilityNotice,
    ruleForKey,
    ruleKey,
    ruleKeyView,
    sourceActionChoices,
    sourceBuckets,
    sourceLimitSummary,
    sourceReadingsLabel,
    staleConflictNotice,
    targetLabel,
    uniqueResolutionSummaries,
    type LimitSourceAction,
    type LimitSourceConsumerView,
    type LimitSourceKeyView,
    type LimitSourceRuleView,
    type LimitSourcesPreviewView,
    type LimitSourcesView,
    type SourceActionChoice
  } from './limitSources.js';

  type Editor = {
    token: number;
    key: LimitSourceKeyView;
    machineName: string;
    rule: LimitSourceRuleView | null;
    consumer: LimitSourceConsumerView | null;
  };

  let view = $state<LimitSourcesView | null>(null);
  let loadError = $state('');
  let success = $state('');
  let editor = $state<Editor | null>(null);
  let editorToken = $state(0);
  let requestSeq = $state(0);
  let choosing = $state(true);
  let selectedId = $state<string | null>(null);
  let selectedAction = $state<LimitSourceAction | null>(null);
  let preview = $state<LimitSourcesPreviewView | null>(null);
  let previewFor = $state<string | null>(null);
  let previewBase = $state<string | null>(null);
  let previewState = $state<'idle' | 'loading' | 'ready' | 'error'>('idle');
  let previewError = $state('');
  let warning = $state('');
  let saveError = $state('');
  let saving = $state(false);
  let needsNewPreview = $state(false);
  let runtime = $state<Runtime | null>(null);
  let loadBusy = false;
  let pendingLoad: { conflict?: 'preview' | 'save' } | null = null;
  let loadVersion = 0;

  const now = $derived.by(() => {
    void ticker.second;
    return connectionStale.now();
  });
  const buckets = $derived(view ? sourceBuckets(view) : null);
  const editorChoices = $derived(
    editor && view ? sourceActionChoices(view, editor.consumer, editor.rule) : []
  );
  const selectedChoice = $derived(
    editorChoices.find((choice) => choice.id === selectedId) ?? null
  );
  const currentRule = $derived(
    editor && view ? ruleForKey(view, editor.key) : null
  );
  const canSave = $derived(Boolean(
    editor
    && view
    && preview
    && previewState === 'ready'
    && previewFor === `${editorToken}:${requestSeq}`
    && preview.changed
    && !saving
    && !isSameManualTarget(currentRule, preview.action)
  ));

  function cloneAction(action: LimitSourceAction): LimitSourceAction {
    return JSON.parse(JSON.stringify(action)) as LimitSourceAction;
  }

  function viewKeySignature(current: LimitSourcesView, key: LimitSourceKeyView): string {
    const id = keyId(key);
    const consumer = current.consumers.find((item) => consumerKey(item) === id) ?? null;
    return JSON.stringify({
      revision: current.revision,
      machines: current.machines,
      sources: current.sources,
      rule: ruleForKey(current, key),
      consumer
    });
  }

  async function resetSheetScrollTop(): Promise<void> {
    await tick();
    const body = document.querySelector<HTMLElement>('dialog[open] .body');
    if (body) body.scrollTop = 0;
  }

  function invalidatePreview(message: string): void {
    requestSeq++;
    if (editor && selectedAction) choosing = false;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    needsNewPreview = Boolean(selectedId);
    warning = message;
    void resetSheetScrollTop();
  }

  function acceptView(next: LimitSourcesView, opts: { conflict?: 'preview' | 'save' } = {}): void {
    view = next;
    if (!editor) return;
    const id = keyId(editor.key);
    const nextRule = ruleForKey(next, editor.key);
    const nextConsumer = next.consumers.find((item) => consumerKey(item) === id)
      ?? (nextRule ? consumerForRule(next, nextRule) : null);
    editor = {
      ...editor,
      rule: nextRule,
      consumer: nextConsumer,
      machineName: nextConsumer?.machine_name
        ?? nextRule?.machine_name
        ?? next.machines.find((machine) => machine.id === editor!.key.machine_id)?.name
        ?? editor.machineName
    };
    const choices = sourceActionChoices(next, nextConsumer, nextRule);
    const choice = choices.find((item) => item.id === selectedId);
    if (!choice || choice.disabled) {
      selectedId = null;
      selectedAction = null;
    }
    if (opts.conflict) {
      requestSeq++;
      if (selectedAction) choosing = false;
      preview = null;
      previewFor = null;
      previewBase = null;
      previewState = 'idle';
      previewError = '';
      needsNewPreview = Boolean(selectedId);
      warning = staleConflictNotice(opts.conflict);
      void resetSheetScrollTop();
      return;
    }
    if (preview && previewBase && previewBase !== viewKeySignature(next, editor.key)) {
      invalidatePreview(previewExpiredNotice());
    }
  }

  async function loadView(opts: { conflict?: 'preview' | 'save' } = {}): Promise<void> {
    if (loadBusy) {
      pendingLoad = { conflict: pendingLoad?.conflict ?? opts.conflict };
      return;
    }
    loadBusy = true;
    let currentOpts = opts;
    try {
      for (;;) {
        const seq = ++loadVersion;
        try {
          const next = (await getLimitSources()).data;
          if (seq === loadVersion) {
            loadError = '';
            acceptView(next, currentOpts);
          }
        } catch {
          if (seq === loadVersion && !view) {
            loadError = 'Не удалось загрузить источники лимитов. Повторите при восстановлении связи';
          }
        }
        if (pendingLoad) {
          currentOpts = pendingLoad;
          pendingLoad = null;
        } else break;
      }
    } finally {
      loadBusy = false;
    }
  }

  const onReport = () => { void loadView(); };
  let previousReport: (() => void) | null = null;
  let offProviders: (() => void) | undefined;
  let boundRuntime: Runtime | null = null;
  onMount(() => {
    void loadView();
    const stopTicker = ticker.retain();
    void browserRuntime().then((value) => {
      runtime = value;
      boundRuntime = value;
      offProviders = value.list.onLimitsProvidersChanged(onReport);
      previousReport = value.machines.onReportUpdated;
      value.machines.onReportUpdated = onReport;
    }).catch(() => undefined);
    return () => {
      stopTicker();
      offProviders?.();
      if (boundRuntime && boundRuntime.machines.onReportUpdated === onReport) {
        boundRuntime.machines.onReportUpdated = previousReport;
      }
    };
  });

  function openRule(rule: LimitSourceRuleView): void {
    if (!view) return;
    openEditor(consumerForRule(view, rule), rule);
  }

  function closeEditor(): void {
    editorToken++;
    requestSeq++;
    editor = null;
    choosing = true;
    selectedId = null;
    selectedAction = null;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    warning = '';
    saveError = '';
    saving = false;
    needsNewPreview = false;
  }

  function openEditor(consumer: LimitSourceConsumerView | null, rule?: LimitSourceRuleView | null): void {
    if (!view) return;
    const keySource = consumer ?? rule;
    if (!keySource) return;
    editorToken++;
    requestSeq++;
    const key = ruleKeyView(keySource);
    const id = keyId(key);
    const savedRule = ruleForKey(view, key) ?? (rule && ruleKey(rule) === id ? rule : null);
    const foundConsumer = consumer ?? view.consumers.find((item) => consumerKey(item) === id) ?? null;
    const machineName = foundConsumer?.machine_name
      ?? savedRule?.machine_name
      ?? view.machines.find((machine) => machine.id === key.machine_id)?.name
      ?? 'Машина вне каталога';
    editor = { token: editorToken, key, machineName, rule: savedRule, consumer: foundConsumer };
    choosing = true;
    selectedId = null;
    selectedAction = null;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    warning = '';
    saveError = '';
    success = '';
    needsNewPreview = false;
    saving = false;
    void resetSheetScrollTop();
  }

  function backToChoices(): void {
    if (!editor || saving) return;
    requestSeq++;
    choosing = true;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    saveError = '';
    needsNewPreview = false;
    void resetSheetScrollTop().then(() => {
      const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
      if (!dialog) return;
      const radios = [...dialog.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
      const selected = radios.find((radio) => radio.value === selectedId) ?? radios[0];
      selected?.focus();
    });
  }

  function selectChoice(choice: SourceActionChoice): void {
    if (!editor || saving || choice.disabled) return;
    if (selectedId === choice.id && (previewState === 'loading' || previewState === 'ready')) return;
    requestSeq++;
    choosing = false;
    selectedId = choice.id;
    selectedAction = cloneAction(choice.action);
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    warning = '';
    saveError = '';
    success = '';
    needsNewPreview = false;
    void resetSheetScrollTop();
    void runPreview();
  }

  async function refreshAfterConflict(kind: 'preview' | 'save'): Promise<void> {
    requestSeq++;
    if (selectedAction) choosing = false;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'idle';
    previewError = '';
    saveError = '';
    needsNewPreview = Boolean(selectedId);
    warning = staleConflictNotice(kind);
    void resetSheetScrollTop();
    await loadView({ conflict: kind });
    void resetSheetScrollTop();
  }

  async function runPreview(): Promise<void> {
    if (!editor || !view || !selectedAction) return;
    const action = cloneAction(selectedAction);
    const savedRule = ruleForKey(view, editor.key);
    if (isSameManualTarget(savedRule, action)) {
      warning = 'Этот вариант уже выбран вручную: изменений нет.';
      return;
    }
    const token = editorToken;
    const seq = ++requestSeq;
    const key = ruleKeyView(editor.key);
    const revision = view.revision;
    const base = viewKeySignature(view, key);
    choosing = false;
    preview = null;
    previewFor = null;
    previewBase = null;
    previewState = 'loading';
    previewError = '';
    warning = '';
    saveError = '';
    success = '';
    try {
      const answer = await previewLimitSource({ revision, key, action });
      if (token !== editorToken || seq !== requestSeq) return;
      if (!editor || !view || view.revision !== revision || viewKeySignature(view, key) !== base) {
        invalidatePreview(previewExpiredNotice());
        return;
      }
      preview = answer.data;
      previewFor = `${token}:${seq}`;
      previewBase = base;
      previewState = 'ready';
      needsNewPreview = false;
    } catch (err) {
      if (token !== editorToken || seq !== requestSeq) return;
      if (err instanceof ApiError && err.code === 'limit_sources_conflict') {
        await refreshAfterConflict('preview');
        return;
      }
      choosing = false;
      previewState = 'error';
      void resetSheetScrollTop();
      if (err instanceof ApiError && err.code === 'limit_sources_invalid') {
        const detail = err.details?.detail;
        previewError = invalidBindingText(detail, err.message);
        if (['key_unavailable', 'group_unavailable', 'foreign_machine', 'target_not_offered'].includes(String(detail ?? ''))) {
          void loadView();
        }
      } else if (err instanceof NetworkError) {
        previewError = 'Связь прервалась. Нажмите «Повторить предпросмотр» — проверка ничего не меняет.';
      } else {
        previewError = errorText(err, 'Не удалось построить предпросмотр');
      }
    }
  }

  async function save(): Promise<void> {
    if (!editor || !view || !preview || previewState !== 'ready' || saving) return;
    if (previewFor !== `${editorToken}:${requestSeq}`) return;
    if (previewBase !== viewKeySignature(view, editor.key)) {
      invalidatePreview(previewExpiredNotice());
      return;
    }
    if (!preview.changed) return;
    const savedRule = ruleForKey(view, editor.key);
    if (isSameManualTarget(savedRule, preview.action)) return;
    const token = editorToken;
    const key = ruleKeyView(editor.key);
    const action = cloneAction(preview.action);
    const body = { revision: preview.revision, preview_id: preview.preview_id, key, action };
    const scope = `limit-sources-save:${keyId(key)}:${body.revision}:${body.preview_id}:${actionKey(action)}`;
    saving = true;
    saveError = '';
    warning = '';
    success = '';
    try {
      const answer = (await intents.run(scope, (used) => putLimitSource(body, used))).data;
      if (token !== editorToken) {
        void loadView();
        return;
      }
      view = answer;
      closeEditor();
      success = 'Привязка сохранена. Новые правила действуют для следующих проверок и ожидающих ходов.';
      void loadView();
    } catch (err) {
      if (token !== editorToken) return;
      if (err instanceof ApiError && err.code === 'limit_sources_conflict') {
        await refreshAfterConflict('save');
        return;
      }
      if (err instanceof ApiError && err.code === 'limit_sources_invalid') {
        saveError = invalidBindingText(err.details?.detail, err.message);
        requestSeq++;
        preview = null;
        previewFor = null;
        previewBase = null;
        previewState = 'idle';
        needsNewPreview = Boolean(selectedId);
        const detail = String(err.details?.detail ?? '');
        if (['key_unavailable', 'group_unavailable', 'foreign_machine', 'target_not_offered', 'no_manual_rule'].includes(detail)) {
          void loadView();
        }
      } else if (err instanceof NetworkError) {
        saveError = 'Связь прервалась. Нажмите «Сохранить привязку» ещё раз — запрос повторится с тем же ключом.';
      } else {
        saveError = errorText(err, 'Не удалось сохранить привязку');
      }
      void resetSheetScrollTop();
    } finally {
      if (token === editorToken) saving = false;
    }
  }

  function uniqueId(prefix: string, index: number): string {
    return `${prefix}:${index}`;
  }
</script>

<section data-limit-sources>
  <h2>Источники лимитов</h2>
  {#if success}<p class="status" role="status">{success}</p>{/if}
  {#if loadError}
    <p class="error" role="alert">{loadError}</p>
    <div class="retry"><Button onclick={() => void loadView()}>Повторить</Button></div>
  {/if}
  {#if !view && !loadError}
    <p class="loading">Загружаю источники лимитов…</p>
  {/if}
  {#if view && buckets}
    <p class="notice" data-limit-sources-notice>Настройка меняет только то, по какой паре учитывать проверки лимитов. Она не меняет оплату, вход, ключи, аккаунты CLI, выбранную модель, подключение и доступ к модели и не останавливает уже идущий запрос.</p>

    <section class="block" data-limit-sources-pairs>
      <h3>Источники и потребители</h3>
      <p class="note">Группы моделей показаны под той парой подписка + метка, по которой их проверки лимитов учитываются сейчас.</p>
      {#if buckets.sources.length === 0}
        <p class="note">Машины пока не предлагают ни одной пары подписка + метка.</p>
      {:else}
        <div class="cards">
          {#each buckets.sources as group (group.key)}
            {@const limits = sourceLimitSummary(group, runtime?.list.limits ?? [], now, limitThresholds)}
            <article class="card source-card" data-source={`${group.subscription}:${group.account}`} data-synthetic={group.synthetic || undefined}>
              <header class="card-head">
                <h4>{group.subscription_label} · {group.account}</h4>
                <span class="badge" data-readings={group.readings}>{sourceReadingsLabel(group.readings)}</span>
              </header>
              {#if group.synthetic}
                <p class="warning">Пара указана в привязке, но машины-источники показаний не найдены.</p>
              {:else}
                <p class="line">Сообщают машины: {group.machines.length > 0 ? group.machines.map((machine) => machine.name).join(', ') : 'нет данных'}</p>
              {/if}
              {#if limits}
                {#if limits.windows.length > 0}
                  <ul class="windows" aria-label="Текущие окна: {group.subscription_label} · {group.account}">
                    {#each limits.windows as window (window.key)}
                      <li data-window={window.key} data-tone={window.tone} data-stale={window.stale || undefined}>
                        <span>{window.label}: {window.value}</span>
                        {#if window.reset}<span class="reset">{window.reset}</span>{/if}
                      </li>
                    {/each}
                  </ul>
                {:else}
                  <p class="line">В уже загруженных лимитах окон по этой паре пока нет.</p>
                {/if}
                {#if limits.reserve}<p class="reserve">{limits.reserve}</p>{/if}
              {/if}
              {#if group.consumers.length === 0}
                <p class="note">Потребителей у этой пары пока нет.</p>
              {:else}
                <div class="consumer-list">
                  {#each group.consumers as item (consumerKey(item))}
                    {@const savedRule = consumerRule(view, item)}
                    {@const summaries = uniqueResolutionSummaries(item.models)}
                    <div class="consumer" data-consumer={consumerKey(item)} data-machine={item.machine_id} data-harness={item.harness}>
                      <div class="consumer-head">
                        <p class="consumer-title"><strong>{item.machine_name}</strong> · {harnessName(item.harness)} · {groupLabel(item.group)}</p>
                        <span class="badge" data-origin={savedRule ? 'manual' : 'auto'}>{consumerOriginLabel(item, savedRule)}</span>
                      </div>
                      <p class="line">Отправитель: {harnessName(item.physical.provider)} · {item.physical.account}{savedRule ? ` · ручное правило, ${revisionLabel(savedRule.revision)}` : ''}</p>
                      {#each summaries.filter((summary) => summary.tone === 'warn' || summary.tone === 'danger') as summary, index (uniqueId('warn-res', index))}
                        <p class="resolution" data-tone={summary.tone}>
                          <span class="badge" data-tone={summary.tone}>{summary.badge}</span>
                          <span>{summary.summary}</span>
                        </p>
                      {/each}
                      <details class="models">
                        <summary>Модели ({item.models.length})</summary>
                        <ul>
                          {#each item.models as model (model.model)}
                            <li>
                              <code>{model.model}</code>
                              <span class="model-summary">{model.resolution.summary}</span>
                            </li>
                          {/each}
                        </ul>
                      </details>
                      {#if consumerIsEditable(view, item)}
                        <div class="card-actions">
                          <Button
                            label={`Настроить ${item.machine_name}, ${harnessName(item.harness)}, ${groupLabel(item.group)}`}
                            onclick={() => openEditor(item, savedRule)}
                          >Настроить</Button>
                        </div>
                      {:else}
                        <p class="note">Сервер не предлагает вариантов привязки для этой группы.</p>
                      {/if}
                    </div>
                  {/each}
                </div>
              {/if}
            </article>
          {/each}
        </div>
      {/if}
    </section>

    <section class="block" data-limit-sources-outside>
      <h3>Вне подписки</h3>
      <p class="note">Проверки лимитов этих групп не привязаны к подписке; модели, оплата и подключение не меняются.</p>
      {#if buckets.outside.length === 0}
        <p class="note">Моделей вне подписки сейчас нет.</p>
      {:else}
        <div class="cards">
          {#each buckets.outside as item (consumerKey(item))}
            {@const savedRule = consumerRule(view, item)}
            {@const summaries = uniqueResolutionSummaries(item.models)}
            <article class="card" data-consumer={consumerKey(item)} data-machine={item.machine_id} data-harness={item.harness}>
              <header class="card-head">
                <h4>{item.machine_name} · {harnessName(item.harness)} · {groupLabel(item.group)}</h4>
                <span class="badge" data-origin={savedRule ? 'manual' : 'auto'}>{consumerOriginLabel(item, savedRule)}</span>
              </header>
              <p class="line">Отправитель: {harnessName(item.physical.provider)} · {item.physical.account}{savedRule ? ` · ручное правило, ${revisionLabel(savedRule.revision)}` : ''}</p>
              {#each summaries as summary, index (uniqueId('outside-res', index))}
                <p class="resolution" data-tone={summary.tone}>
                  <span class="badge" data-tone={summary.tone}>{summary.badge}</span>
                  <span>{summary.summary}</span>
                </p>
              {/each}
              <details class="models">
                <summary>Модели ({item.models.length})</summary>
                <ul>
                  {#each item.models as model (model.model)}
                    <li>
                      <code>{model.model}</code>
                      <span class="model-summary">{model.resolution.summary}</span>
                    </li>
                  {/each}
                </ul>
              </details>
              {#if consumerIsEditable(view, item)}
                <div class="card-actions">
                  <Button
                    label={`Настроить ${item.machine_name}, ${harnessName(item.harness)}, ${groupLabel(item.group)}`}
                    onclick={() => openEditor(item, savedRule)}
                  >Настроить</Button>
                </div>
              {:else}
                <p class="note">Сервер не предлагает вариантов привязки для этой группы.</p>
              {/if}
            </article>
          {/each}
        </div>
      {/if}
    </section>

    {#if buckets.attention.length > 0 || buckets.orphanRules.length > 0 || view.legacy.length > 0}
      <section class="block" data-limit-sources-attention>
        <h3>Требуют внимания</h3>
        {#if buckets.attention.length > 0}
          <div class="cards">
            {#each buckets.attention as item (consumerKey(item))}
              {@const savedRule = consumerRule(view, item)}
              {@const summaries = uniqueResolutionSummaries(item.models)}
              <article class="card attention" data-consumer={consumerKey(item)} data-machine={item.machine_id} data-harness={item.harness}>
                <header class="card-head">
                  <h4>{item.machine_name} · {harnessName(item.harness)} · {groupLabel(item.group)}</h4>
                  <span class="badge" data-tone="danger">требует внимания</span>
                </header>
                <p class="line">Отправитель: {harnessName(item.physical.provider)} · {item.physical.account}{savedRule ? ` · ручное правило, ${revisionLabel(savedRule.revision)}` : ''}</p>
                {#each summaries as summary, index (uniqueId('attention-res', index))}
                  <p class="resolution" data-tone={summary.tone}>
                    <span class="badge" data-tone={summary.tone}>{summary.badge}</span>
                    <span>{summary.summary}</span>
                  </p>
                {/each}
                {#if savedRule}<p class="note">{ruleAvailabilityNotice(savedRule)}</p>{/if}
                <details class="models">
                  <summary>Модели ({item.models.length})</summary>
                  <ul>
                    {#each item.models as model (model.model)}
                      <li>
                        <code>{model.model}</code>
                        <span class="model-summary">{model.resolution.summary}</span>
                      </li>
                    {/each}
                  </ul>
                </details>
                {#if consumerIsEditable(view, item)}
                  <div class="card-actions">
                    <Button
                      label={`Исправить ${item.machine_name}, ${harnessName(item.harness)}, ${groupLabel(item.group)}`}
                      onclick={() => openEditor(item, savedRule)}
                    >Исправить или настроить</Button>
                  </div>
                {:else}
                  <p class="note">Сервер не предлагает вариантов привязки для этой группы.</p>
                {/if}
              </article>
            {/each}
          </div>
        {/if}
        {#if buckets.orphanRules.length > 0}
          <h4 class="subhead">Сохранённые правила без моделей</h4>
          <div class="cards">
            {#each buckets.orphanRules as rule (ruleKey(rule))}
              <article class="card attention" data-rule={ruleKey(rule)} data-availability={rule.availability}>
                <header class="card-head">
                  <h4>{rule.machine_name ?? 'Машина вне каталога'} · {harnessName(rule.harness)} · {groupLabel(rule.group)}</h4>
                  <span class="badge" data-tone="danger">недоступно</span>
                </header>
                <p class="line">Цель: {targetLabel(rule.target)} · {revisionLabel(rule.revision)}</p>
                <p class="note">{ruleAvailabilityNotice(rule)}</p>
                {#if rule.reset_allowed}
                  <div class="card-actions">
                    <Button
                      label={`Открыть правило ${rule.machine_name ?? 'вне каталога'}, ${harnessName(rule.harness)}, ${groupLabel(rule.group)}`}
                      onclick={() => openRule(rule)}
                    >Исправить или сбросить</Button>
                  </div>
                {/if}
              </article>
            {/each}
          </div>
        {/if}
        {#if view.legacy.length > 0}
          <h4 class="subhead" data-limit-sources-legacy>Неопределённые модели</h4>
          <p class="note">Связь с подпиской не определена; автоматическое освобождение от проверок на такие модели не распространяется.</p>
          <div class="legacy-list">
            {#each view.legacy as item, index (uniqueId('legacy', index))}
              <div class="legacy-item">
                <p class="consumer-title"><strong>{item.machine_name}</strong> · {harnessName(item.harness)} · <code>{item.model}</code></p>
                <p class="line">{item.resolution.summary}</p>
              </div>
            {/each}
          </div>
        {/if}
      </section>
    {/if}
  {/if}

  {#if editor}
    <Sheet
      open
      title="Настройка источника"
      subtitle={`${editor.machineName} · ${harnessName(editor.key.harness)} · ${groupLabel(editor.key.group)}`}
      routeKey="limit-sources-editor"
      onclose={() => closeEditor()}
    >
      {#snippet footer()}
        {#if saving}
          <Button variant="primary" full disabled reason="Сохраняю привязку…">Сохраняю…</Button>
        {:else if choosing}
          <Button variant="primary" full disabled reason="Сначала выберите вариант">Сохранить привязку</Button>
          <Button full onclick={closeEditor}>Отмена</Button>
        {:else if canSave}
          <Button variant="primary" full onclick={() => void save()}>Сохранить привязку</Button>
          <Button full onclick={backToChoices}>Изменить вариант</Button>
        {:else if selectedAction && (needsNewPreview || previewState === 'error')}
          <Button variant="primary" full onclick={() => void runPreview()}>
            {needsNewPreview ? 'Проверить выбранный вариант заново' : 'Повторить предпросмотр'}
          </Button>
          <Button full onclick={backToChoices}>Изменить вариант</Button>
        {:else if previewState === 'loading'}
          <Button variant="primary" full disabled reason="Проверяем изменения на сервере…">Сохранить привязку</Button>
          <Button full onclick={backToChoices}>Изменить вариант</Button>
        {:else if preview && !preview.changed}
          <Button variant="primary" full disabled reason="Изменений нет">Сохранить привязку</Button>
          <Button full onclick={backToChoices}>Изменить вариант</Button>
        {:else}
          <Button variant="primary" full disabled reason="Сначала постройте предпросмотр">Сохранить привязку</Button>
          <Button full onclick={backToChoices}>Изменить вариант</Button>
        {/if}
      {/snippet}

      <div class="editor" data-limit-source-editor data-step={choosing ? 'choices' : 'review'}>
        {#if choosing}
          <dl class="facts">
            <dt>Машина</dt><dd>{editor.machineName}</dd>
            <dt>Харнесс и группа</dt><dd>{harnessName(editor.key.harness)} · {groupLabel(editor.key.group)}</dd>
            <dt>Сейчас</dt><dd>{editor.rule ? `Вручную: ${targetLabel(editor.rule.target)}` : 'Авто'}</dd>
          </dl>
          {#if editor.rule?.orphaned}
            <p class="warning" role="status">{ruleAvailabilityNotice(editor.rule)}</p>
          {/if}
          {#if editor.consumer}
            <div class="current">
              {#each uniqueResolutionSummaries(editor.consumer.models) as item, index (uniqueId('current', index))}
                <p class="resolution" data-tone={item.tone}>
                  <span class="badge" data-tone={item.tone}>{item.badge}</span>
                  <span>{item.summary}</span>
                </p>
              {/each}
            </div>
          {/if}
          {#if warning}<p class="warning" role="alert">{warning}</p>{/if}
          {#if saveError}<p class="error" role="alert">{saveError}</p>{/if}

          <fieldset class="choices" disabled={saving}>
            <legend>Новый вариант</legend>
            {#if editorChoices.length === 0}
              <p class="note">Сервер не разрешает менять эту группу: нативный источник уже определяет свою подписку и не отвязывается.</p>
            {:else}
              {#each editorChoices as choice (choice.id)}
                <label class="choice" data-choice={choice.id} data-disabled={choice.disabled || undefined}>
                  <input
                    type="radio"
                    name="limit-source-choice"
                    value={choice.id}
                    checked={selectedId === choice.id}
                    disabled={choice.disabled || saving}
                    onchange={() => selectChoice(choice)}
                  />
                  <span class="choice-text">
                    <span class="choice-label">{choice.label}</span>
                    <span class="choice-note">{choice.disabled ? choice.disabledReason : choice.description}</span>
                  </span>
                </label>
              {/each}
            {/if}
          </fieldset>
        {:else}
          <div class="review" data-limit-source-review>
            {#if previewState !== 'ready' || !preview}
              <p class="review-choice"><span class="review-label">Выбранный вариант</span> <strong>{selectedChoice?.label ?? (selectedAction ? actionLabel(selectedAction) : '')}</strong></p>
            {/if}
            {#if warning}<p class="warning" role="alert">{warning}</p>{/if}
            {#if saveError}<p class="error" role="alert">{saveError}</p>{/if}
            {#if previewState === 'loading'}
              <p class="loading" role="status">Проверяем изменения на сервере…</p>
            {:else if previewState === 'error'}
              <p class="error" role="alert">{previewError}</p>
            {:else if preview}
              {@const summary = impactSummary(preview.impacts)}
              <div class="preview" data-limit-source-preview data-preview-id={preview.preview_id}>
                <div class="change" data-limit-source-change>
                  <p class="change-row"><span class="change-label">Сейчас</span><span class="change-value">{keyStateBrief(preview.current)}</span></p>
                  <p class="change-row prospective"><span class="change-label">Станет</span><span class="change-value">{keyStateBrief(preview.proposed, true)}</span></p>
                </div>
                <p class="reason" data-limit-source-action-text>{actionEffectText(preview.action, preview)}</p>
                <div class="review-impact" data-limit-source-impact-summary>
                  {#each summary.lines as line (line)}<p class="line">{line}</p>{/each}
                  {#each summary.warnings as line (line)}<p class="warning">{line}</p>{/each}
                </div>
                {#if !preview.changed}<p class="note">Изменений нет: этот вариант уже совпадает с текущим состоянием.</p>{/if}
                <details class="impact-details" data-limit-source-impacts>
                  <summary>Подробности ожидающих ходов ({preview.impacts.length})</summary>
                  {#if preview.impacts.length === 0}
                    <p class="note">Ожидающие ходы этой группы не затрагиваются.</p>
                  {:else}
                    {#each preview.impacts as impact (impact.conversation_id)}
                      <article class="impact" data-effect={impact.effect}>
                        <p class="impact-title">
                          <strong>{impact.title}</strong>
                          <span class="badge">{impactEffectLabel(impact.effect)}</span>
                        </p>
                        <p class="line">{impactTargetChange(impact)}</p>
                        {#if impact.current.waiting.length > 0}
                          <p class="line">Сейчас ждёт: {impact.current.waiting.join('; ')}</p>
                        {/if}
                        {#if impact.proposed.waiting.length > 0}
                          <p class="line">После изменения: {impact.proposed.waiting.join('; ')}</p>
                        {/if}
                        <p class="line">В очереди ждёт сообщений: {impact.queued_inputs}</p>
                        {#if impact.current.other_waiting || impact.proposed.other_waiting}
                          <p class="note">Другие паузы и удержания очереди сохранятся.</p>
                        {/if}
                        {#if impact.reserve_revoked}
                          <p class="warning">Разрешение тратить резерв будет отозвано; подтверждение резерва потребуется заново.</p>
                        {/if}
                        <p class="impact-reason">{impact.reason}</p>
                        {#if impact.wakes_cancelled > 0}
                          <p class="note">{WAKE_TRUTH_NOTE}</p>
                        {/if}
                      </article>
                    {/each}
                  {/if}
                </details>
                <details class="impact-details review-models">
                  <summary>Модели до и после ({preview.current.models.length} → {preview.proposed.models.length})</summary>
                  <div class="before-after">
                    <section>
                      <h4>Сейчас</h4>
                      <ul>
                        {#each preview.current.models as model (model.model)}
                          <li><code>{model.model}</code><span class="model-summary">{model.resolution.summary}</span></li>
                        {/each}
                      </ul>
                    </section>
                    <section>
                      <h4>Станет</h4>
                      <ul>
                        {#each preview.proposed.models as model (model.model)}
                          <li><code>{model.model}</code><span class="model-summary">{model.resolution.summary}</span></li>
                        {/each}
                      </ul>
                    </section>
                  </div>
                </details>
              </div>
            {:else}
              <p class="note">Нажмите «Проверить выбранный вариант заново», чтобы получить свежий предпросмотр.</p>
            {/if}
          </div>
        {/if}
      </div>
    </Sheet>
  {/if}
</section>

<style>
  section[data-limit-sources] { margin-bottom: var(--s10); }
  h2 { margin-block: var(--s0) var(--s4); font-size: var(--fs-title); font-weight: var(--weight-semibold); }
  h3 { margin: var(--s10) var(--s0) var(--s4); font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  h4 { margin: var(--s0); font-size: var(--fs-body); font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .notice { margin-bottom: var(--s8); padding: var(--s6) var(--s8); border-radius: var(--radius-card); background: var(--raised); color: var(--secondary); font-size: var(--fs-sm); }
  .note { color: var(--muted); font-size: var(--fs-sm); }
  .line { color: var(--secondary); font-size: var(--fs-sm); }
  .loading { color: var(--muted); }
  .error { color: var(--danger); }
  .warning { color: var(--warning); }
  .status { padding: var(--s5) var(--s8); border-radius: var(--radius-card); background: var(--surface); color: var(--success); font-weight: var(--weight-medium); }
  .retry { margin-block: var(--s4); }
  .block { min-width: 0; }
  .subhead { margin: var(--s8) var(--s0) var(--s4); font-size: var(--fs-meta); font-weight: var(--weight-semibold); color: var(--secondary); }
  .cards { display: grid; gap: var(--s4); }
  .card { display: flex; flex-direction: column; gap: var(--s4); min-width: 0; padding: var(--s6) var(--s7); border-radius: var(--radius-card); background: var(--surface); }
  .card.attention { background: var(--warning-soft); }
  .card-head { display: flex; flex-wrap: wrap; align-items: baseline; justify-content: space-between; gap: var(--s2) var(--s4); }
  .badge { flex: none; display: inline-flex; align-items: center; padding: var(--s1) var(--s4); border-radius: var(--radius-pill); background: var(--raised); color: var(--secondary); font-size: var(--fs-xs); font-weight: var(--weight-medium); white-space: nowrap; }
  .badge[data-tone='warn'] { color: var(--warning); }
  .badge[data-tone='danger'] { color: var(--danger); }
  .badge[data-readings='observed'] { color: var(--success); }
  .badge[data-readings='missing'] { color: var(--warning); }
  .windows { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding: var(--s0); list-style: none; color: var(--secondary); font-size: var(--fs-sm); }
  .windows li { display: flex; flex-wrap: wrap; gap: var(--s2) var(--s4); align-items: baseline; }
  .windows li[data-tone='warning'] { color: var(--warning); }
  .windows li[data-tone='danger'] { color: var(--danger); }
  .windows li[data-stale] { color: var(--muted); }
  .reset { color: var(--muted); }
  .reserve { color: var(--warning); font-size: var(--fs-sm); font-weight: var(--weight-medium); }
  .consumer-list { display: flex; flex-direction: column; gap: var(--s4); padding-top: var(--s4); border-top: var(--hairline) solid var(--line); }
  .consumer { display: flex; flex-direction: column; gap: var(--s3); min-width: 0; }
  .consumer + .consumer { padding-top: var(--s4); border-top: var(--hairline) solid var(--line); }
  .consumer-head { display: flex; flex-wrap: wrap; align-items: baseline; justify-content: space-between; gap: var(--s2) var(--s4); }
  .consumer-title { color: var(--text); font-size: var(--fs-meta); font-weight: var(--weight-medium); }
  .current { display: flex; flex-direction: column; gap: var(--s3); }
  .resolution { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s2) var(--s4); color: var(--secondary); font-size: var(--fs-meta); }
  .resolution[data-tone='danger'] { color: var(--danger); }
  .models { min-width: 0; }
  .models summary, .impact-details summary { min-height: var(--target); display: flex; align-items: center; cursor: pointer; color: var(--secondary); font-size: var(--fs-meta); }
  .models ul, .impact-details ul { display: flex; flex-direction: column; gap: var(--s4); margin: var(--s0); padding: var(--s0) var(--s0) var(--s4); list-style: none; }
  .models li, .impact-details li { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .models code, code { font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .model-summary { color: var(--muted); font-size: var(--fs-sm); }
  .card-actions { display: flex; flex-wrap: wrap; gap: var(--s4); }
  .legacy-list { display: flex; flex-direction: column; gap: var(--s4); }
  .legacy-item { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s6) var(--s7); border-radius: var(--radius-card); background: var(--surface); }
  .editor { display: flex; flex-direction: column; gap: var(--s6); }
  .facts { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: var(--s3) var(--s6); margin: var(--s0); padding: var(--s5) var(--s6); border-radius: var(--radius-card); background: var(--raised); }
  .facts dt { color: var(--muted); font-size: var(--fs-sm); }
  .facts dd { margin: var(--s0); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .choices { display: flex; flex-direction: column; gap: var(--s3); min-width: 0; margin: var(--s0); padding: var(--s0); border: 0; }
  .choices legend { margin-bottom: var(--s2); padding: var(--s0); font-size: var(--fs-meta); font-weight: var(--weight-semibold); }
  .choice { display: flex; align-items: flex-start; gap: var(--s4); min-height: var(--target); padding: var(--s5) var(--s6); border-radius: var(--radius-card); background: var(--raised); cursor: pointer; }
  .choice[data-disabled] { cursor: default; opacity: var(--opacity-dim); }
  .choice input { flex: none; inline-size: var(--s6); block-size: var(--s6); margin: var(--s2) var(--s0) var(--s0); accent-color: var(--accent); }
  .choice-text { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .choice-label { font-size: var(--fs-meta); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .choice-note { color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .review { display: flex; flex-direction: column; gap: var(--s3); min-width: 0; }
  .review-choice { color: var(--text); font-size: var(--fs-sm); }
  .review-label { color: var(--muted); font-size: var(--fs-sm); }
  .preview { display: flex; flex-direction: column; gap: var(--s3); min-width: 0; }
  .change { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s4) var(--s5); border-radius: var(--radius-card); background: var(--raised); }
  .change-row { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: var(--s3); align-items: baseline; }
  .change-label { color: var(--muted); font-size: var(--fs-sm); }
  .change-value { font-size: var(--fs-meta); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .prospective .change-label { color: var(--accent-link); }
  .reason { padding: var(--s4) var(--s5); border-radius: var(--radius-card); background: var(--surface); font-size: var(--fs-sm); }
  .review-impact { display: flex; flex-direction: column; gap: var(--s1); }
  .review-impact .warning { font-size: var(--fs-sm); }
  .impact-details { min-width: 0; padding: var(--s0) var(--s5); border-radius: var(--radius-card); background: var(--surface); }
  .impact-details summary { color: var(--text); }
  .impact-details > p, .impact { margin: var(--s0) var(--s0) var(--s4); }
  .impact { display: flex; flex-direction: column; gap: var(--s3); padding: var(--s5) var(--s6); border-radius: var(--radius-card); background: var(--raised); }
  .impact-title { display: flex; flex-wrap: wrap; align-items: baseline; justify-content: space-between; gap: var(--s2) var(--s4); }
  .impact-reason { color: var(--secondary); font-size: var(--fs-sm); }
  .before-after { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--settings-button)), 1fr)); gap: var(--s4); }
  .before-after section { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .before-after h4 { font-size: var(--fs-meta); }
</style>
