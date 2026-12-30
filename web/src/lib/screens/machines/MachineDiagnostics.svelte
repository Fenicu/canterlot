<script lang="ts">
	import Button from '#lib/ui/Button.svelte';
	import { fmt } from '#lib/format/ru.js';
	import {
		ageLabel,
		availabilityLabel,
		capabilityText,
		certaintyLabel,
		checkReasonText,
		checkStatusLabel,
		checkTitle,
		componentStatusLabel,
		eventTitle,
		inferenceLabel,
		journalStateLabel,
		liveAge,
		livePresenceLabel,
		loadMachineDiagnostics,
		metricsStateLabel,
		sourceLabel,
		type MachineDiagnosticsView
	} from './diagnostics.js';

	let { machineId, now }: { machineId: string; now: number } = $props();
	let view = $state<MachineDiagnosticsView | null>(null);
	let loading = $state(false);
	let loadingMore = $state(false);
	let error = $state('');
	let requestVersion = 0;
	let controller: AbortController | null = null;

	async function load(reset: boolean) {
		requestVersion += 1;
		const version = requestVersion;
		controller?.abort();
		const current = new AbortController();
		controller = current;
		if (reset) {
			loading = true;
			error = '';
		} else {
			loadingMore = true;
		}
		try {
			const cursor = reset ? undefined : (view?.chronology.next_cursor ?? undefined);
			const page = await loadMachineDiagnostics(machineId, { limit: 20, cursor }, current.signal);
			if (version !== requestVersion) return;
			if (reset || !view) {
				view = page;
			} else {
				view = {
					...page,
					chronology: {
						...page.chronology,
						items: [...view.chronology.items, ...page.chronology.items]
					}
				};
			}
		} catch {
			if (version !== requestVersion) return;
			error = reset
				? 'Не удалось загрузить диагностику. Повторите при восстановлении связи'
				: 'Не удалось загрузить продолжение. Повторите.';
		} finally {
			if (version === requestVersion) {
				loading = false;
				loadingMore = false;
			}
		}
	}

	function loadMore() {
		if (loadingMore || !view?.chronology.next_cursor) return;
		void load(false);
	}

	function when(value: string | null): string {
		if (!value) return 'неизвестно';
		const parsed = Date.parse(value);
		return Number.isFinite(parsed) ? fmt.messageTime(parsed, now) : 'неизвестно';
	}

	$effect(() => {
		void machineId;
		view = null;
		error = '';
		void load(true);
		return () => controller?.abort();
	});
</script>

