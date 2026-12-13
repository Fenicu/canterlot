<script lang="ts">
  import type { Snippet } from "svelte";
  let { title, open, children }: { title: string; open?: boolean; children: Snippet } = $props();
</script>

<section aria-label={title} data-open={open === undefined ? undefined : String(open)}>{@render children()}</section>
