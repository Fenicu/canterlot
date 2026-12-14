<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';
	import Sheet from '#lib/ui/Sheet.svelte';
	import {
		fetchProjectSkills,
		projectSkillsFingerprint,
		type ProjectSkillsFingerprintSource,
		type ProjectSkillsState
	} from './projectSkills.js';

	let { chat, onclose }: { chat: ChatStore; onclose: () => void } = $props();

	const execution = $derived(chat.execution as { execution_id?: string; generation?: number | string; state?: string } | null);
	const source = $derived<ProjectSkillsFingerprintSource>({
		id: chat.id,
		activityState: String((chat.activity as { state?: string } | null)?.state ?? ''),
		executionId: String(execution?.execution_id ?? ''),
		executionGeneration: String(execution?.generation ?? ''),
		executionState: String(execution?.state ?? ''),
		model: String((chat.detail as { model?: string } | null)?.model ?? ''),
		turnRecorded: chat.turnRecorded
	});
	const fingerprint = $derived(projectSkillsFingerprint(source));

	let state = $state<ProjectSkillsState>({ kind: 'loading' });
	let captured = '';
	let started = false;
	let generation = 0;
	let controller: AbortController | null = null;

	function invalidate() {
		generation += 1;
		controller?.abort();
		controller = null;
		state = { kind: 'busy' };
	}

	onMount(() => {
		captured = fingerprint;
		started = true;
		const mine = ++generation;
		controller = new AbortController();
		const { signal } = controller;
		const conversationId = chat.id;
		void fetchProjectSkills(conversationId, signal).then((result) => {
			if (mine !== generation || signal.aborted) return;
			controller = null;
			state = result;
		});
	});

	// Смена хода, модели, исполнения или разговора после открытия гасит показ:
	// поздний ответ не должен воскреснуть в новом контексте.
	$effect(() => {
		if (started && fingerprint !== captured) invalidate();
	});

	onDestroy(() => {
		generation += 1;
		controller?.abort();
		controller = null;
	});
</script>

<Sheet open title="Навыки проекта" subtitle="Только просмотр. Навыки не запускаются" {onclose}>
	{#if state.kind === 'loading'}
		<p role="status">Загружаю…</p>
	{:else if state.kind === 'ready'}
		<ul class="skills">
			{#each state.names as name (name)}
				<li>{name}</li>
			{/each}
		</ul>
	{:else if state.kind === 'empty'}
		<p>Навыков проекта нет</p>
	{:else if state.kind === 'busy'}
		<p role="status">Чат занят или обновляется — закройте лист и откройте снова</p>
	{:else}
		<p role="status">Не удалось прочитать навыки</p>
	{/if}
</Sheet>

<style>
	.skills {
		margin: 0;
		padding: 0;
		list-style: none;
	}
	.skills li {
		display: flex;
		align-items: center;
		min-height: var(--target);
		padding-block: var(--s2);
		font-size: var(--fs-sm);
		line-height: var(--lh-tight);
		color: var(--text);
		overflow-wrap: anywhere;
	}
	.skills li + li {
		border-top: var(--hairline) solid var(--line);
	}
	p {
		margin: 0;
		color: var(--muted);
		font-size: var(--fs-sm);
		line-height: var(--lh-body);
	}
</style>
