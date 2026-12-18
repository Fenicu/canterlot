<script lang="ts">
  import Gauge from '#lib/ui/Gauge.svelte';
  import SubscriptionLogo from './SubscriptionLogo.svelte';
  import { pairLabel } from './label.js';
  import { cardWindows, type Note, type Pair } from './subscriptions.js';

  let { pairs, orphans, onopen }: { pairs: Pair[]; orphans: Note[]; onopen: (key: string) => void } = $props();
</script>

<div class="cards-view" data-limits-view="cards">
  {#if pairs.length}
    <div class="cards">
      {#each pairs as pair (pair.key)}
        {@const note = pair.notes[0]}
        <button type="button" class="card" data-pair={pair.key} data-tone={pair.tone} onclick={() => onopen(pair.key)}>
          <span class="sr-only">{pairLabel(pair)}{note ? `, ${note.brief}` : ''}</span>
          <span class="head" aria-hidden="true">
            <SubscriptionLogo vendor={pair.vendor} name={pair.name} size="small" />
            <span class="name">{pair.name}</span>
          </span>
          {#each cardWindows(pair) as window (window.id)}
            <span class="window" data-window={window.id} data-tone={window.tone} data-stale={window.state === 'stale' || undefined} aria-hidden="true">
              <span class="tag">{window.short}</span>
              <span class="gauge"><Gauge value={window.state === 'live' ? window.meter.fill : 0} tone={window.tone} quiet label="{pair.name}, {window.label}" /></span>
              <b>{window.meter.text}</b>
            </span>
          {/each}
          {#if pair.status || pair.reserve || pair.estimated || pair.poll?.failure}
            <span class="marks" aria-hidden="true">{[pair.status?.text, pair.reserve ? 'резерв' : '', pair.estimated ? 'оценка' : '', pair.poll?.failure ? 'ошибка опроса' : ''].filter(Boolean).join(' · ')}</span>
          {/if}
          {#if note}<span class="note" data-note={note.kind} data-tone={note.tone} aria-hidden="true">{note.brief}</span>{/if}
        </button>
      {/each}
    </div>
  {/if}
  {#each orphans as note (`${note.key}:${note.kind}:${note.text}`)}
    <button type="button" class="orphan" data-note={note.kind} data-tone={note.tone} onclick={() => onopen(note.key)}>{note.text}</button>
  {/each}
</div>

<style>
  .cards-view { margin: var(--s0) var(--s0) var(--s3); }
  .cards { display: flex; gap: var(--s4); overflow-x: auto; padding-inline: var(--gutter); scroll-padding-inline: var(--gutter); scroll-snap-type: x proximity; scrollbar-width: none; }
  .card { flex: 0 0 min(46%, calc(var(--gauge-width) * 1.5)); display: flex; flex-direction: column; gap: var(--s2); min-width: calc(var(--target) * 3.5); padding: var(--s6); border: 0; border-radius: var(--radius-card); background: var(--surface); color: var(--text); font: inherit; font-size: var(--fs-sm); text-align: start; cursor: pointer; scroll-snap-align: start; }
  .head { display: flex; align-items: center; gap: var(--s4); min-width: 0; }
  .name { min-width: 0; overflow: hidden; font-weight: var(--weight-semibold); text-overflow: ellipsis; white-space: nowrap; }
  .window { display: grid; grid-template-columns: calc(var(--s10) + var(--s2)) minmax(0, 1fr) max-content; align-items: center; gap: var(--s4); }
  .tag, .marks { color: var(--muted); font-size: var(--fs-xs); }
  .gauge { display: flex; min-width: 0; --gauge-width: 100%; }
  b { font-weight: var(--weight-semibold); font-variant-numeric: tabular-nums; }
  .window[data-tone='warning'] b { color: var(--warning); }
  .window[data-tone='danger'] b { color: var(--danger); }
  [data-stale] b { color: var(--muted); font-weight: var(--weight-normal); }
  .note { margin-top: auto; color: var(--secondary); }
  .note[data-tone='warning'], .orphan[data-tone='warning'] { color: var(--warning); }
  .note[data-tone='danger'], .orphan[data-tone='danger'] { color: var(--danger); }
  .orphan { display: block; width: 100%; min-height: var(--target); padding: var(--s2) var(--gutter); border: 0; background: var(--transparent); color: var(--secondary); font: inherit; font-size: var(--fs-sm); text-align: start; cursor: pointer; }
</style>
