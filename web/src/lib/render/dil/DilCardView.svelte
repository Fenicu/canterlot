<script lang="ts">
  import DilNodeView from './DilNodeView.svelte';
  import { AGENT_TAG, CARD_LABEL, FORM_PREVIEW_NOTE, stateDefaults } from './presentation.js';
  import type { DilCard } from './types.js';

  let { card }: { card: DilCard } = $props();
  const state = $derived(stateDefaults(card));
  const form = $derived(card.declarations.length > 0);
</script>

<figure class="dil-card" data-dil="card" aria-label={CARD_LABEL}>
  <figcaption class="agent-tag" data-dil="agent-tag">
    <span class="agent-dot" aria-hidden="true"></span>
    {AGENT_TAG}
  </figcaption>
  <div class="body">
    <DilNodeView node={card.root} {state} depth={0} />
    {#if form}
      <p class="preview-note" data-dil="preview-note">{FORM_PREVIEW_NOTE}</p>
    {/if}
  </div>
</figure>

<style>
  .dil-card {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    max-width: 100%;
    margin: var(--s0);
    container-type: inline-size;
    color: var(--text);
  }
  .agent-tag {
    display: inline-flex;
    align-items: center;
    align-self: flex-start;
    gap: var(--s3);
    color: var(--muted);
    font-size: var(--fs-xs);
    line-height: var(--lh-tight);
    letter-spacing: var(--tracking-tight);
  }
  .agent-dot {
    flex: none;
    width: var(--s3);
    height: var(--s3);
    border-radius: var(--radius-round);
    background: var(--accent);
  }
  .body {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    max-width: 100%;
  }
  .preview-note {
    margin: var(--s0);
    color: var(--muted);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
</style>
