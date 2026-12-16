<script lang="ts">
	import { resolve } from '$app/paths';
	import { conversationHistory } from '#lib/api/client.js';

	let { childId, onnavigate }: { childId: string; onnavigate?: () => void } = $props();

	let busy = $state(false);
	let link = $state('');
	let note = $state('');

	// Не читаем все дочерние чаты при открытии дерева. Из хвоста выбранной сессии
	// берём только место ответа, подтверждённого хабом, а не последний блок вообще.
	async function findAnswer() {
		if (busy) return;
		busy = true;
		note = '';
		try {
			const { data } = await conversationHistory(childId, { limit: 50 });
			const answer = data.items.findLast((item) =>
				item.kind === 'block' && item.block_kind === 'text' && item.main_assistant_text === true &&
				!item.parent_block_id && !item.rewound_by && !item.revision_gap && item.state === 'final'
			);
			if (answer?.kind === 'block') {
				link = `${resolve(`/c/${childId}` as '/')}?block=${encodeURIComponent(answer.id)}&seq=${encodeURIComponent(answer.created_seq)}`;
			} else {
				note = 'Ответ не найден среди последних 50 записей. Откройте сессию.';
			}
		} catch {
			note = 'Не удалось прочитать ответ';
		} finally {
			busy = false;
		}
	}
</script>

<div class="answer">
	{#if link}
		<!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
		<a href={link} onclick={onnavigate}>Открыть последний ответ</a>
	{:else}
		<button type="button" data-answer={childId} aria-busy={busy} onclick={findAnswer}>
			{busy ? 'Ищу ответ…' : note ? 'Повторить поиск' : 'Найти последний ответ'}
		</button>
		{#if note}<span role="status">{note}</span>{/if}
	{/if}
</div>

<style>
	.answer {
		padding-inline: var(--s5);
		font-size: var(--fs-sm);
		color: var(--muted);
	}
	button, a {
		display: inline-flex;
		align-items: center;
		min-height: var(--target);
		padding: var(--s0);
		background: var(--transparent);
		color: var(--accent-link);
		text-decoration: none;
	}
	span { display: block; }
</style>
