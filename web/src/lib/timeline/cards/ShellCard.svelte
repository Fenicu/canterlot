<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import ToolOutput from '#lib/timeline/ToolOutput.svelte';
  import StatusPill from '#lib/timeline/StatusPill.svelte';
  import { toolBackground, toolPillText, toolTiming } from '#lib/timeline/present.js';
  import CardShell from './CardShell.svelte';
  import CodeLines from './CodeLines.svelte';
  import CopyButton from './CopyButton.svelte';
  import ExecutionSummary from './ExecutionSummary.svelte';
  import type { ShellData } from './defs/shell';
  import type { CardProps } from './types';
  import { columnsFor, DEFAULT_COLUMNS, layoutCommand } from './shellLayout';

  let { call, data, line, word, grows, quiet, env }: CardProps<ShellData> = $props();
  /** Столько строк команды видно сразу; длинный скрипт раскрывается целиком по кнопке. */
  const SHOWN = 15;
  /** До этой длины команда видна целиком: прятать одну-три строки хуже, чем показать их. */
  const WHOLE = 18;
  /** Десять нулей в шрифте блока кода: по ним считается ширина одного знака. */
  const PROBE = '0000000000';
  /** Уже этой ширины длинные аргументы переносятся: на телефоне иначе режутся о правый край. */
  const WRAP_COLUMNS = 64;
  const key = $derived(`shell:${call.block.id}`);
  const all = $derived(env.folds.isOpen(key));
  // Ширина карточки меряется на месте: на телефоне в строку входит меньше знаков, чем на столе.
  let codeBox = $state<HTMLElement | null>(null);
  let columns = $state(DEFAULT_COLUMNS);
  let measured = DEFAULT_COLUMNS;
  const lines = $derived(layoutCommand(data.command, columns) ?? data.rows);
  const collapsed = $derived(lines.length > WHOLE ? lines.slice(0, SHOWN) : lines);
  const shown = $derived((all ? lines : collapsed).map((row) => ({ text: row.text, lang: row.lang })));
  const wrapped = $derived(columns < WRAP_COLUMNS);

  function measure(): void {
    const box = codeBox;
    if (!box) return;
    const probe = box.querySelector<HTMLElement>('[data-char-probe]');
    const pre = box.querySelector<HTMLElement>('pre.code');
    if (!probe || !pre) return;
    const char = probe.getBoundingClientRect().width / PROBE.length;
    const preStyle = getComputedStyle(pre);
    const rowStyle = getComputedStyle(pre.querySelector<HTMLElement>('.row') ?? pre);
    const margins = (parseFloat(preStyle.marginInlineStart) || 0) + (parseFloat(preStyle.marginInlineEnd) || 0);
    const padding = (parseFloat(rowStyle.paddingInlineStart) || 0) + (parseFloat(rowStyle.paddingInlineEnd) || 0);
    const next = columnsFor(box.getBoundingClientRect().width - margins - padding, char);
    if (next === measured) return;
    measured = next;
    columns = next;
  }

  $effect(() => {
    const box = codeBox;
    if (!box) return;
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => measure());
    observer.observe(box);
    return () => observer.disconnect();
  });
  const timing = $derived(toolTiming(call.block, call.result, env.working, env.background));
  const took = $derived(toolPillText({ running: timing.running, error: false, startedAt: timing.startedAt, finishedAt: timing.finishedAt, now: env.now }));
  const outputLines = $derived(call.result && call.result.state !== 'streaming' ? (call.result.lineCount ?? (call.output ? call.output.split('\n').length : 0)) : 0);
  const launched = $derived(toolBackground(call.result));
</script>

<!-- Команда видна всегда, вывод свёрнут: раскрытие показывает его хвост и «Показать полностью». -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="вывод">
  {#snippet head()}<span class="title" data-role="shell-title">{data.description || 'Команда'}</span>{/snippet}
  {#snippet badge()}
    {#if env.background || data.background}<StatusPill state="background" text="Фоном" />{:else if launched}<StatusPill state="background" text="В фоне" />{/if}
  {/snippet}
  {#if !env.requested}
    <div class="code-box" bind:this={codeBox}>
      <span class="probe" aria-hidden="true" data-char-probe>{PROBE}</span>
      <CodeLines lines={shown} lang="bash" label="Команда" wrap={wrapped} />
    </div>
  {/if}
  <div class="meta" data-role="shell-meta">
    {#if !env.requested && lines.length > WHOLE}
      <button type="button" class="more" aria-expanded={all} onclick={() => env.folds.toggle(key)}>{all ? 'Свернуть команду' : `Вся команда · ${lines.length} ${fmt.plural(lines.length, ['строка', 'строки', 'строк'])}`}</button>
    {/if}
    {#if data.cwd}<span class="cwd" data-role="shell-cwd">{data.cwd}</span>{/if}
    {#if data.outcome.exit === 0}<span>код 0</span>{/if}
    {#if took}<span data-role="shell-took">{took}</span>{/if}
    {#if outputLines > 0}<span>вывод · {outputLines} {fmt.plural(outputLines, ['строка', 'строки', 'строк'])}</span>{/if}
    {#if !env.requested && data.copy !== null}<CopyButton text={data.copy} label="Скопировать команду" />{/if}
  </div>
  {#each data.summaries as summary, index (index)}
    <ExecutionSummary {summary} />
  {/each}
  {#snippet fold()}
    {#if call.result}
      <ToolOutput block={call.result} running={call.state === 'running'} load={env.load} />
    {:else}
      <p class="none">{call.state === 'running' ? 'Вывод ещё не пришёл' : 'Вывода нет'}</p>
    {/if}
  {/snippet}
</CardShell>

<style>
  .title { min-width: 0; overflow: hidden; color: var(--text); text-overflow: ellipsis; white-space: nowrap; }
  .code-box { position: relative; min-width: 0; }
  /* Тот же шрифт, что у блока кода: по ширине десяти нулей считается ширина знака. */
  .probe { position: absolute; visibility: hidden; pointer-events: none; font-family: var(--font-mono); font-size: var(--fs-sm); line-height: var(--lh-code); white-space: pre; }
  .meta { display: flex; flex-wrap: wrap; align-items: center; column-gap: var(--s5); min-width: 0; margin-block: calc(var(--s2) * -1) calc(var(--s4) * -1); color: var(--secondary); font-size: var(--fs-sm); }
  .cwd { min-width: 0; overflow: hidden; font-family: var(--font-mono); text-overflow: ellipsis; white-space: nowrap; }
  .more { min-height: var(--target); padding: var(--s0); background: var(--transparent); color: var(--accent-link); font-size: var(--fs-sm); }
  .none { margin: var(--s0); padding: var(--s4) var(--s6); border-radius: var(--radius-card); background: var(--code); color: var(--secondary); font-size: var(--fs-sm); }
</style>
