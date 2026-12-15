<script lang="ts">
	import type { CompactionModel } from '#lib/stores/timeline.js';
	import { prefersReducedMotion } from '#lib/motion.js';
	import { motionInView } from '#lib/ui/in-view.js';
	import { onMotionStop } from '#lib/ui/motion-stop.js';
	import {
		compactionLine,
		compactionRunningLine,
		formatCompactionDuration,
		liveCompactionDuration,
		terminalCompactionDuration
	} from '#lib/timeline/compaction.js';

	// Время приходит общим маятником приложения; отдельного таймера у строки нет.
	let { compaction, now = Date.now() }: { compaction: CompactionModel; now?: number } = $props();
	// Лента может передать тот же итог новым объектом во время оседания.
	// У движения только два входа из модели: эпизод и его исход.
	const episode = $derived(compaction.id);
	const outcome = $derived(compaction.ok);
	const running = $derived(outcome === null);
	const elapsedMs = $derived(
		running
			? liveCompactionDuration(compaction.createdAt, now)
			: terminalCompactionDuration(compaction.createdAt, compaction.finishedAt)
	);
	const duration = $derived(elapsedMs === null ? null : formatCompactionDuration(elapsedMs));
	const timerSeparator = ' · ';
	const text = $derived(
		running
			? compactionRunningLine()
			: compactionLine({ trigger: compaction.trigger, ok: compaction.ok, pre_tokens: compaction.preTokens })
	);

	// Оседает только тот абзац, который был виден до успешного конца этого же сжатия.
	let fold = $state<HTMLSpanElement>();
	let watched: string | undefined;
	let settling = $state(false);
	$effect.pre(() => {
		const success = watched === episode && outcome === true;
		watched = running ? episode : undefined;
		settling = success && !document.hidden && !prefersReducedMotion()
			&& !!fold?.hasAttribute('data-in-view') && !fold.closest('[data-stale]');
	});
	$effect(() => {
		if (settling) return onMotionStop(() => { settling = false; });
	});
</script>

<p
	class="compact"
	data-running={running ? 'true' : undefined}
	data-settling={settling ? 'true' : undefined}
	data-failed={compaction.ok === false ? 'true' : undefined}
>
	{#if running || settling}
		<span
			bind:this={fold}
			use:motionInView
			class="fold"
			aria-hidden="true"
			onanimationend={(event) => {
				if (event.animationName.endsWith('compact-settle-fold')) settling = false;
			}}
		><i></i><i></i><i></i></span>
	{/if}
	<span class="text">{text}{#if duration}<span class="timer">{timerSeparator}{duration}</span>{/if}</span>
</p>

<style>
	.compact {
		position: relative;
		display: flex;
		align-items: center;
		gap: var(--s3);
		margin: 0;
		padding-inline: var(--s6);
		color: var(--muted);
		font-size: var(--fs-sm);
	}
	.compact[data-failed='true'] {
		color: var(--danger);
	}
	.text {
		min-width: 0;
		font-variant-numeric: tabular-nums;
		overflow-wrap: break-word;
	}
	.timer {
		white-space: nowrap;
		font-variant-numeric: tabular-nums;
	}

	/* Строки по очереди подбираются к середине, как края листа к сгибу. */
	.fold {
		position: relative;
		flex: none;
		width: var(--compact-fold-width);
		height: var(--compact-fold-height);
		color: var(--accent-link);
		pointer-events: none;
	}
	.fold i {
		position: absolute;
		left: 0;
		width: 100%;
		height: var(--compact-fold-line);
		border-radius: var(--radius-pill);
		background: currentColor;
		transform: var(--rest, none);
		animation: compact-fold var(--duration-compact-fold) var(--ease-compact-fold) infinite;
		animation-play-state: var(--loop-state, running);
	}
	.fold i:nth-child(1) {
		top: 0;
		--fold-y: var(--s2);
		--tilt: 10deg;
	}
	.fold i:nth-child(2) {
		inset: 0;
		margin: auto;
		width: var(--s4);
		height: var(--s4);
		border-radius: var(--s1);
		--rest: translateX(-18%) rotate(0deg) scale(1.64, .25);
		animation-name: compact-crease;
	}
	.fold i:nth-child(3) {
		bottom: 0;
		--fold-y: calc(-1 * var(--s2));
		--tilt: -10deg;
		--rest: translateX(-20%) scaleX(.6);
		animation-delay: calc(var(--duration-compact-fold) * .065);
	}
	@keyframes compact-fold {
		14%, 88% { transform: var(--rest, none); }
		30% { transform: translateY(calc(var(--fold-y) * .3)) rotate(var(--tilt)) scaleX(.84); }
		49%, 59% { transform: translateY(var(--fold-y)) scaleX(.28); opacity: 0; }
		74% { transform: translateY(calc(var(--fold-y) * .2)) scaleX(.72); }
	}
	@keyframes compact-crease {
		16%, 92% { transform: var(--rest); }
		38% { transform: translateX(0) rotate(0deg) scale(1.32, .25); }
		55%, 64% { transform: translateX(0) rotate(45deg) scale(.92); }
		80% { transform: translateX(0) rotate(0deg) scale(1.78, .25); }
	}
	.fold:not(:global([data-in-view])) i { animation-play-state: paused; }
	:global([data-stale]) .fold { color: var(--muted); }
	:global([data-stale]) .fold i { animation: none; }

	/* Замораживаем текущую складку, не возвращая её к первому кадру. Итог уже в потоке:
	   его переносы и высота окончательны, даже когда подпись в две строки. */
	.compact[data-settling] .fold {
		position: absolute;
		left: var(--s6);
		top: calc((var(--fs-sm) * var(--lh-body) - var(--compact-fold-height)) / 2);
		opacity: 0;
		animation: compact-settle-fold var(--duration-compact-settle) var(--ease-ink) backwards;
	}
	.compact[data-settling] .fold i { animation-play-state: paused; }
	.compact[data-settling] .text {
		animation: compact-settle-text var(--duration-compact-settle) var(--ease-ink) backwards;
	}
	@keyframes compact-settle-fold {
		from { opacity: 1; }
		38% { transform: scale(.65, .38); opacity: 1; }
		76%, to { transform: translateX(-50%) scale(.12, .24); opacity: 0; }
	}
	@keyframes compact-settle-text {
		0%, 23% { transform: translateX(calc(var(--compact-fold-width) + var(--s3))); }
		to { transform: none; }
	}
</style>
