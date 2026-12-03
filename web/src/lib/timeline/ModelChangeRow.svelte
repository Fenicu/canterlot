<script lang="ts">
	import { modelChangeLine } from '#lib/format/modelResolution.js';
	import type { ModelChangeModel } from '#lib/stores/timeline.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { change }: { change: ModelChangeModel } = $props();
</script>

<p class="model-change" data-direction={change.direction}>
	{#if change.direction === 'downgrade'}<Icon name="warning" />{/if}
	<span class="text">{modelChangeLine(change)}</span>
</p>

<style>
	.model-change {
		display: flex;
		align-items: center;
		gap: var(--s3);
		margin: 0;
		padding-inline: var(--s6);
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	.model-change[data-direction='downgrade'] {
		color: var(--warning);
	}
	.model-change :global(svg) {
		flex: none;
		width: var(--icon-small);
		height: var(--icon-small);
	}
	.text {
		min-width: 0;
		overflow-wrap: anywhere;
	}
</style>
