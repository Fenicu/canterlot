<script lang="ts">
  import { untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import DilNodeView from './DilNodeView.svelte';
  import { AGENT_TAG, CARD_LABEL, FORM_PREVIEW_NOTE, attrValue, stateDefaults } from './presentation.js';
  import type { DilCard, DilNode, DilTemplate } from './types.js';
  import { previewDilSuggestion, type DilDraftReason } from '#lib/composer/dilDraft.js';
  import type { DilControls, DilSession } from '#lib/timeline/dilSession.svelte.js';

  let {
    card,
    session = null,
    cardKey = null
  }: {
    card: DilCard;
    /** Сеанс открытого чата; без него карточка — только отключённый предпросмотр. */
    session?: DilSession | null;
    /** Точный ключ карточки в сеансе (блок, позиция, содержимое); в DOM не попадает. */
    cardKey?: string | null;
  } = $props();

  const interactive = $derived(session !== null && cardKey !== null);
  const defaults = $derived(stateDefaults(card));
  const fieldValues = $derived(
    interactive && session && cardKey ? session.values(cardKey, card.declarations) : defaults
  );
  const preview = $derived(interactive && session && cardKey ? session.activePreview(cardKey) : null);
  const appended = $derived(interactive && session && cardKey ? session.appended(cardKey) : false);
  const form = $derived(card.declarations.length > 0);

  let previewError = $state<DilDraftReason | null>(null);
  let appendFailed = $state(false);

  // Запись сеанса создаётся только для форм и только при показе карточки.
  // Пересоздание после вытеснения держит видимую карточку отзывчивой: значения
  // при этом начинают с объявленных, а не воскресают из чужой записи.
  $effect(() => {
    if (!interactive || !session || !cardKey || card.declarations.length === 0) return;
    void session.version;
    const declarations = card.declarations;
    const key = cardKey;
    untrack(() => session.ensure(key, declarations));
  });

  // Смена источника на той же позиции: прошлые ошибки и отказ показаны не должны.
  $effect(() => {
    void cardKey;
    previewError = null;
    appendFailed = false;
  });

  // Редактируемо только поле с объявленной парой «переменная + её setter» в onChange:
  // привязанное значение без setter карточка показывает как чтение, как в строгой грамматике.
  const editableFields = $derived.by(() => {
    const setters = new Map(card.declarations.map((declaration) => [declaration.name, declaration.setter]));
    const found = new SvelteSet<string>();
    const walk = (node: DilNode): void => {
      if (node.kind === 'text') return;
      if (node.kind === 'conditional') {
        node.consequent.forEach(walk);
        node.alternate.forEach(walk);
        return;
      }
      if (node.tag === 'textarea' || node.tag === 'radio-group') {
        const bound = attrValue(node, 'value');
        const handler = attrValue(node, 'onChange');
        if (bound?.kind === 'variable' && handler?.kind === 'handler' && setters.get(bound.name) === handler.name) {
          found.add(bound.name);
        }
      }
      node.children.forEach(walk);
    };
    walk(card.root);
    return found;
  });

  const controls: DilControls | null = $derived.by(() => {
    if (!interactive || !session || !cardKey) return null;
    const activeSession = session;
    const activeKey = cardKey;
    return {
      interactive: true,
      editableFields,
      onField: (name, value) => {
        appendFailed = false;
        previewError = null;
        activeSession.setValue(activeKey, name, value);
      },
      onShowPreview: (template: DilTemplate) => {
        appendFailed = false;
        const result = previewDilSuggestion(template, fieldValues);
        if (result.ok) {
          previewError = null;
          activeSession.showPreview(activeKey, result.text);
        } else {
          // Неудавшаяся сборка гасит прежний предпросмотр: действовать можно только по новому тексту.
          previewError = result.reason;
          activeSession.clearPreview(activeKey);
        }
      }
    };
  });

  function appendToDraft(): void {
    if (!interactive || !session || !cardKey || preview === null) return;
    appendFailed = !session.append(cardKey);
  }

  const REASON_TEXT: Readonly<Partial<Record<DilDraftReason, string>>> = {
    missing_value: 'Не хватает значения поля',
    field_too_long: 'Поле слишком длинное',
    suggestion_too_long: 'Текст слишком длинный',
    empty_suggestion: 'Предпросмотр пустой',
    invalid_unicode: 'Недопустимые символы в тексте',
    forbidden_character: 'Недопустимые служебные символы в тексте',
    slash_command: 'Текст начинается со служебной команды и в черновик не встанет',
    draft_too_long: 'Черновик слишком длинный для добавления',
    invalid_template: 'Не удалось собрать текст из карточки'
  };
</script>

<figure class="dil-card" data-dil="card" aria-label={CARD_LABEL}>
  <figcaption class="agent-tag" data-dil="agent-tag">
    <span class="agent-dot" aria-hidden="true"></span>
    {AGENT_TAG}
  </figcaption>
  <div class="body">
    <DilNodeView node={card.root} state={fieldValues} {controls} depth={0} />
    {#if form && !interactive}
      <p class="preview-note" data-dil="preview-note">{FORM_PREVIEW_NOTE}</p>
    {/if}
    {#if interactive}
      {#if preview !== null}
        <div class="dil-preview" data-dil="preview">
          <p class="dil-preview-label" data-dil="preview-label">Предпросмотр без отправки</p>
          <pre class="dil-preview-text" data-dil="preview-text">{preview.text}</pre>
          {#if preview.appendable}
            <p class="dil-append-note">Черновик сохранится и синхронизируется на ваших устройствах</p>
            <button type="button" class="dil-append" data-dil="append" onclick={appendToDraft}>
              В черновик
            </button>
          {:else}
            <p class="dil-append-note">Добавление в черновик сейчас недоступно: текст можно скопировать вручную</p>
          {/if}
          {#if appendFailed}
            <p class="dil-error" data-role="dil-append-error" role="status">
              Не удалось добавить в черновик: поле ввода сейчас недоступно. Текст выше можно скопировать вручную.
            </p>
          {/if}
        </div>
      {:else if appended}
        <p class="dil-appended" data-dil="appended" role="status">Добавлено в черновик — отправка только вручную из поля ввода</p>
      {:else if previewError}
        <p class="dil-error" data-dil="preview-error" role="status">
          {REASON_TEXT[previewError] ?? 'Не удалось собрать текст'}
        </p>
      {/if}
    {/if}
  </div>
</figure>

<style>
  .dil-card {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    max-width: 100%;
    margin: var(--s0);
    container-type: inline-size;
    color: var(--text);
  }
  .agent-tag {
    display: inline-flex;
    align-items: center;
    align-self: flex-start;
    gap: var(--s3);
    color: var(--muted);
    font-size: var(--fs-xs);
    line-height: var(--lh-tight);
    letter-spacing: var(--tracking-tight);
  }
  .agent-dot {
    flex: none;
    width: var(--s3);
    height: var(--s3);
    border-radius: var(--radius-round);
    background: var(--accent);
  }
  .body {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    min-width: 0;
    max-width: 100%;
  }
  .preview-note {
    margin: var(--s0);
    color: var(--muted);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
  .dil-preview {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
    max-width: 100%;
    padding: var(--s4) var(--s5);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--raised);
  }
  .dil-preview-label {
    margin: var(--s0);
    color: var(--secondary);
    font-size: var(--fs-sm);
    font-weight: var(--weight-semibold);
  }
  .dil-preview-text {
    margin: var(--s0);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font: inherit;
    font-size: var(--fs-body);
    line-height: var(--lh-body);
  }
  .dil-append-note, .dil-appended, .dil-error {
    margin: var(--s0);
    color: var(--muted);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
  .dil-error { color: var(--danger); }
  .dil-append {
    align-self: flex-start;
    min-height: var(--target);
    padding-inline: var(--s9);
    border: var(--hairline) solid var(--accent);
    border-radius: var(--radius-sm);
    background: var(--accent);
    color: var(--accent-ink);
    font: inherit;
    font-size: var(--fs-body);
    font-weight: var(--weight-medium);
  }
  .dil-append:focus-visible { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
</style>
