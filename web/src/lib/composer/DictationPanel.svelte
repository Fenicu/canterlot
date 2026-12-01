<script lang="ts">
  import { untrack } from 'svelte';
  import Button from '#lib/ui/Button.svelte';
  import { ticker } from '#lib/ticker.svelte.js';
  import type { DictationView } from '#lib/dictation/session.js';
  import { diffWords, type DiffWord } from '#lib/dictation/wordDiff.js';

  let {
    view,
    onfinish,
    oncancel,
    onpartial
  }: { view: DictationView; onfinish: () => void; oncancel: () => void; onpartial: () => void } = $props();

  const elapsed = $derived.by(() => {
    void ticker.now;
    return Math.max(0, Math.floor((ticker.now - view.startedAt) / 1000));
  });
  const clock = $derived(
    `${String(Math.floor(elapsed / 60)).padStart(2, '0')}:${String(elapsed % 60).padStart(2, '0')}`
  );
  const bars = $derived(view.level <= 0.01 ? 0 : Math.min(5, Math.ceil(view.level * 5)));
  const hasText = $derived(Boolean(view.committed || view.tentative));

  let words = $state<DiffWord[]>([]);
  // Отметка ставится один раз на новый id: следующее обновление текста не перезапускает анимацию.
  let marks = $state<Record<number, { kind: 'new' | 'revised'; order: number }>>({});
  let nextWordId = 1;
  // Уровень звука приходит каждый кадр: при том же тексте панель не пересобирает слова.
  let lastSnapshot = '';
  $effect(() => {
    const snapshot = `${view.startedAt}\u0000${view.committed}\u0000${view.tentative}`;
    if (snapshot === lastSnapshot) return;
    lastSnapshot = snapshot;
    untrack(() => {
      const next = diffWords(words, view.committed, view.tentative, () => nextWordId++);
      if (next === words) return;
      const known = new Set(words.map((word) => word.id));
      const nextMarks: typeof marks = {};
      let order = 0;
      for (const word of next) {
        const mark = known.has(word.id)
          ? marks[word.id]
          : word.state === 'revised'
            ? { kind: 'revised' as const, order: 0 }
            : { kind: 'new' as const, order: order++ };
        if (mark) nextMarks[word.id] = mark;
      }
      words = next;
      marks = nextMarks;
    });
  });
  const placeholder = $derived(
    view.phase === 'starting'
      ? 'Разрешите доступ к микрофону'
      : view.phase === 'loading'
        ? 'Звук уже записывается'
        : view.phase === 'listening'
          ? 'Говорите'
          : ''
  );
  const levelLabel = $derived(`Уровень входа: ${bars} из 5`);

  let transcript = $state<HTMLDivElement | null>(null);
  // Пока владелец не ушёл вверх, поле держится за хвостом: новые слова видны без прокрутки.
  let follow = $state(true);
  function trackFollow(): void {
    const el = transcript;
    if (!el) return;
    follow = el.scrollHeight - el.scrollTop - el.clientHeight < 4;
  }
  $effect(() => {
    void view.committed;
    void view.tentative;
    const el = transcript;
    if (!el || !follow) return;
    el.scrollTop = el.scrollHeight;
  });
</script>

