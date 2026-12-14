<script lang="ts">
  import type { Snippet } from "svelte";
  let { title, subtitle, open, children }: { title: string; subtitle?: string; open?: boolean; children: Snippet } = $props();
</script>

<section aria-label={title} data-open={open === undefined ? undefined : String(open)}>{#if subtitle}<p>{subtitle}</p>{/if}{@render children()}</section>
