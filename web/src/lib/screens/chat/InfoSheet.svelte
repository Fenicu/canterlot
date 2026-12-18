<script lang="ts">
	import { errorText } from '#lib/api/errors.js';
	import { ApiError } from '#lib/api/http.js';
	import { onMount } from 'svelte';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';
	import { getProjectInstruction, getProjectInstructions, getRun, putProjectInstruction } from '#lib/api/client.js';
	import InstructionsEditor, { type InstructionFile } from '#lib/screens/presets/InstructionsEditor.svelte';
	import type { RunInfo } from '#lib/stores/run.js';
	import { summarizeRun } from './info';
	import { contextDetails } from '#lib/timeline/compaction.js';
	import { dilChatContext, type DilChatDetail } from '#lib/timeline/dilGate.js';
	import ExportActions from './ExportActions.svelte';
	import Sheet from '#lib/ui/Sheet.svelte';
	import Button from '#lib/ui/Button.svelte';
	import { GO_ISOLATION_NOTE, GO_PINNED_NOTE, goBindingOf } from '#lib/goBinding.js';

	let {
		chat,
		runId,
		onclose
	}: {
		chat: ChatStore;
		runId: string;
		onclose: () => void;
	} = $props();

	let info = $state<RunInfo | null>(null);
	let loading = $state(true);
	let error = $state<string | null>(null);
	let missing = $state(false);
	let project = $state<{
		root: string;
		files: { file_id: string; path: string; present: boolean; can_create: boolean; size: number; mtime: string | null; digest: string; reason: string }[];
	} | null>(null);
	let projectError = $state('');
	let projectLoading = $state(true);
	let projectHidden = $state(false);
	let projectEditor = $state<{ fileId: string; title: string; path: string; initial: InstructionFile } | null>(null);

	const goBinding = $derived(goBindingOf(chat.detail));
	const sessionModel = $derived(
		((chat.settings as { effective?: { model?: string } } | null)?.effective?.model ||
			(chat.detail as { model?: string } | null)?.model) ?? null
	);
	const summary = $derived(info ? summarizeRun(info, chat.detail?.harness as { title?: string; provider?: string } | undefined, sessionModel) : null);
	// Лист открывается только из основной ленты ChatScreen; контекст беседы проверяет общий допуск DIL.
	const dilContextOk = $derived(dilChatContext(chat.detail as DilChatDetail | null, false));

	type McpServer = { name: string; status: string };
	const mcpServers = $derived(
		(((chat.detail as { mcp_servers?: McpServer[] | null } | null)?.mcp_servers ?? []) as McpServer[])
	);
	function mcpStatus(raw: string): string {
		switch (raw.toLowerCase()) {
			case 'connected':
			case 'ready':
			case 'ok':
				return 'Подключён';
			case 'failed':
			case 'error':
				return 'Ошибка';
			case 'needs_auth':
			case 'login':
			case 'unauthorized':
				return 'Нужен вход';
			case 'disconnected':
			case 'stopped':
				return 'Отключён';
			case 'tools_visible':
				return 'Видны инструменты';
			default:
				return 'Неизвестно';
		}
	}

	// Collect blocks for export that belong to this run
	const runBlocks = $derived.by(() => {
		const list = [...chat.blocks.values()];
		return list.filter((b) => b.inputCommandId === runId || b.id === runId);
	});

	async function loadRunInfo() {
		try {
			const res = await getRun(chat.id, runId);
			info = res.data as RunInfo;
			loading = false;
		} catch (err: unknown) {
			// Хода нет у хаба (ответ без хода или стёртая история): это не сбой, сведений просто нет.
			if (err instanceof ApiError && err.code === 'not_found') missing = true;
			else error = errorText(err, 'Не удалось загрузить сведения о ходе');
			loading = false;
		}
	}

	async function loadProject(): Promise<void> {
		projectLoading = true;
		projectError = '';
		try {
			const response = await getProjectInstructions(chat.id);
			project = {
				root: response.data.root,
				files: response.data.files.map((file) => ({
					file_id: file.file_id,
					path: file.path,
					present: file.present,
					can_create: file.can_create,
					size: file.size,
					mtime: file.mtime ?? null,
					digest: file.digest,
					reason: file.reason
				}))
			};
		} catch (err: unknown) {
			if (err instanceof ApiError && err.code === 'capability_missing') projectHidden = true;
			else if (err instanceof ApiError && err.code === 'machine_offline') projectError = 'Машина недоступна';
			else projectError = errorText(err, 'Не удалось прочитать инструкции проекта');
		} finally {
			projectLoading = false;
		}
	}

	async function openProject(file: { file_id: string; path: string }): Promise<void> {
		projectError = '';
		try {
			const response = await getProjectInstruction(chat.id, file.file_id);
			projectEditor = {
				fileId: file.file_id,
				title: file.path,
				path: response.data.path,
				initial: {
					content: response.data.content,
					digest: response.data.digest,
					present: response.data.present,
					truncated: response.data.truncated
				}
			};
		} catch (err: unknown) {
			projectError = errorText(err, 'Не удалось открыть файл');
		}
	}

	async function reloadProject(fileId: string): Promise<InstructionFile> {
		const response = await getProjectInstruction(chat.id, fileId);
		return {
			content: response.data.content,
			digest: response.data.digest,
			present: response.data.present,
			truncated: response.data.truncated
		};
	}

	async function saveProject(fileId: string, content: string, baseDigest: string): Promise<void> {
		await putProjectInstruction(chat.id, fileId, { base_digest: baseDigest, content });
	}

	function doneProject(): void {
		projectEditor = null;
		void loadProject();
	}

	onMount(() => {
		void loadRunInfo();
		void loadProject();

		// Listen for run_finished event to reload live
		const unsubscribe = chat.timeline?.entries ? () => {} : () => {};
		// We can also poll or observe chat events:
		const interval = setInterval(() => {
			if (info && !info.finished_at) {
				void loadRunInfo();
			}
		}, 1000);

		return () => {
			unsubscribe();
			clearInterval(interval);
		};
	});

	function formatThousands(n: number): string {
		if (n >= 1000) {
			const k = Math.round(n / 1000);
			return `${k} тыс.`;
		}
		return n.toLocaleString('ru-RU');
	}

	function formatTokens(n: number): string {
		return n.toLocaleString('ru-RU');
	}
