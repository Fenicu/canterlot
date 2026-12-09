<script lang="ts">
  import { NO_MODELS_HINT, effortLabel, modelImagesNote } from '#lib/format/labels.js';
  import { catalogModelLabel } from '#lib/format/modelResolution.js';
  import ModelPicker from '#lib/models/ModelPicker.svelte';
  import type { MachineRecord } from '#lib/stores/machines.svelte.js';
  import Select from '#lib/ui/Select.svelte';
  import ModelResolutionNote from './ModelResolutionNote.svelte';

  // Выбор модели и усилия общий для новой сессии и ветки; обе формы кладут его в свой столбец.
  let {
    models,
    harness,
    modelId = $bindable(''),
    effort = $bindable('')
  }: {
    models: MachineRecord['harnesses'][number]['models'];
    harness: string;
    modelId?: string;
    effort?: string;
  } = $props();

  const entry = $derived(models.find((item) => item.id === modelId));
  const modelOptions = $derived([{ value: '', label: 'Выбрать' }, ...models.map((item) => ({ value: item.id, label: catalogModelLabel(item), free: item.free, benchmarks: item.benchmarks }))]);
  const effortOptions = $derived([{ value: '', label: 'Выбрать' }, ...(entry?.efforts ?? []).map((item) => ({ value: item, label: effortLabel(item) }))]);
  const imagesNote = $derived(modelImagesNote(entry?.images));
</script>

<div class="pair">
  <ModelPicker label="Модель" {harness} options={modelOptions} bind:value={modelId} />
  <Select label="Усилие" options={effortOptions} bind:value={effort} />
</div>
<ModelResolutionNote {entry} />
{#if harness && models.length === 0}<p class="hint">{NO_MODELS_HINT}</p>{/if}
{#if imagesNote}<p class="hint">{imagesNote}</p>{/if}

<style>
  .pair { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--gauge-width)), 1fr)); gap: var(--s4); }
  .hint { color: var(--muted); font-size: var(--fs-sm); margin: 0; }
</style>
