<script lang="ts">
  import Icon from '#lib/ui/Icon.svelte';
  import type { WarningView } from './subscriptions.js';

  let { warnings, onopen }: { warnings: WarningView[]; onopen: () => void } = $props();

  const tone = $derived(warnings.some((warning) => warning.tone === 'danger') ? 'danger' : 'warning');
  const summary = $derived(
    warnings.length === 1
      ? warnings[0]!.text
      : `${warnings[0]?.text ?? ''} · ещё ${warnings.length - 1}`,
  );
  const label = $derived(warnings.map((warning) => warning.text).join('; '));
</script>

<button type="button" class="warnings-line" data-limits-warnings data-tone={tone} aria-label={label} onclick={onopen}>
  <span class="text">{summary}</span>
  <span class="chevron" aria-hidden="true"><Icon name="chevron" /></span>
</button>

<style>
  .warnings-line { display: flex; align-items: center; gap: var(--s6); width: calc(100% - var(--gutter) * 2); min-height: var(--target); margin: var(--s0) var(--gutter) var(--s3); padding: var(--s4) var(--s6); border: 0; border-radius: var(--radius-card); background: var(--surface); color: var(--warning); font: inherit; font-size: var(--fs-meta); text-align: start; cursor: pointer; }
  .warnings-line[data-tone='danger'] { color: var(--danger); }
  .text { flex: 1; min-width: 0; overflow-wrap: anywhere; line-height: var(--lh-tight); }
  .chevron { display: inline-flex; color: var(--muted); }
</style>
