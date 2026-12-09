<script lang="ts">
  import Field from '#lib/ui/Field.svelte';
  import Icon from '#lib/ui/Icon.svelte';
  import Select from '#lib/ui/Select.svelte';
  import { loadLazy } from '#lib/pwa/lazy.js';
  import { benchmarkLine, BENCHMARK_SOURCE, BENCHMARK_SOURCE_URL, type ModelOption } from './picker.js';
  import type { Component } from 'svelte';

  /** До стольки пунктов привычный системный select удобнее листа. */
  const PLAIN_SELECT_MAX = 12;

  type SheetProps = {
    label: string;
    harness: string;
    choices: ModelOption[];
    current: string;
    onchoose: (value: string) => void;
    onclose: () => void;
  };

  // Один выбор модели на все экраны: короткий список — системный select, длинный — лист с поиском.
  let {
    label,
    harness,
    options,
    value = $bindable(''),
    hint,
    error,
    id,
    name,
    disabled = false,
    onchange
  }: {
    label: string;
    /** Недавние модели запоминаются отдельно для каждого харнесса. */
    harness: string;
    options: ModelOption[];
    value?: string;
    hint?: string;
    error?: string;
    id?: string;
    name?: string;
    disabled?: boolean;
    onchange?: (value: string) => void;
  } = $props();

  let open = $state(false);
  // Поиск, группы и недавние грузятся куском при первом открытии: во входном маршруте остаётся
  // только закрытая кнопка с текущей моделью.
  let SheetComponent = $state<Component<SheetProps> | null>(null);

  const shown = $derived(
    value && !options.some((item) => item.value === value) ? [...options, { value, label: value, missing: true }] : options
  );
  // Заглушка «Выбрать» — не вариант выбора: в листе её нет и в длину списка она не входит.
  const choices = $derived(shown.filter((item) => item.value !== ''));
  const long = $derived(options.filter((item) => item.value !== '' && !item.missing).length > PLAIN_SELECT_MAX);
  const current = $derived(shown.find((item) => item.value === value));
  const title = $derived(current?.label ?? 'Выбрать');
  const benchmark = $derived(benchmarkLine(current?.benchmarks));

  // Недоступная кнопка остаётся в фокусе и читается вместе с причиной под полем.
  const inert = $derived(disabled ? { 'aria-disabled': true } : {});

  $effect(() => {
    if (open && !SheetComponent) {
      void loadLazy(() => import('./ModelPickerSheet.svelte'), (value) => {
        SheetComponent = value;
      });
    }
  });

  function show() {
    if (disabled) return;
    open = true;
  }

  function choose(next: string) {
    value = next;
    onchange?.(next);
    open = false;
  }

  // Короткий список остаётся системным select: запоминание недавних догружается отдельным куском.
  function remember(next: string) {
    void loadLazy(() => import('./picker.js').then((module) => ({ default: module })), (module) => module.rememberModel(harness, next));
  }
</script>

<div class="model-picker">
  {#if long}
    <Field {label} {hint} {error} {id}>
      {#snippet children({ id: fieldId, describedby })}
        <button type="button" class="trigger" id={fieldId} {name} {...inert} aria-haspopup="dialog" aria-label={`${label}: ${title}`} aria-describedby={describedby} onclick={show}>
          <span class="value">{title}</span><Icon name="down" />
        </button>
      {/snippet}
    </Field>
  {:else}
    <Select {label} {hint} {error} {id} {name} {disabled} options={shown} bind:value onchange={(event) => { remember(event.currentTarget.value); onchange?.(event.currentTarget.value); }} />
  {/if}
  {#if benchmark}
    <p class="bench">
      {benchmark} · <a href={BENCHMARK_SOURCE_URL} target="_blank" rel="external noopener noreferrer">{BENCHMARK_SOURCE}</a>
    </p>
  {/if}
  {#if open && SheetComponent}
    <SheetComponent {label} {harness} {choices} current={value} onchoose={choose} onclose={() => (open = false)} />
  {/if}
</div>

<style>
  .model-picker { min-width: 0; }
  .trigger { display: flex; align-items: center; gap: var(--s4); width: 100%; min-height: var(--target); padding: var(--s5) var(--s8); border: 0; border-radius: var(--radius-pill); background: var(--field-bg, var(--raised)); font-size: var(--fs-input); color: inherit; text-align: left; white-space: nowrap; }
  .trigger[aria-disabled='true'] { color: var(--muted); cursor: default; }
  .value { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .bench { margin: var(--s2) var(--s5) 0; color: var(--muted); font-size: var(--fs-sm); }
  .bench a { color: inherit; }
  .trigger :global(svg) { color: var(--secondary); }
</style>
