<script lang="ts">
  import type { Snippet } from 'svelte';
  import { leave } from './exit';
  let { label, children }: { label: string; children: Snippet } = $props();
</script>
<div class="menu pop-motion" role="menu" aria-label={label} out:leave|global>{@render children()}</div>
<style>
  .menu { display: flex; flex-direction: column; min-width: var(--preview-height); max-width: 100%; padding: var(--s3); border-radius: var(--radius-card); background: var(--popover); color: var(--text); }
</style>