</script>

<Sheet open title="Об ответе" {onclose}>
	<div class="info-sheet-body">
		{#if loading && !info}
			<p class="meta">Загрузка сведений…</p>
		{:else if missing}
			<p class="meta" data-role="info-missing">Сведения об этом ответе недоступны</p>
		{:else if error}
			<p class="error-msg">{error}</p>
		{:else if summary}
			{#if goBinding.account}
				<h3>Подписка OpenCode Go</h3>
				<div class="key-value-list" data-role="info-go">
					<div class="key-value">
						<span>Назначена</span>
						<strong data-go-account={goBinding.account}>{goBinding.account}</strong>
					</div>
					<div class="key-value">
						<span>Подтверждение воркера</span>
						<strong data-go-confirmed={goBinding.confirmed ? 'true' : 'false'}>{goBinding.confirmed ? 'получено' : 'ещё не получено'}</strong>
					</div>
				</div>
				<p class="meta">{GO_PINNED_NOTE}</p>
				<p class="meta">{GO_ISOLATION_NOTE}</p>
			{/if}
			{#if mcpServers.length}
				<h3>MCP-серверы</h3>
				<ul class="mcp-list">
					{#each mcpServers as server (server.name)}
						<li><span>{server.name}</span><span class="mcp-status" title={server.status}>{mcpStatus(server.status)}</span></li>
					{/each}
				</ul>
			{:else}
				<h3>MCP-серверы</h3>
				<p class="meta">CLI не сообщает список</p>
			{/if}

			<div class="info-header-meta">
				<p class="meta">
					{#if summary.pending}
						Ответ ещё поступает
					{:else}
						Ход завершён
					{/if}
				</p>
			</div>

			{#if summary.parts.length > 0}
				<h3>Модели по частям</h3>
				<table class="data-table">
					<thead>
						<tr>
							<th>Часть ответа</th>
							<th>Модель</th>
						</tr>
					</thead>
					<tbody>
						{#each summary.parts as part (part.title + part.model)}
							<tr>
								<td>
									{part.title}
									{#if part.sub}
										<span class="sub">{part.sub}</span>
									{/if}
								</td>
								<td><code>{part.model}</code></td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}

			<div class="section-heading">
				Токены
				{#if summary.tokens.some((t) => t.sub !== null)}
					<span class="meta">основной + субагент</span>
				{/if}
			</div>

			{#if summary.pending && summary.tokens.every((t) => t.main === 0 && (t.sub === null || t.sub === 0))}
				<p class="meta">Токены появятся после завершения хода.</p>
			{:else}
				<div class="key-value-list" data-role="tokens">
					{#each summary.tokens as token (token.label)}
						<div class="key-value">
							<span>{token.label}</span>
							<strong>
								{#if token.sub !== null}
									{formatTokens(token.main)} + {formatTokens(token.sub)}
								{:else}
									{formatTokens(token.main)}
								{/if}
							</strong>
						</div>
					{/each}
				</div>
			{/if}

			{#if summary.costs.length > 0}
				<div class="section-heading">Цена</div>
				<div class="key-value-list" data-role="run-costs">
					{#each summary.costs as cost, index (index)}
						<div class="key-value">
							<span>{cost.model}{#if cost.source}<span class="sub">{cost.source}</span>{/if}</span>
							<strong>{cost.money}</strong>
						</div>
					{/each}
				</div>
			{/if}

			<div class="rule"></div>

			{#if summary.duration}
				<div class="key-value">
					<span>Длительность</span>
					<strong>{summary.duration}</strong>
				</div>
			{/if}

			{#if summary.speed.length > 0}
				<div class="key-value speed" data-role="run-speed">
					<span>Скорость</span>
					<strong>
						{#each summary.speed as line (line)}<span class="speed-line">{line}</span>{/each}
					</strong>
				</div>
			{/if}

			{#if summary.context}
				<div class="key-value">
					<span>Контекст</span>
					{#if summary.context.window !== null}
						<strong>{formatThousands(summary.context.used)} из {formatThousands(summary.context.window)}</strong>
					{:else}
						<strong>{contextDetails(summary.context.used, null)}</strong>
					{/if}
				</div>
			{/if}

			{#if summary.limit}
				<div class="key-value">
					<span>Потрачено лимита</span>
					<strong>{summary.limit.text}</strong>
				</div>
				{#if summary.limit.note}
					<p class="meta">{summary.limit.note}</p>
				{/if}
			{/if}

			<ExportActions blocks={runBlocks} {dilContextOk} />
		{/if}

		{#if !projectHidden}
			<div class="rule"></div>
			{#if projectLoading}
				<p class="meta">Читаю инструкции проекта…</p>
			{:else if projectError}
				<p class="error-msg" role="alert">{projectError}</p>
			{:else if project}
				<div class="section-heading">Инструкции проекта</div>
				<p class="meta" data-role="project-root">{project.root}</p>
				<ul class="project-files">
					{#each project.files as file (file.file_id)}
						<li data-role="project-file">
							<span class="project-path">{file.path}</span>
							{#if file.present}
								<Button onclick={() => void openProject(file)}>Открыть</Button>
							{:else if file.can_create}
								<Button onclick={() => void openProject(file)}>Создать</Button>
							{:else if file.reason === 'symlink'}
								<span class="meta">ссылка</span>
							{:else}
								<span class="meta">нет</span>
							{/if}
						</li>
					{/each}
				</ul>
			{/if}
		{/if}
	</div>
</Sheet>

{#if projectEditor}
	<InstructionsEditor
		title={`Инструкция: ${projectEditor.title}`}
		path={projectEditor.path}
		initial={projectEditor.initial}
		reload={() => reloadProject(projectEditor!.fileId)}
		save={(content, baseDigest) => saveProject(projectEditor!.fileId, content, baseDigest)}
		onclose={() => (projectEditor = null)}
		ondone={doneProject}
	/>
{/if}

<style>
	.mcp-list { list-style: none; margin: 0 0 var(--s4); padding: 0; display: grid; gap: var(--s2); }
	.mcp-list li { display: flex; justify-content: space-between; gap: var(--s3); }
	.mcp-status { color: var(--muted); }
	.info-sheet-body {
		display: flex;
		flex-direction: column;
		gap: var(--s3);
		padding: var(--s2) 0;
	}
	.info-header-meta {
		margin-top: calc(-1 * var(--s2));
	}
	.meta {
		font-size: var(--fs-meta);
		color: var(--muted);
		margin: 0;
	}
	h3 {
		margin: var(--s2) 0 var(--s1);
		font-size: var(--fs-body);
		font-weight: var(--weight-semibold);
	}
	.section-heading {
		font-size: var(--fs-body);
		font-weight: var(--weight-semibold);
		margin-top: var(--s2);
		display: flex;
		align-items: baseline;
		gap: var(--s2);
	}
	.data-table {
		width: 100%;
		border-collapse: collapse;
		font-size: var(--fs-body);
	}
	.data-table th, .data-table td {
		text-align: left;
		padding: var(--s3) 0;
	}
	.data-table th {
		color: var(--muted);
		font-weight: normal;
		font-size: var(--fs-meta);
	}
	.sub {
		display: block;
		font-size: var(--fs-meta);
		color: var(--muted);
	}
	code {
		font-family: var(--font-mono);
		font-size: var(--fs-meta);
	}
	.key-value-list {
		display: flex;
		flex-direction: column;
		gap: var(--s2);
	}
	.key-value {
		display: flex;
		justify-content: space-between;
		align-items: baseline;
		font-size: var(--fs-body);
	}
	.key-value strong {
		font-variant-numeric: tabular-nums;
	}
	.speed {
		gap: var(--s3);
	}
	.speed strong {
		text-align: end;
	}
	.speed-line {
		display: block;
	}
	.rule {
		height: var(--s4);
	}
	.error-msg {
		color: var(--danger);
		font-size: var(--fs-meta);
	}
	.project-files {
		display: flex;
		flex-direction: column;
		gap: var(--s2);
		margin: 0;
		padding: 0;
		list-style: none;
	}
	.project-files li {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--s3);
	}
	.project-path {
		min-width: 0;
		overflow-wrap: anywhere;
		font-family: var(--font-mono);
		font-size: var(--fs-meta);
	}
</style>
