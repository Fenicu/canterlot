<script lang="ts">
  import { changesNotes, changesPresent, changesText, type ChangesSummary } from './changes';

  let { changes, role, partialRole }: { changes: ChangesSummary; role: string; partialRole: string } = $props();

  const present = $derived(changesPresent(changes));
  const notes = $derived(changesNotes(changes));
</script>

{#if present}
  <div class="changes" data-role={role}>{changesText(changes)}</div>
{/if}
{#if notes.length > 0}<p class="partial" data-role={partialRole}>{notes.join(' · ')}</p>{/if}

<style>
  .changes { margin: var(--s0); color: var(--secondary); font-variant-numeric: tabular-nums; overflow-wrap: anywhere; }
  .partial { margin: var(--s0); color: var(--warning); font-size: var(--fs-sm); overflow-wrap: anywhere; }
</style>