<section class="diagnostics" data-machine-diagnostics aria-labelledby="machine-diagnostics-title">
	<div class="head">
		<h3 id="machine-diagnostics-title">Диагностика машины</h3>
		{#if loading}
			<Button disabled reason="Загружаю диагностику…">Обновить</Button>
		{:else}
			<Button onclick={() => void load(true)}>Обновить</Button>
		{/if}
	</div>
	{#if loading && !view}
		<p class="note">Загружаю диагностику…</p>
	{:else if !view && error}
		<p class="error" role="alert">{error}</p>
		<Button onclick={() => void load(true)}>Повторить</Button>
	{:else if view}
		{#if error}
			<p class="error" role="alert">{error}</p>
			<Button onclick={() => void load(true)}>Повторить</Button>
		{/if}
		<div class="facts" data-diagnostics-summary>
			<p>Состояние: {availabilityLabel(view.connection.availability)} · живое соединение: {livePresenceLabel(view.connection.live_presence)}</p>
			<p>Версия хаба {view.versions.hub} · версия воркера {view.versions.worker.value ?? 'неизвестно'} ({view.versions.worker.source === 'none' ? 'нет отчёта' : 'отчёт воркера'})</p>
			<p data-diagnostics-capabilities>Возможности: {capabilityText(view.capabilities)}</p>
			{#if view.versions.components.length}
				<ul class="plain" aria-label="Компоненты машины">
					{#each view.versions.components as component (component.id)}
						<li>{component.id}: {componentStatusLabel(component.status)}{#if component.installed_version} · {component.installed_version}{/if}</li>
					{/each}
				</ul>
			{/if}
			<p data-diagnostics-heartbeat>{view.heartbeat.age_ms === null ? 'Неизвестно: сигнал не наблюдался' : `Последний сигнал: ${ageLabel(liveAge(view.heartbeat.age_ms, view.generated_at, now))}`}</p>
			<p data-diagnostics-metrics>Метрики: {metricsStateLabel(view.metrics.state)} · наблюдение {ageLabel(liveAge(view.metrics.observed_age_ms, view.generated_at, now))} · получение {ageLabel(liveAge(view.metrics.received_age_ms, view.generated_at, now))}</p>
		</div>

		<h4>Связь и журналы</h4>
		<div class="facts" data-diagnostics-connection>
			<p>Наблюдалось подключений: {view.connection.observed_opens} · закрытий: {view.connection.observed_closes} · потеряно покрытие: {view.connection.coverage_lost}</p>
			<p>Последний наблюдавшийся обрыв: {when(view.connection.last_observed_disconnect_at)}</p>
			<p>Журнал команд: {journalStateLabel(view.journals.cj.state)} · подтверждено записей: {view.journals.cj.committed_seq ?? 'неизвестно'} · задержка: неизвестно</p>
			<p>Журналы сессий: открыто {view.journals.sessions.open} · закрыто {view.journals.sessions.closed} · отброшено {view.journals.sessions.discarded}</p>
			<p>Потеряно наблюдений: всего {view.sync.lost_total} · в текущем поколении {view.sync.lost_current} · пропусков: {view.sync.gap_occurrences ?? 0}</p>
			{#if view.journals.stops.length}
				<ul class="plain" aria-label="Остановы журналов">
					{#each view.journals.stops as stop, index (index)}
						<li>{stop.journal === 'cj' ? 'журнал команд' : 'журнал сессии'}: {eventTitle(stop.reason)} · {when(stop.stopped_at)}</li>
					{/each}
				</ul>
			{/if}
		</div>

		{#if view.excerpts.length}
			<h4>Безопасные выдержки</h4>
			<ul class="plain" data-diagnostics-excerpts>
				{#each view.excerpts as excerpt (excerpt.code)}
					<li>{eventTitle(excerpt.code)} · {excerpt.occurrences}{#if excerpt.late_occurrences > 0} (поздних {excerpt.late_occurrences}){/if}</li>
				{/each}
			</ul>
		{/if}

		<h4>Хронология</h4>
		<ol class="timeline" data-diagnostics-timeline>
			{#each view.chronology.items as item, index (index)}
				<li data-diagnostics-event>
					<strong>{eventTitle(item.code, item.reason)}</strong>
					<span class="meta">{certaintyLabel(item.certainty)} · {sourceLabel(item.source)}</span>
					<span class="meta">наблюдение: {when(item.observed_at)} · получено: {when(item.received_at)}</span>
					{#if item.occurrences !== null}<span class="meta">наблюдений: {item.occurrences}</span>{/if}
					{#if item.late}<span class="meta">поздний пакет</span>{/if}
					{#if item.inference}<span class="meta">{inferenceLabel(item.inference)}</span>{/if}
				</li>
			{/each}
		</ol>
		{#if view.chronology.next_cursor}
			{#if loadingMore}
				<Button disabled reason="Загружаю продолжение…">Показать ещё</Button>
			{:else}
				<Button onclick={loadMore}>Показать ещё</Button>
			{/if}
		{/if}

		<h4>Применимость конфигурации</h4>
		<p class="note">По сохранённым данным хаба. Файлы конфигурации не читаются, изменения не вносятся.</p>
		<div class="checks" data-diagnostics-configuration>
			{#each view.configuration.checks as check (check.check)}
				<div class="check">
					<strong>{checkTitle(check.check)}</strong> — {checkStatusLabel(check.status)}
					<span class="meta">{checkReasonText(check.status, check.reason)}</span>
					{#if check.missing.length}<span class="meta">не хватает: {check.missing.join(', ')}</span>{/if}
				</div>
			{/each}
			{#if view.configuration.harnesses.length}
				<ul class="plain" aria-label="Компоненты конфигурации">
					{#each view.configuration.harnesses as harness (harness.harness)}
						<li>{harness.harness}: {checkStatusLabel(harness.status)} · {checkReasonText(harness.status, harness.reason)}{#if harness.installed_version} · {harness.installed_version}{/if}</li>
					{/each}
				</ul>
			{/if}
		</div>
	{/if}
</section>

<style>
	.diagnostics {
		margin-block: var(--s6);
		padding: var(--s5) var(--s6);
		border-radius: var(--radius-card);
		background: var(--surface);
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.head {
		display: flex;
		flex-wrap: wrap;
		gap: var(--s4);
		align-items: center;
		justify-content: space-between;
	}
	h3, h4 { margin: 0; font-size: var(--fs-body); font-weight: var(--weight-medium); }
	h4 { margin-top: var(--s5); margin-bottom: var(--s2); }
	.facts p { margin: var(--s2) 0; }
	.meta { display: block; color: var(--muted); font-size: var(--fs-meta); }
	.note { color: var(--muted); font-size: var(--fs-meta); }
	.error { color: var(--danger); }
	.plain { list-style: none; margin: var(--s2) 0 0; padding: 0; }
	.plain li { padding-block: var(--s1); }
	.timeline { margin: var(--s2) 0 0; padding-left: var(--s5); }
	.timeline li { padding-block: var(--s2); min-width: 0; }
	.checks { display: flex; flex-direction: column; gap: var(--s2); }
	.check { min-width: 0; }
</style>
