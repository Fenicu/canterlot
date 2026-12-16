<script lang="ts">
  import type { Snippet } from 'svelte';

  let { children, group, question }: {
    children: Snippet;
    group: string;
    question: boolean;
  } = $props();

  const id = $props.id();
  let cards: HTMLDivElement;
  let reading = $state(false);
  let tight = $state(false);
  let canFold = $state(false);

  // Считаем место до закреплённых действий в самой карточке, уже после раскладки
  // редактора, очереди и ленты. Начало команды измеряем независимо от прокрутки.
  function needsReview(card: HTMLElement, actions: HTMLElement) {
    const room = card.clientHeight - actions.offsetHeight;
    const command = card.querySelector<HTMLElement>('.permission-card .command-block');
    if (!command) return room < actions.offsetHeight && card.scrollHeight > card.clientHeight;
    const start = command.getBoundingClientRect().top - card.getBoundingClientRect().top + card.scrollTop;
    return room < start + Math.min(command.offsetHeight, actions.offsetHeight);
  }

  $effect(() => {
    // Новый запрос не должен унаследовать свёрнутое состояние предыдущего.
    void group;
    reading = false;
    tight = false;
    canFold = false;
  });

  $effect(() => {
    void group;
    if (reading || tight) return;
    const roots = [...cards.querySelectorAll<HTMLElement>(':scope > .card-root')];
    const observer = new ResizeObserver(() => {
      for (const card of roots) {
        const actions = card.querySelector<HTMLElement>('.permission-card .actions, .question-card .actions');
        if (!actions || !actions.offsetHeight) continue;
        if (needsReview(card, actions)) {
          // Пока владелец отвечает с клавиатуры, не убираем из-под него поле.
          // В остальных случаях до явного открытия не показываем кнопок решения.
          tight = true;
          reading = !cards.contains(document.activeElement);
          return;
        }
        // В альбомной раскладке не отнимаем строку у первых двух вариантов.
        if (question && card.clientHeight >= actions.offsetHeight * 5) canFold = true;
      }
    });
    for (const card of roots) {
      observer.observe(card);
      for (const part of card.querySelectorAll('.actions, .command-block, .description, .card-head')) {
        observer.observe(part);
      }
    }
    return () => observer.disconnect();
  });

  function toggleReading(event: MouseEvent & { currentTarget: HTMLButtonElement }) {
    event.currentTarget.focus({ preventScroll: true });
    reading = !reading;
  }
</script>

<div class="request-dock" data-review={tight && !reading ? '' : undefined}>
  {#if tight || canFold}
    <button
      type="button"
      aria-expanded={!reading}
      aria-controls={id}
      class:urgent={reading}
      onclick={toggleReading}
    >
      {reading ? (question ? 'Вопрос · Вернуться к ответу' : 'Проверить запрос') : 'К переписке'}
    </button>
  {/if}
  <!-- Поля остаются смонтированы: выбор, свой ответ и прокрутка не теряются. -->
  <div bind:this={cards} {id} class="request-cards-slot" hidden={reading}>
    {@render children()}
  </div>
</div>

<style>
  .request-dock {
    display: flex;
    flex-direction: column;
    flex: 0 1 auto;
    min-height: 0;
    max-height: var(--request-card-max);
    padding: var(--s3) var(--gutter);
    gap: var(--s3);
    box-sizing: border-box;
  }
  .request-dock:has(> button) {
    min-height: calc(var(--target) + var(--s3) * 2);
  }
  .request-dock[data-review] {
    flex: 1 1 auto;
    max-height: none;
  }
  button {
    flex: none;
    min-height: var(--target);
    padding: var(--s2) var(--s6);
    border-radius: var(--radius-card);
    color: var(--accent-link);
    background: var(--surface);
    font-size: var(--fs-meta);
    font-weight: var(--weight-medium);
  }
  button.urgent {
    background: var(--warning-soft);
    color: var(--warning);
    font-weight: var(--weight-semibold);
  }
  button:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  .request-cards-slot:not([hidden]) {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-height: 0;
  }
  /* Даже при очень малой высоте кнопки не должны заслонять команду:
     в режиме проверки они идут за ней в общей прокрутке. */
  [data-review] .request-cards-slot :global(.permission-card .actions[data-sticky]) {
    position: static;
  }
  [data-review] .request-cards-slot :global(.permission-card .actions[data-sticky]::before) {
    display: none;
  }

  /* Для нескольких запросов остаётся общая прокрутка между карточками. */
  .request-cards-slot:global(:has(> :nth-child(2))) {
    overflow-x: hidden;
    overflow-y: auto;
    overscroll-behavior: contain;
  }
  .request-cards-slot:global(:has(> :nth-child(2))) > :global(.card-root) {
    min-height: min(calc(var(--s15) * 4), 100%);
    overscroll-behavior-y: auto;
  }
</style>
