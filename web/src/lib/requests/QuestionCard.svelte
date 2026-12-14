<script lang="ts">
  import type { RequestItem } from '#lib/stores/requests.svelte.js';
  import type { DecisionBody } from '#lib/api/client.js';
  import { waitFactsFromRequest, waitHeadText, waitIsLong } from './waitCopy';
  import TruncatedNote from './TruncatedNote.svelte';

  type QuestionOption = {
    label: string;
    description?: string;
  };

  type QuestionDef = {
    id: string;
    text: string;
    header?: string;
    notice?: string;
    options?: Array<string | QuestionOption>;
    multi_select?: boolean;
    allow_custom?: boolean;
    is_other?: boolean;
    is_secret?: boolean;
  };

  let {
    request,
    onDecision,
    disabled = false,
    readonly = false,
    now = Date.now()
  }: {
    request: RequestItem;
    onDecision: (d: DecisionBody) => Promise<void>;
    disabled?: boolean;
    /** Решённый вопрос в ленте: история, а не форма. */
    readonly?: boolean;
    /** Общие часы приложения: возраст ожидания меняется без своего таймера. */
    now?: number;
  } = $props();

  const uid = $props.id();
  // Секрет прячет CSS в текстовом поле: поле пароля Chrome предложил бы сохранить в менеджер паролей
  // (с синхронизацией в аккаунт) и подставлял бы туда сохранённое. Без CSS-маски остаётся поле пароля.
  const textSecurity =
    typeof CSS !== 'undefined' && typeof CSS.supports === 'function' && CSS.supports('-webkit-text-security', 'disc');
  let formEl: HTMLFormElement | undefined = $state();
  let selectedSingle = $state<Record<string, string>>({});
  let selectedMulti = $state<Record<string, string[]>>({});
  let customValues = $state<Record<string, string>>({});
  let submitting = $state(false);

  $effect(() => {
    if (request.winnerDecision && typeof request.winnerDecision === 'object') {
      const winner = request.winnerDecision as Record<string, unknown>;
      const answers = (winner.answers ?? winner) as Record<string, unknown> | undefined;
      if (answers && typeof answers === 'object') {
        for (const [qid, ans] of Object.entries(answers)) {
          if (Array.isArray(ans)) {
            selectedMulti[qid] = ans.map(String);
          } else if (ans !== null && ans !== undefined) {
            selectedSingle[qid] = String(ans);
          }
        }
      }
    }
  });

  function normalizeQuestions(raw: unknown): QuestionDef[] {
    if (!raw || typeof raw !== 'object') return [];
    const rec = raw as Record<string, unknown>;
    const list = Array.isArray(rec.questions)
      ? rec.questions
      : rec.payload && typeof rec.payload === 'object' && Array.isArray((rec.payload as Record<string, unknown>).questions)
        ? (rec.payload as Record<string, unknown>).questions
        : null;

    if (Array.isArray(list)) {
      return list.slice(0, 4).map((q, idx) => {
        const qRec = q && typeof q === 'object' ? (q as Record<string, unknown>) : {};
        return {
          id: String(qRec.id ?? `q${idx}`),
          text: String(qRec.text ?? qRec.question ?? ''),
          header: qRec.header ? String(qRec.header) : undefined,
          notice: qRec.notice ? String(qRec.notice) : undefined,
          options: Array.isArray(qRec.options) ? (qRec.options as Array<string | QuestionOption>) : undefined,
          multi_select: Boolean(qRec.multi_select ?? qRec.multiSelect),
          allow_custom: Boolean(qRec.allow_custom ?? qRec.is_other ?? qRec.allowCustom ?? qRec.isOther),
          is_other: Boolean(qRec.is_other ?? qRec.isOther),
          is_secret: Boolean(qRec.is_secret ?? qRec.isSecret)
        };
      });
    }

    if (rec.text || rec.question) {
      return [
        {
          id: String(rec.id ?? 'q0'),
          text: String(rec.text ?? rec.question ?? ''),
          header: rec.header ? String(rec.header) : undefined,
          notice: rec.notice ? String(rec.notice) : undefined,
          options: Array.isArray(rec.options) ? (rec.options as Array<string | QuestionOption>) : undefined,
          multi_select: Boolean(rec.multi_select ?? rec.multiSelect),
          allow_custom: Boolean(rec.allow_custom ?? rec.is_other ?? rec.allowCustom ?? rec.isOther),
          is_other: Boolean(rec.is_other ?? rec.isOther),
          is_secret: Boolean(rec.is_secret ?? rec.isSecret)
        }
      ];
    }

    return [];
  }

  const questions = $derived(normalizeQuestions(request.payload));
  const isDisabled = $derived(disabled || request.state !== 'open' || submitting);
  const facts = $derived(
    waitFactsFromRequest('question', request.payload, request.createdAt)
  );
  const head = $derived(waitHeadText(facts, now));
  const headLong = $derived(waitIsLong(facts, now));

  function answerOf(q: QuestionDef): string | string[] {
    const raw = customValues[q.id] ?? '';
    // Секрет уходит как введён: пробелы могут быть его частью.
    const custom = raw.trim() ? (q.is_secret ? raw : raw.trim()) : '';
    if (q.multi_select) {
      const picked = selectedMulti[q.id] ?? [];
      return custom && !picked.includes(custom) ? [...picked, custom] : [...picked];
    }
    return custom || selectedSingle[q.id] || '';
  }

  // Хаб отклоняет пустой ответ: «Ответить» доступна, только когда на каждый вопрос есть ответ.
  const complete = $derived(
    questions.length > 0 && questions.every((q) => answerOf(q).length > 0)
  );

  function disableIf(node: HTMLButtonElement, val: boolean) {
    node.disabled = val;
    return {
      update(v: boolean) {
        node.disabled = v;
      }
    };
  }

  function getOptionLabel(opt: string | QuestionOption): string {
    if (typeof opt === 'string') return opt;
    return opt.label ?? '';
  }

  function getOptionDesc(opt: string | QuestionOption): string | undefined {
    if (typeof opt === 'string') return undefined;
    return opt.description;
  }

  function toggleOption(q: QuestionDef, label: string) {
    if (isDisabled) return;
    if (q.multi_select) {
      const cur = selectedMulti[q.id] ?? [];
      if (cur.includes(label)) {
        selectedMulti[q.id] = cur.filter((x) => x !== label);
      } else {
        selectedMulti[q.id] = [...cur, label];
      }
    } else {
      selectedSingle[q.id] = label;
      customValues[q.id] = '';
    }
  }

  // Клавиатура сжимает видимую область: поле «Свой ответ» остаётся над закреплённой кнопкой.
  function keepInputInView(node: HTMLElement) {
    let frame = 0;
    const reveal = () => {
      const active = document.activeElement;
      if (!(active instanceof HTMLElement) || !node.contains(active)) return;
      if (!active.matches('input[data-custom="true"]')) return;
      active.scrollIntoView({ block: 'nearest' });
    };
    const schedule = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(reveal);
    };
    node.addEventListener('focusin', schedule);
    window.addEventListener('resize', schedule);
    window.visualViewport?.addEventListener('resize', schedule);
    return {
      destroy() {
        cancelAnimationFrame(frame);
        node.removeEventListener('focusin', schedule);
        window.removeEventListener('resize', schedule);
        window.visualViewport?.removeEventListener('resize', schedule);
      }
    };
  }

  function bindCustomInput(node: HTMLInputElement, qId: string) {
    const onInput = () => {
      customValues[qId] = node.value;
      const q = questions.find((item) => item.id === qId);
      if (!q?.multi_select && node.value.trim()) {
        delete selectedSingle[qId];
      }
    };
    node.addEventListener('input', onInput);
    node.addEventListener('change', onInput);
    return {
      destroy() {
        node.removeEventListener('input', onInput);
        node.removeEventListener('change', onInput);
      }
    };
  }

  // Короткий экран (телефон боком, клавиатура): шапка, заголовок и подсказка не помещаются
  // вместе с двумя вариантами над закреплённой «Ответить». Карточка сразу прокручивается
  // к вариантам: текст вопроса уезжает вверх, а ответ остаётся на виду и под пальцем.
  function revealOptions(node: HTMLElement) {
    let frame = requestAnimationFrame(() => {
      // В jsdom media-query нет: проверка не должна падать вне браузера.
      if (!window.matchMedia?.('(max-height: 30rem)').matches) return;
      const scroller = node.closest<HTMLElement>('.card-root');
      const actions = scroller?.querySelector<HTMLElement>('.actions');
      const options = [...node.querySelectorAll<HTMLElement>('[data-option]')].slice(0, 2);
      if (!scroller || !actions || options.length < 2) return;
      const limit = actions.getBoundingClientRect().top;
      if (options.every((option) => option.getBoundingClientRect().bottom <= limit + 1)) return;
      const pad = Number.parseFloat(getComputedStyle(scroller).paddingTop) || 0;
      scroller.scrollTo({
        top: scroller.scrollTop + options[0]!.getBoundingClientRect().top - scroller.getBoundingClientRect().top - pad
      });
    });
    return {
      destroy() {
        cancelAnimationFrame(frame);
      }
    };
  }

  async function handleSubmit(e: MouseEvent | SubmitEvent) {
    e.preventDefault();
    if (isDisabled || submitting) return;

    if (formEl) {
      const inputs = formEl.querySelectorAll<HTMLInputElement>('input[data-custom="true"]');
      for (const input of inputs) {
        const sec = input.closest<HTMLElement>('[data-question]');
        const qId = sec?.getAttribute('data-question');
        if (qId && input.value) {
          customValues[qId] = input.value;
        }
      }
    }

    if (!complete) return;
    const answers: Record<string, string | string[]> = {};
    for (const q of questions) answers[q.id] = answerOf(q);
    submitting = true;
    try {
      await onDecision({
        kind: 'question',
        answers
      });
    } finally {
      submitting = false;
    }
  }
