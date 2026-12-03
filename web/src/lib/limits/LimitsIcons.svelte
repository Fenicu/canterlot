<script lang="ts">
  import SubscriptionRing from './SubscriptionRing.svelte';
  import { pairLabel } from './label.js';
  import type { Note, Pair } from './subscriptions.js';

  let { pairs, note, onopen }: { pairs: Pair[]; note: Note | null; onopen: (key: string) => void } = $props();
</script>

<div class="icons" data-limits-view="icons">
  {#if pairs.length}
    <div class="row">
      {#each pairs as pair (pair.key)}
        <button type="button" class="pair" data-pair={pair.key} data-tone={pair.tone} aria-label={pairLabel(pair)} onclick={() => onopen(pair.key)}>
          <SubscriptionRing {pair} />
          <b>{pair.tight?.meter.text}</b>
          <span class="reset">{pair.tight?.meter.resetShort}</span>
          {#if pair.account !== 'owner'}<span class="account">{pair.account}</span>{/if}
        </button>
      {/each}
    </div>
  {/if}
  {#if note}<button type="button" class="note" data-note={note.kind} data-tone={note.tone} onclick={() => onopen(note.key)}>{note.text}</button>{/if}
</div>

<style>
  .icons { margin: var(--s0) var(--gutter) var(--s3); }
  .row { display: flex; gap: var(--s2); overflow-x: auto; scrollbar-width: none; }
  .pair { flex: 1 0 auto; display: flex; flex-direction: column; align-items: center; gap: var(--s1); min-width: var(--target); max-width: 33%; padding: var(--s2); border: 0; border-radius: var(--radius-sm); background: var(--transparent); color: var(--text); font: inherit; line-height: var(--lh-tight); cursor: pointer; }
  b { font-size: var(--fs-meta); font-weight: var(--weight-semibold); font-variant-numeric: tabular-nums; }
  [data-tone='warning'] b { color: var(--warning); }
  [data-tone='danger'] b { color: var(--danger); }
  .reset, .account { color: var(--muted); font-size: var(--fs-xs); font-variant-numeric: tabular-nums; white-space: nowrap; }
  .account { max-width: 100%; overflow: hidden; text-overflow: ellipsis; }
  .note { display: block; width: 100%; min-height: var(--target); padding: var(--s2) var(--s0); border: 0; background: var(--transparent); color: var(--secondary); font: inherit; font-size: var(--fs-sm); text-align: start; cursor: pointer; }
  .note[data-tone='warning'] { color: var(--warning); }
  .note[data-tone='danger'] { color: var(--danger); }
</style>