<div class="dictation" data-dictation data-phase={view.phase} role="group" aria-label="Диктовка">
  <div class="head">
    <p class="state" role="status" aria-live="polite" data-dictation-state>{view.message}</p>
    <p class="timer" data-dictation-timer aria-label={`Длительность записи ${clock}`}>{clock}</p>
    <span class="level" role="img" data-dictation-level data-level={bars} aria-label={levelLabel}>
      {#each [1, 2, 3, 4, 5] as bar (bar)}
        <span class="bar" class:on={bars >= bar}></span>
      {/each}
    </span>
  </div>
  <div class="transcript" data-dictation-transcript aria-label="Распознанный текст" bind:this={transcript} onscroll={trackFollow}>
    {#if hasText}
      <span class="text">{#each words as word, index (word.id)}<span class="word" class:new={marks[word.id]?.kind === 'new'} class:revised={marks[word.id]?.kind === 'revised'} class:tentative={!word.committed} data-word-state={marks[word.id]?.kind ?? 'same'} style:--word-index={marks[word.id]?.order ?? 0}>{word.text}</span>{index < words.length - 1 ? ' ' : ''}{/each}</span>
    {:else}
      <span class="placeholder">{placeholder}</span>
    {/if}
  </div>
  {#if view.mode === 'cpu' && view.phase === 'listening'}
    <p class="note" data-dictation-slow-mode>Текст появляется после пауз</p>
  {/if}
  <div class="actions">
    {#if view.phase === 'review'}
      <Button variant="text" onclick={oncancel}>Отмена</Button>
      <Button variant="primary" onclick={onpartial}>Вставить что есть (неполно)</Button>
    {:else if view.phase === 'finishing'}
      <Button variant="text" onclick={oncancel}>Отмена</Button>
    {:else}
      <Button variant="text" onclick={oncancel}>Отмена</Button>
      <Button variant="primary" onclick={onfinish}>Готово</Button>
    {/if}
  </div>
</div>

<style>
  .dictation {
    grid-area: 1 / 1 / -1 / -1;
    display: flex;
    flex-direction: column;
    gap: var(--s4);
    min-width: 0;
    min-height: calc(var(--target) * 2);
    padding: var(--s5) var(--s5) var(--s3);
  }
  .head { display: flex; align-items: center; gap: var(--s5); min-width: 0; }
  .state { flex: 1; min-width: 0; margin: var(--s0); color: var(--secondary); font-size: var(--fs-meta); }
  .timer { margin: var(--s0); color: var(--muted); font-size: var(--fs-meta); font-variant-numeric: tabular-nums; }
  .level { display: inline-flex; align-items: flex-end; gap: var(--s1); height: var(--s8); }
  .bar { width: var(--s2); height: var(--s2); border-radius: var(--radius-round); background: var(--control-line); transition: height var(--duration-fast) var(--ease), background var(--duration-fast) var(--ease); }
  .bar:nth-child(2) { height: var(--s3); }
  .bar:nth-child(3) { height: var(--s4); }
  .bar:nth-child(4) { height: var(--s5); }
  .bar:nth-child(5) { height: var(--s6); }
  .bar.on { background: var(--accent); }
  .transcript {
    min-height: calc(var(--fs-input) * var(--lh-body) * 2 + var(--s4) * 2);
    max-height: calc(var(--fs-input) * var(--lh-body) * 5 + var(--s4) * 2);
    overflow: auto;
    padding: var(--s4) var(--s5);
    border-radius: var(--radius);
    background: var(--raised);
    color: var(--text);
    font-size: var(--fs-input);
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }
  .text { color: var(--text); }
  /* Новое слово один раз вспыхивает акцентом и гаснет до своего цвета; правка только теплится. */
  .word { --word-ink: var(--text); --word-index: 0; color: var(--word-ink); }
  .word.tentative { --word-ink: var(--secondary); }
  .word.new {
    animation:
      dictation-word-fade var(--duration-dictation-word) var(--ease) both,
      dictation-word-tint var(--duration-dictation-tint) var(--ease) both;
    animation-delay: calc(var(--word-index) * var(--duration-dictation-stagger));
  }
  .word.revised { animation: dictation-word-tint var(--duration-dictation-tint) var(--ease) both; }
  @keyframes dictation-word-fade { from { opacity: 0; } }
  @keyframes dictation-word-tint { from { color: var(--accent); } to { color: var(--word-ink); } }
  .placeholder { color: var(--muted); }
  .note { margin: var(--s0) var(--s5); color: var(--muted); font-size: var(--fs-sm); }
  .actions { display: flex; flex-wrap: wrap; align-items: center; justify-content: flex-end; gap: var(--s4); }
  .actions :global(button) { flex: 0 0 auto; }
</style>
