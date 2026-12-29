<script lang="ts">
  import type { InterruptControl } from '#lib/composer/interrupt.svelte.js';
  import Icon from '#lib/ui/Icon.svelte';
  import WorkMotif from '#lib/ui/WorkMotif.svelte';
  import { swapOn } from '#lib/ui/swap.js';
  import { liveLineText } from '#lib/timeline/present.js';
  import { leaseWaitText, type LeaseWait } from '#lib/format/lease.js';
  let {
    phase = 'working',
    tool = '',
    startedAt,
    now,
    interrupt = null,
    waiting = null,
    inFooter = false,
    quiet = false
  }: { phase?: string; tool?: string; startedAt: number; now: number; interrupt?: InterruptControl | null; waiting?: LeaseWait | null; quiet?: boolean; inFooter?: boolean } = $props();
  // Процесс стоит в очереди тяжёлых задач машины: место в очереди важнее имени инструмента.
  const text = $derived(waiting ? leaseWaitText(waiting) : liveLineText(phase, Math.max(0, now - startedAt), tool));
  // Занятие («Генерирует», «Выполняет Bash») сменяется подписью, а часы хода после « · » тикают на месте без движения.
  // Разделитель живёт в подписи, чтобы часы не начинались с точки при нехватке места.
  const parts = $derived.by(() => {
    const cut = waiting ? -1 : text.lastIndexOf(' · ');
    return cut < 0 ? { label: text, tail: '' } : { label: text.slice(0, cut), tail: ` ${text.slice(cut + 3)}` };
  });
  const labelText = $derived(parts.tail ? `${parts.label} ·` : parts.label);
</script>

<div class="live" class:embedded={inFooter} data-working data-quiet={quiet ? '' : undefined} data-lease-wait={waiting ? '' : undefined}>
  {#if waiting || phase === 'starting' || phase === 'error' || phase === 'done'}
    <span class="still" class:failed={!waiting && phase === 'error'} aria-hidden="true">
      <Icon name={waiting ? 'hammer' : phase === 'error' ? 'warning' : phase === 'done' ? 'doc' : 'hourglass'} />
    </span>
  {:else}
    <WorkMotif tool={phase === 'tool'} />
  {/if}<span class="text" title={text} class:sr-only={quiet}><span class="label" use:swapOn={{ text: labelText, key: waiting ? 'wait' : parts.label, direct: true }}></span><span class="tail">{parts.tail}</span></span>
  <!-- Прервать ход можно здесь, вдали от «Отправить»: промах по кнопке отправки не прерывает работу. -->
  {#if interrupt}
    <button type="button" class="stop" data-interrupt aria-busy={interrupt.running} onclick={() => void interrupt.interrupt()}><Icon name="stop" /><span>{interrupt.label}</span></button>
  {/if}
</div>

<style>
  /* Строка хода остаётся своей высоты, а цель «Прервать» выступает над ней и под ней на половину
     остатка цели. Недостающие до соседей зазоры отдаём строке: сверху до строки инструмента,
     снизу до подвала карточки, иначе цель ложится на их кнопки. */
  .live { display: flex; align-items: center; gap: var(--s3); margin-block: calc((var(--target) - var(--icon)) / 2 - var(--s2)) calc((var(--target) - var(--icon)) / 2 - var(--s2) * 2); color: var(--secondary); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; }
  .text { display: flex; min-width: 0; white-space: nowrap; }
  .label { flex: 0 1 auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .tail { flex: none; white-space: pre; }
  .still { flex: none; display: inline-flex; color: var(--secondary); }
  .still.failed { color: var(--danger); }
  .still :global(svg) { width: var(--icon-small); height: var(--icon-small); }
  /* Цель нажатия 44 px держится на строке, а лишнее уходит в отрицательные поля. */
  .stop {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: var(--s3);
    min-height: var(--target);
    margin-block: var(--icon-hang);
    margin-inline-start: auto;
    padding-inline: var(--s6);
    border: var(--s0);
    border-radius: var(--radius-pill);
    background: var(--transparent);
    color: var(--secondary);
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
    white-space: nowrap;
  }
  /* Подпись и действия делят одну строку. Кнопка в ней занимает всю цель касания
     без выступающих полей, а длинная фаза сохраняет место для часов. */
  .embedded { flex: 1; min-width: 0; margin-block: var(--s0); }
  .embedded .stop { margin-block: var(--s0); padding-inline: var(--s2); max-width: 58%; white-space: normal; overflow-wrap: anywhere; }
  @media (hover: hover) and (pointer: fine) {
    .embedded .stop { min-height: var(--row-footer); }
  }
  @container (max-width: 23rem) {
    .embedded:not([data-quiet]) :global(.write) { display: none; }
    .embedded .text { flex-direction: column; overflow: hidden; line-height: var(--lh-tight); }
    .embedded .tail { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .embedded .stop :global(svg) { display: none; }
  }
  .stop:hover { background: var(--hover); color: var(--text); }
  .stop :global(svg) { width: var(--icon-small); height: var(--icon-small); }
</style>
