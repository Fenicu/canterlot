<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import type { ConnectionStatus } from '#lib/sync/connection.js';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';
	import Sheet from '#lib/ui/Sheet.svelte';
	import {
		fetchProjectSkills,
		projectSkillsFingerprint,
		type ProjectSkillsFingerprintSource,
		type ProjectSkillsState
	} from './projectSkills.js';

	// `conversationId` захватывает хозяин в момент явного открытия: догрузка
	// листа не должна перецелить запрос на другой разговор.
	let {
		chat,
		conversationId,
		connection = undefined,
		onclose
	}: {
		chat: ChatStore;
		conversationId: string;
		connection?: ConnectionStatus;
		onclose: () => void;
	} = $props();

	const execution = $derived(chat.execution as { execution_id?: string; generation?: number | string; state?: string; native_conversation_id?: string | null } | null);
	const effective = $derived(chat.settings?.effective as { model?: string; effort?: string; permission_mode?: string } | null | undefined);
	const activity = $derived(chat.activity as { state?: string; since?: string; evidence?: { last_turn_at?: string | null } } | null);
	const detail = $derived(chat.detail as { side_of?: string | null; spawn_depth?: number } | null);
	const source = $derived<ProjectSkillsFingerprintSource>({
		id: conversationId,
		connectionPhase: String(connection?.phase ?? ''),
		connectionSince: String(connection?.since ?? ''),
		connectionAttempt: String(connection?.attempt ?? ''),
		connectionResyncs: String(connection?.resyncs ?? ''),
		activityState: String(activity?.state ?? ''),
		activitySince: String(activity?.since ?? ''),
		lastTurnAt: String(activity?.evidence?.last_turn_at ?? ''),
		executionId: String(execution?.execution_id ?? ''),
		executionGeneration: String(execution?.generation ?? ''),
		executionState: String(execution?.state ?? ''),
		nativeThreadId: String(execution?.native_conversation_id ?? ''),
		settingsRev: String(chat.settings?.rev ?? ''),
		effectiveModel: String(effective?.model ?? ''),
		effectiveEffort: String(effective?.effort ?? ''),
		effectivePermissionMode: String(effective?.permission_mode ?? ''),
		runSlot: String(chat.queue?.run_slot ?? ''),
		sideOf: String(detail?.side_of ?? ''),
		spawnDepth: String(detail?.spawn_depth ?? '')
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
		// Привязка фиксируется здесь, а не из живого chat.id: запрос уходит
		// ровно в разговор, ради которого лист открыли.
		const target = conversationId;
		captured = fingerprint;
		started = true;
		const mine = ++generation;
		controller = new AbortController();
		const { signal } = controller;
		void fetchProjectSkills(target, signal).then((result) => {
			if (mine !== generation || signal.aborted) return;
			controller = null;
			state = result;
		});
	});

	// Связь, ход, модель, тред или исполнение изменились после открытия —
	// имена отзываются и в показанном виде, и в ещё летящем ответе.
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
