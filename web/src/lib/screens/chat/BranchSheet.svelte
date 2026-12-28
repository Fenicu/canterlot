<script lang="ts">
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { onMount, untrack } from 'svelte';
  import { branchPreview } from '#lib/api/client.js';
  import { loadConfig } from '#lib/api/config.js';
  import { errorText } from '#lib/api/errors.js';
  import type { components } from '#lib/api/generated/openapi.js';
  import { browserRuntime } from '#lib/app/browser.js';
  import type { Runtime } from '#lib/app/runtime.js';
  import {
    DEFAULT_PERMISSION_MODE,
    branchStartPathLabel,
    branchStartReasonLabel,
    permissionLabel,
    permissionPickerHint
  } from '#lib/format/labels.js';
  import { nativeCreate, unconfirmed } from '#lib/ops/journal.js';
  import { limitThresholds } from '#lib/stores/limitThresholds.svelte.js';
  import AttachmentTile from '#lib/timeline/AttachmentTile.svelte';
  import Button from '#lib/ui/Button.svelte';
  import Disclosure from '#lib/ui/Disclosure.svelte';
  import IconButton from '#lib/ui/IconButton.svelte';
  import Segmented from '#lib/ui/Segmented.svelte';
  import ScrollText from '#lib/ui/ScrollText.svelte';
  import Select from '#lib/ui/Select.svelte';
  import Textarea from '#lib/ui/Textarea.svelte';
  import { BUILTIN_PRESETS, sortPresets } from '../presets/presetsModel.js';
  import ModelPickers from '../sessions/ModelPickers.svelte';
  import { CreateCancelled, keptHarness, NewSessionModel, pendingCreate, soleEffort } from '../sessions/newSessionModel.js';
  import { BRANCH_LABEL, baseLine, branchPreviewLoader, excerptTitle } from './branch.js';
  import PreviewSheet from './PreviewSheet.svelte';

  type Preview = components['schemas']['BranchPreview'];

  let {
    conversationId,
    inputId,
    sourceProfile = 'clean',
    onclose
  }: {
    conversationId: string;
    inputId: string;
    /** Инструкции исходной сессии: ветка по умолчанию берёт те же. */
    sourceProfile?: string;
    onclose: () => void;
  } = $props();

  let runtime = $state<Runtime | null>(null);
  let model = $state<NewSessionModel | null>(null);
  let preview = $state<Preview | null>(null);
  let text = $state('');
  let kept = $state<string[]>([]);
  let harness = $state('');
  let modelId = $state('');
  let effort = $state('');
  let permission = $state('');
  let profile = $state('clean');
  let error = $state('');
  let creating = $state(false);
  let startPath = $state<components['schemas']['BranchStartPath']>('text');
  let startReason = $state<string | null>(null);
  // Путь относится только к показанной паре: во время пересчёта и после сбоя
  // прежнюю оценку нельзя выдавать за ответ для нового агента или модели.
  let pathState = $state<'ready' | 'pending' | 'unavailable'>('ready');
  let mounted = true;

  // Пересчёт пути при смене агента или модели. Кнопка создания при этом остаётся
  // доступной: путь выбирает хаб при создании и перепроверяет перед стартом,
  // а лист шлёт только агента, модель и сообщение.
  const reloadPath = branchPreviewLoader<Preview>({
    fetch: async (request) =>
      (await branchPreview(conversationId, inputId, request)).data as Preview,
    begin: () => {
      pathState = 'pending';
    },
    apply: (next) => {
      startPath = next.start_path;
      startReason = next.start_reason ?? null;
      pathState = 'ready';
    },
    // Сбой пересчёта не отменяет ветку: путь выберет хаб при создании.
    fail: () => {
      pathState = 'unavailable';
    }
  });

  // Машина и репозиторий заданы источником: коммит лежит только там.
  const machine = $derived(preview ? runtime?.machines.items.get(preview.machine_id) : undefined);
  const harnesses = $derived(machine?.harnesses ?? []);
  const selectedHarness = $derived(harnesses.find((item) => item.id === harness));
  const models = $derived(selectedHarness?.models ?? []);
  const efforts = $derived(models.find((item) => item.id === modelId)?.efforts ?? []);
  const permissions = $derived(selectedHarness?.permission_modes ?? []);
  const permissionOptions = $derived(permissions.map((value) => ({ value, label: permissionLabel(value) })));
  const presets = $derived(runtime && runtime.list.presets.length > 0 ? sortPresets([...runtime.list.presets]) : BUILTIN_PRESETS);
  const selectedPreset = $derived(presets.find((item) => item.id === profile));
  const presetOptions = $derived(presets.map((item) => ({ value: item.id, label: item.title })));
  const files = $derived(preview?.message.attachments.filter((file) => kept.includes(file.attachment_id)) ?? []);

  const gate = $derived.by(() => {
    if (!model || !preview) return { ok: false as const, reason: 'Готовлю ветку' };
    model.machineId = preview.machine_id;
    model.workdir = preview.workdir;
    model.harness = harness;
    model.model = modelId;
    model.effort = effort;
    model.permission = permission;
    model.profile = profile;
    model.branch = { conversation_id: preview.conversation_id, input_id: preview.input_id, text, attachment_ids: [...kept] };
    return model.canSubmit;
  });

  const pending = $derived(runtime ? pendingCreate(runtime.journal.ops.values()) : null);
  const stalled = $derived(unconfirmed(pending ?? undefined));

  async function load(): Promise<void> {
    const [value, config, response] = await Promise.all([
      browserRuntime(),
      loadConfig().catch(() => null),
      branchPreview(conversationId, inputId)
    ]);
    if (!mounted) return;
    const next = response.data as Preview;
    const fallback = { defaults: { crunch_resume_text: '' }, limit_thresholds: limitThresholds };
    runtime = value;
    model = new NewSessionModel(value.machines, (config ?? fallback) as never, value.journal);
    text = next.message.text;
    kept = [...next.message.attachment_ids];
    harness = next.harness;
    modelId = next.model;
    effort = next.effort;
    permission = next.permission_mode;
    profile = sourceProfile;
    startPath = next.start_path;
    startReason = next.start_reason ?? null;
    pathState = 'ready';
    preview = next;
    // Пара только что показана: эффект пересчёта не должен запрашивать её снова.
    reloadPath.settle({ harness, model: modelId });
  }

  onMount(() => () => {
    mounted = false;
    reloadPath.dispose();
  });

  // Каталог машины приходит позже предпросмотра: значения источника держатся, пока он их знает.
  $effect(() => {
    const list = harnesses;
    if (list.length === 0) return;
    untrack(() => {
      harness = keptHarness(list, harness);
    });
  });
  $effect(() => {
    const list = models;
    if (list.length === 0) return;
    untrack(() => {
      if (list.some((item) => item.id === modelId)) return;
      // Модель источника ушла из каталога: поле остаётся пустым, а не берёт первую попавшуюся.
      const source = preview && harness === preview.harness ? preview.model : (list[0]?.id ?? '');
      modelId = list.some((item) => item.id === source) ? source : '';
    });
  });
  $effect(() => {
    const list = efforts;
    if (list.length === 0) return;
    untrack(() => {
      if (list.includes(effort)) return;
      effort = preview && list.includes(preview.effort) ? preview.effort : soleEffort(list, '');
    });
  });
  $effect(() => {
    const modes = permissions;
    if (modes.length === 0 || modes.includes(permission)) return;
    permission = modes.includes(DEFAULT_PERMISSION_MODE) ? DEFAULT_PERMISSION_MODE : (modes[0] ?? '');
  });
  // Пресет источника могли удалить: поле показывает то, что уйдёт на самом деле.
  $effect(() => {
    const list = presets;
    if (!preview || list.some((item) => item.id === profile)) return;
    profile = 'clean';
  });
  // Смена агента или модели пересчитывает путь старта; ответ на устаревшую пару отбрасывается.
  $effect(() => {
    const request = { harness, model: modelId };
    if (!preview) return;
    untrack(() => reloadPath.request(request));
  });

  async function create(): Promise<void> {
    if (!model || !gate.ok || creating || pending) return;
    error = '';
    creating = true;
    try {
      const created = await model.submit();
      // Лист закрыли, пока создание ждало связи: владельца никуда не переносим.
      if (!mounted) return;
      onclose();
      await goto(resolve(`/c/${created.conversationId}` as '/'));
    } catch (err) {
      if (!(err instanceof CreateCancelled)) error = errorText(err, 'Не удалось создать ветку');
    } finally {
      creating = false;
    }
  }

  function cancelCreate(): void {
    if (pending?.kind === 'create_conversation') runtime?.journal.discard(pending.key);
  }
