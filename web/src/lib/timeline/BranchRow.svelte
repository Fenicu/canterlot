<script lang="ts">
	import { resolve } from '$app/paths';
	import { shortCommit } from '#lib/screens/chat/branch.js';
	import type { BranchModel } from '#lib/stores/timeline.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { branch }: { branch: BranchModel } = $props();

	// Прыжок к сообщению, с которого ветка начата: место в ленте чат найдёт сам.
	const target = $derived(branch.sourceInputId ? `?input=${branch.sourceInputId}` : '');
</script>

<p class="branch">
	<Icon name="branch" />
	<span class="text">
		{#if branch.sourceConversationId}
			Ветка из сессии <a class="tap-target" href={resolve(`/c/${branch.sourceConversationId}${target}` as '/')}>«{branch.sourceTitle}»</a>
		{:else}Ветка удалённой сессии{/if}
		{#if branch.baseCommit}· <code>{shortCommit(branch.baseCommit)}</code>{/if}
	</span>
</p>

<style>
	.branch {
		display: flex;
		align-items: center;
		gap: var(--s3);
		margin: 0;
		padding-inline: var(--s6);
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	.branch :global(svg) {
		flex: none;
		width: var(--icon-small);
		height: var(--icon-small);
	}
	.text {
		min-width: 0;
		overflow-wrap: anywhere;
	}
	a { color: var(--accent-link); text-decoration: none; }
	a:hover, a:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
</style>
