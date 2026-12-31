<script lang="ts">
	import { resolve } from '$app/paths';
	import { listJobs } from '#lib/api/client.js';
	import type { Runtime } from '#lib/app/runtime.js';
	import { isTerminal, jobFacts, jobHref, jobWord, offlineNote, type JobView } from '#lib/jobs/model.js';
	import { sessionJobsTotal } from '#lib/screens/sessions/sessionJobs.js';
	import { hasJobReference } from './delegationNodes';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';

	let { chat, runtime, onnavigate }: { chat: ChatStore; runtime: Runtime; onnavigate?: () => void } = $props();

	const referenced = $derived(hasJobReference(chat));
	const total = $derived(sessionJobsTotal(chat.jobs));
	let ids = $state<string[]>([]);
	let limit = $state(50);
	let retry = $state(0);
	let failed = $state(false);
	let loaded = $state(false);
	let expanded = $state(false);

	// Сводка в чате не содержит идентификаторов. В общий список машин не заглядываем:
	// только хаб может подтвердить, что задача принадлежит именно этому разговору.
	$effect(() => {
		const conversation = chat.id;
		if (!conversation) return;
		void runtime.machines.jobsEpoch;
		void total;
		void referenced;
		void retry;
		let current = true;
		failed = false;
		void listJobs({ conversation, limit }).then(({ data }) => {
			if (!current) return;
			const own = data.items.filter((job) => job.id && job.conversation_id === conversation);
			// Событие об отмене могло обогнать список без смены состояния задачи.
			runtime.machines.mergeJobs(own.filter((job) => {
				const known = runtime.machines.jobs.get(job.id);
				return !known || (known.conversation_id === conversation && !isTerminal(known.state) &&
					(!known.cancel_requested || job.cancel_requested || isTerminal(job.state)));
			}));
			ids = own.map((job) => job.id);
			loaded = true;
		}).catch(() => {
			if (current) failed = true;
		});
		return () => { current = false; };
	});

	const jobs = $derived(ids.map((id) => runtime.machines.jobs.get(id))
		.filter((job): job is JobView => job?.conversation_id === chat.id));
	const active = $derived(jobs.filter((job) => !isTerminal(job.state)));
	const past = $derived(jobs.filter((job) => isTerminal(job.state)));
	const shown = $derived([...active, ...(expanded ? past : past.slice(0, 3))]);
</script>

{#if jobs.length || total || referenced || failed}
	<div class="jobs">
		<strong>Задачи этой сессии</strong>
		{#if failed}
			<span role="status">Не удалось загрузить задачи</span>
			<button type="button" onclick={() => retry++}>Повторить</button>
		{:else if !loaded}
			<span role="status">Загружаю задачи…</span>
		{:else if jobs.length === 0}
			<span role="status">Нет доступных задач этой сессии</span>
		{:else if active.length < total}
			<span role="status">Не все текущие задачи есть в списке</span>
		{/if}
		{#each shown as job (job.id)}
			{@const facts = jobFacts(job)}
			{@const status = jobWord(facts, runtime.maintenance?.isAffectedJob(job.id) ?? false)}
			{@const cancel = job.cancel_requested && !isTerminal(job.state)}
			<a href={resolve(jobHref(job.id) as '/')} onclick={onnavigate} data-job={job.id}>
				<span class="title">{job.title?.trim() || 'Задача'} · {job.id.slice(-8)}</span>
				<span data-tone={cancel ? 'warning' : status.tone}>
					{cancel ? 'Запрошена отмена' : status.word}{offlineNote(facts) ? ` · ${offlineNote(facts)}` : ''}
				</span>
				<span>Состояние и журнал</span>
			</a>
		{/each}
		{#if past.length > 3}
			<button type="button" aria-expanded={expanded} onclick={() => expanded = !expanded}>
				{expanded ? 'Свернуть' : `Ранее · ${past.length - 3}`}
			</button>
		{/if}
		{#if ids.length === limit}
			{#if limit === 50}
				<button type="button" onclick={() => { limit = 200; expanded = true; }}>Загрузить до 200 задач</button>
			{:else}
				<span>Показаны последние 200 задач</span>
			{/if}
		{/if}
	</div>
{/if}

<style>
	.jobs, a {
		display: flex;
		flex-direction: column;
		gap: var(--s1);
		min-width: 0;
	}
	.jobs {
		padding: var(--s2) var(--s3);
		font-size: var(--fs-sm);
		color: var(--muted);
	}
	strong, .title {
		font-size: var(--fs-meta);
		font-weight: var(--weight-medium);
		color: var(--text);
		overflow-wrap: anywhere;
	}
	a, button {
		min-height: var(--target);
		padding: var(--s2);
		background: var(--transparent);
		text-align: left;
		text-decoration: none;
		color: var(--accent-link);
	}
	[data-tone] { color: var(--muted); }
	[data-tone='accent'] { color: var(--accent-link); }
	[data-tone='danger'] { color: var(--danger); }
	[data-tone='warning'] { color: var(--warning); }
	[data-tone='success'] { color: var(--success); }
</style>