</script>

<PreviewSheet title={BRANCH_LABEL} loadingText="Готовлю ветку…" failText="Не удалось загрузить историю" ready={preview !== null} {load} {onclose}>
    {#if preview}
      <div class="source">
        <p>Из сессии «{preview.title}»</p>
        <p class="hint path">{machine?.name ?? 'Машина не найдена'} · {preview.workdir}</p>
        <p data-role="branch-base">{baseLine(preview.base)}</p>
        {#if preview.base.source !== 'no_git'}
          <p class="hint">Незакоммиченные правки исходной сессии не переносятся</p>
        {/if}
      </div>
      <div class="start-path" data-role="branch-start-path" data-state={pathState} data-path={pathState === 'ready' ? startPath : undefined}>
        {#if pathState === 'pending'}
          <p class="hint" data-role="branch-start-hint">Пересчитываю путь старта…</p>
        {:else if pathState === 'unavailable'}
          <p class="hint" data-role="branch-start-hint">Не удалось проверить путь старта: хаб решит при создании</p>
        {:else}
          <p>{branchStartPathLabel(startPath)}</p>
          {#if startPath !== 'native'}
            <p class="hint" data-role="branch-start-reason">{branchStartReasonLabel(startReason)}</p>
          {/if}
        {/if}
      </div>
      <Disclosure flat title={excerptTitle(preview)}>
        <ScrollText label="История до сообщения" text={preview.excerpt || 'До этого сообщения истории не было'} />
      </Disclosure>
      <Textarea label="Сообщение" bind:value={text} />
      {#if files.length > 0}
        <ul class="files">
          {#each files as file (file.attachment_id)}
            <li>
              <AttachmentTile {file} />
              <IconButton icon="close" label="Убрать вложение {file.name}" onclick={() => { kept = kept.filter((id) => id !== file.attachment_id); }} />
            </li>
          {/each}
        </ul>
      {/if}
      <Segmented name="branch-harness" label="Агент" options={harnesses.map((item) => ({ value: item.id, label: item.title }))} bind:value={harness} />
      <ModelPickers {models} {harness} bind:modelId bind:effort />
      {#if permissionOptions.length > 0}
        <Select label="Режим разрешений" options={permissionOptions} bind:value={permission} hint={permissionPickerHint(permission, selectedHarness?.provider ?? 'claude', selectedHarness?.sandbox_unavailable)} />
      {/if}
      <Select label="Инструкции" options={presetOptions} bind:value={profile} hint={selectedPreset?.description} />
      {#if error}<p class="error" role="alert">{error}</p>{/if}
      {#if model?.errors.machine}<p class="error">{model.errors.machine}</p>{/if}
      {#if stalled}<p class="hint" role="status">{nativeCreate(pending?.kind)
        ? 'Ждём подтверждения создания сессии Go.'
        : 'Нет связи с хабом. Сессия создастся, когда связь вернётся'}</p>{/if}
      {#if creating || pending}
        <Button variant="primary" full disabled reason="Сессия создаётся">Создаю…</Button>
        {#if stalled && pending?.kind === 'create_conversation'}<Button variant="text" full onclick={cancelCreate}>Отменить создание</Button>{/if}
      {:else if gate.ok}
        <Button variant="primary" full onclick={() => void create()}>Создать ветку</Button>
      {:else}
        <Button variant="primary" full disabled reason={gate.reason}>Создать ветку</Button>
      {/if}
    {/if}
</PreviewSheet>

<style>
  .source { display: flex; flex-direction: column; gap: var(--s1); }
  p { margin: 0; overflow-wrap: anywhere; }
  .hint { color: var(--muted); font-size: var(--fs-sm); }
  .start-path { display: flex; flex-direction: column; gap: var(--s1); color: var(--muted); font-size: var(--fs-sm); }
  .error { color: var(--danger); }
  .files { display: flex; flex-direction: column; gap: var(--s2); margin: 0; padding: 0; list-style: none; }
  li { display: flex; align-items: center; gap: var(--s2); min-width: 0; }
</style>