</script>

{#snippet answered()}
  <div class="answered">
    {#each questions as q (q.id)}
      {@const picked = q.multi_select ? (selectedMulti[q.id] ?? []) : [selectedSingle[q.id] ?? ''].filter(Boolean)}
      {@const labels = (q.options ?? []).map(getOptionLabel)}
      <section>
        <p class="answered-text">{q.text}</p>
        {#each q.options ?? [] as opt, optIdx (`${getOptionLabel(opt)}-${optIdx}`)}
          {@const desc = getOptionDesc(opt)}
          <p class="answered-option" data-chosen={picked.includes(getOptionLabel(opt)) ? '' : undefined}>
            {getOptionLabel(opt)}{#if desc}<span>{desc}</span>{/if}
          </p>
        {/each}
        {#if !q.is_secret}
          {#each picked.filter((value) => !labels.includes(value)) as custom (custom)}
            <p class="answered-option" data-chosen>{custom}</p>
          {/each}
        {/if}
      </section>
    {/each}
  </div>
{/snippet}

{#if readonly}
  {@render answered()}
{:else}
<div class="question-card" data-disabled={isDisabled ? '' : undefined} use:revealOptions>
  <div class="card-head">
    <span class="meta" data-wait-long={headLong ? '' : undefined}>{head}</span>
  </div>

  <form bind:this={formEl} onsubmit={handleSubmit} class="questions-form" use:keepInputInView>
    {#each questions as q, qIndex (q.id)}
      <section class="question-section" data-question={q.id}>
        {#if q.header}
          <span class="q-head">
            <span class="q-header">{q.header}</span>
            {#if questions.length > 1}<span class="counter">{qIndex + 1} из {questions.length}</span>{/if}
          </span>
        {/if}
        <div class="q-title-row">
          <h3 class="q-text" id={`${uid}-q${qIndex}`}>{q.text}</h3>
          {#if !q.header && questions.length > 1}
            <span class="counter">{qIndex + 1} из {questions.length}</span>
          {/if}
        </div>

        {#if q.notice}
          <p class="q-notice" data-question-notice>{q.notice}</p>
        {/if}

        {#if q.options && q.options.length > 0}
          <span class="selection-mode">
            {q.multi_select ? 'Выберите несколько вариантов' : 'Выберите один вариант'}
          </span>

          <div
            class="options-group"
            role={q.multi_select ? 'group' : 'radiogroup'}
            aria-label={q.header ? `${q.header}: ${q.text}` : q.text}
          >
            {#each q.options as opt, optIdx (typeof opt === 'string' ? opt : `${opt.label}-${optIdx}`)}
              {@const label = getOptionLabel(opt)}
              {@const desc = getOptionDesc(opt)}
              {@const isSelected = q.multi_select
                ? (selectedMulti[q.id] ?? []).includes(label)
                : selectedSingle[q.id] === label}
              <button
                type="button"
                class="option-item"
                role={q.multi_select ? 'checkbox' : 'radio'}
                aria-checked={isSelected}
                data-option={label}
                data-selected={isSelected ? '' : undefined}
                use:disableIf={isDisabled}
                onclick={() => toggleOption(q, label)}
              >
                <div class="opt-content">
                  <span class="opt-label">{label}</span>
                  {#if desc}
                    <span class="opt-desc">{desc}</span>
                  {/if}
                </div>
              </button>
            {/each}
          </div>
        {/if}

        {#if q.allow_custom || q.is_other}
          <div class="custom-input-wrap">
            <input
              type={q.is_secret && !textSecurity ? 'password' : 'text'}
              class="custom-input"
              data-custom="true"
              data-secret={q.is_secret ? (textSecurity ? 'masked' : 'password') : undefined}
              autocomplete={q.is_secret ? (textSecurity ? 'off' : 'new-password') : undefined}
              autocapitalize={q.is_secret ? 'off' : undefined}
              autocorrect={q.is_secret ? 'off' : undefined}
              spellcheck={q.is_secret ? 'false' : undefined}
              data-1p-ignore={q.is_secret ? '' : undefined}
              data-lpignore={q.is_secret ? 'true' : undefined}
              data-bwignore={q.is_secret ? 'true' : undefined}
              data-form-type={q.is_secret ? 'other' : undefined}
              placeholder={q.is_secret ? 'Токен не сохранится в истории' : 'Свой ответ'}
              aria-labelledby={`${uid}-q${qIndex}`}
              value={customValues[q.id] ?? ''}
              disabled={isDisabled}
              use:bindCustomInput={q.id}
            />
          </div>
        {/if}
      </section>
    {/each}

    <TruncatedNote payload={request.payload} />

    <div class="actions">
      <button
        type="submit"
        class="submit-btn"
        use:disableIf={isDisabled || !complete}
        onclick={handleSubmit}
      >
        Ответить
      </button>
    </div>
  </form>
</div>
{/if}

<style>
  .custom-input[data-secret='masked'] { -webkit-text-security: disc; }
  .answered { display: flex; flex-direction: column; gap: var(--s4); min-width: 0; }
  .answered section { display: flex; flex-direction: column; gap: var(--s2); }
  .answered-text { margin: var(--s0); color: var(--text); font-size: var(--fs-body); overflow-wrap: anywhere; }
  .answered-option { display: flex; flex-direction: column; margin: var(--s0); color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .answered-option span { font-size: var(--fs-sm); }
  .answered-option[data-chosen] { color: var(--accent-link); font-weight: var(--weight-medium); }
  .answered-option[data-chosen] span { color: var(--secondary); font-weight: var(--weight-normal); }
  .question-card {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    color: var(--text);
  }

  .card-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }

  .meta {
    font-size: var(--fs-meta);
    color: var(--muted);
  }

  /* Долгое ожидание окрашивает подпись, но не полагается на цвет: те же слова и возраст. */
  .meta[data-wait-long] {
    color: var(--warning);
    font-weight: var(--weight-semibold);
  }

  .questions-form {
    display: flex;
    flex-direction: column;
    gap: var(--s4);
    min-width: 0;
  }

  .question-section {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
  }

  .q-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: var(--s4);
    min-width: 0;
  }

  .q-title-row {
    display: flex;
    align-items: baseline;
    gap: var(--s4);
    min-width: 0;
  }

  .counter {
    flex: none;
    margin-left: auto;
    color: var(--muted);
    font-size: var(--fs-sm);
    font-variant-numeric: tabular-nums;
  }

  .q-header {
    min-width: 0;
    font-size: var(--fs-xs);
    text-transform: uppercase;
    letter-spacing: var(--tracking-normal);
    color: var(--secondary);
    font-weight: var(--weight-semibold);
    overflow-wrap: anywhere;
  }

  .q-text {
    margin: var(--s0);
    min-width: 0;
    font-size: var(--fs-title);
    font-weight: var(--weight-semibold);
    line-height: var(--lh-tight);
    color: var(--text);
    overflow-wrap: anywhere;
  }

  .q-notice {
    margin: var(--s0);
    padding: var(--s2) var(--s3);
    border-radius: var(--radius-sm);
    background: var(--warning-soft);
    color: var(--text);
    font-size: var(--fs-meta);
    overflow-wrap: anywhere;
  }

  .selection-mode {
    font-size: var(--fs-sm);
    color: var(--muted);
    margin-bottom: var(--s1);
  }

  .options-group {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
  }

  .option-item {
    display: flex;
    align-items: center;
    gap: var(--s6);
    padding: var(--s3) var(--s4);
    min-height: var(--target);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--text);
    text-align: left;
    cursor: pointer;
    transition: background var(--duration-fast) var(--ease);
  }

  .option-item::before {
    content: '';
    flex-shrink: 0;
    width: var(--mark);
    height: var(--mark);
    margin: var(--s2);
    border-radius: var(--radius-round);
    outline: var(--focus-width) solid var(--muted);
    outline-offset: var(--s1);
  }

  .option-item:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }

  .option-item:hover:not(:disabled) {
    background: var(--hover);
  }

  .option-item[role='checkbox']::before {
    border-radius: var(--s1);
  }

  .option-item[data-selected],
  .option-item[data-selected]:hover:not(:disabled) {
    background: var(--selected);
  }

  .option-item[data-selected]::before {
    background: var(--accent);
    outline-color: var(--accent);
  }

  .option-item:disabled {
    cursor: not-allowed;
  }

  .option-item:disabled .opt-label {
    color: var(--muted);
  }

  .opt-content {
    display: flex;
    flex-direction: column;
    gap: var(--s1);
    min-width: var(--s0);
  }

  .opt-label {
    font-size: var(--fs-body);
    font-weight: var(--weight-medium);
    color: var(--text);
    overflow-wrap: anywhere;
  }

  .opt-desc {
    font-size: var(--fs-sm);
    color: var(--secondary);
    overflow-wrap: anywhere;
  }

  .custom-input-wrap {
    margin-top: var(--s1);
  }

  .custom-input {
    width: 100%;
    box-sizing: border-box;
    min-height: var(--target);
    padding: var(--s2) var(--s6);
    border: var(--s0);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--text);
    font-size: var(--fs-body);
    font-family: var(--font-sans);
  }

  .custom-input::placeholder {
    color: var(--muted);
    opacity: 1;
  }

  .custom-input:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }

  .custom-input:disabled {
    color: var(--muted);
    cursor: not-allowed;
  }

  /* Кнопка ответа закреплена у нижнего края прокручиваемой карточки и закрывает её
     нижний отступ, чтобы под кнопкой не проезжал текст. Фон берётся у карточки: пока
     она входит тоном акцента, полоса под кнопкой не выбивается квадратом. */
  .actions {
    --fade: var(--card-bg);
    --under: var(--card-pad-block, var(--s0));
    display: flex;
    position: sticky;
    bottom: calc(-1 * var(--under));
    z-index: 1;
    margin-top: var(--s2);
    margin-bottom: calc(-1 * var(--under));
    padding-block: var(--s4) var(--under);
    background: var(--fade);
  }

  .actions::before {
    content: '';
    position: absolute;
    inset: auto 0 100%;
    height: var(--s8);
    background: linear-gradient(to bottom, var(--transparent), var(--fade));
    pointer-events: none;
  }

  /* Короткий экран: полоса «Ответить» жмётся к вариантам, иначе двум вариантам не хватает
     высоты над кнопкой. */
  @media (max-height: 30rem) {
    .actions {
      padding-block: var(--s2) var(--under);
    }
  }

  .submit-btn {
    white-space: nowrap;
    flex: 1;
    min-height: var(--target);
    padding: var(--s2) var(--s6);
    border-radius: var(--radius-pill);
    background: var(--accent);
    color: var(--accent-ink);
    font-size: var(--fs-body);
    font-weight: var(--weight-medium);
    cursor: pointer;
    transition: background var(--duration-fast) var(--ease);
  }

  .submit-btn:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }

  .submit-btn:disabled {
    background: var(--accent-soft);
    color: var(--muted);
    cursor: not-allowed;
  }

  .submit-btn:not(:disabled):hover {
    filter: brightness(1.1);
  }
</style>
