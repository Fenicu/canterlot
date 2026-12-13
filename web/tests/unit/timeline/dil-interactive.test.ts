import { afterEach, describe, expect, test, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { SvelteMap } from 'svelte/reactivity';
import DilCardView from '#lib/render/dil/DilCardView.svelte';
import { parseDilDocument, type DilCard, type DilCardPart } from '#lib/render/dil/index.js';
import { DilSession, type DilAppendRequest } from '#lib/timeline/dilSession.svelte.js';
import { sanitizeDilExportClone } from '#lib/export/dil.js';
import type { BlockModel } from '#lib/stores/blocks.js';

type Mounted = ReturnType<typeof mount>;

let instance: Mounted | undefined;
let target: HTMLElement | undefined;

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  target?.remove();
  target = undefined;
  document.body.textContent = '';
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const FORM = [
  '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
  '{@body const [note, setNote] = DIL.useState("", { key: "note" })}',
  '<box border padding={2} gap={2}>',
  '  <radio-group value={choice} onChange={setChoice}>',
  '    <radio value="a">Альфа</radio>',
  '    <radio value="b">Бета</radio>',
  '  </radio-group>',
  '  {#if choice === "a"}<text>Ветка сохранена</text>{:else}<text>Ветка выбрана</text>{/if}',
  '  <textarea value={note} onChange={setNote} placeholder="Заметка" rows={2} />',
  '  <button onClick={() => GenUI.issueNewTurn(`Выбор: ${choice}; ${note}`)}>Показать выбор</button>',
  '</box>'
].join('\n');

function cardOf(source: string): DilCard {
  const doc = parseDilDocument(source, true);
  const part = doc.parts.find((entry): entry is DilCardPart => entry.kind === 'card');
  if (!part) throw new Error('карточка не разобрана');
  return part.card;
}

function show(session: DilSession | null, cardKey: string | null, source: string): HTMLElement {
  target = document.createElement('div');
  document.body.append(target);
  instance = mount(DilCardView, {
    target,
    props: { card: cardOf(source), session, cardKey }
  });
  flushSync();
  return target;
}

function hide(): void {
  if (instance) void unmount(instance);
  instance = undefined;
  target?.remove();
  target = undefined;
}

function sessionWithBinding(): { session: DilSession; appended: DilAppendRequest[] } {
  const session = new DilSession('chat-1');
  const appended: DilAppendRequest[] = [];
  session.registerBinding({
    conversationId: 'chat-1',
    capture: () => 'tok-1',
    appendSuggestion: (request) => {
      appended.push(request);
      return true;
    }
  });
  return { session, appended };
}

const keyOf = (session: DilSession, source: string) => session.keyFor('block-1', 0, source);

function typeInto(area: HTMLTextAreaElement, value: string): void {
  area.value = value;
  area.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

describe('interactive DIL card in a scoped session', () => {
  test('without_a_session_controls_stay_disabled_preview', () => {
    const container = show(null, null, FORM);
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    expect(radios.every((radio) => radio.disabled)).toBe(true);
    expect(area.disabled).toBe(true);
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(container.querySelector('button.preview-button, button[data-dil="button"]')).toBeNull();
  });

  test('radio_textarea_and_condition_update_locally_and_preview_only_shows_text', () => {
    const fetchSpy = vi.fn(async () => { throw new Error('network'); });
    vi.stubGlobal('fetch', fetchSpy);
    const { session, appended } = sessionWithBinding();
    const container = show(session, keyOf(session, FORM), FORM);

    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(radios.every((radio) => !radio.disabled)).toBe(true);
    expect(radios[0]!.checked).toBe(true);
    // Имена групп генерирует приложение, а не модель: два рендера одного сеанса не делят имя с модельными id.
    expect(radios[0]!.name).toBeTruthy();
    expect(radios[0]!.name).toBe(radios[1]!.name);

    radios[1]!.click();
    flushSync();
    expect(radios[1]!.checked).toBe(true);
    expect(container.textContent).toContain('Ветка выбрана');
    expect(container.textContent).not.toContain('Ветка сохранена');

    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    expect(area.disabled).toBe(false);
    typeInto(area, 'СЕНТИНЕЛ-97');
    expect(area.value).toBe('СЕНТИНЕЛ-97');

    const modelButton = container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!;
    expect(modelButton).not.toBeNull();
    expect(modelButton.getAttribute('aria-label')).toContain('Предпросмотр без отправки');
    modelButton.click();
    flushSync();

    // Предпросмотр — только локальный текст: сеть и присоединение ещё не затронуты.
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(appended).toHaveLength(0);
    const preview = container.querySelector('[data-dil="preview-text"]');
    expect(preview?.textContent).toBe('Выбор: b; СЕНТИНЕЛ-97');
    expect(container.textContent).toContain('Черновик сохранится и синхронизируется на ваших устройствах');

    const appendButton = container.querySelector<HTMLButtonElement>('[data-dil="append"]')!;
    expect(appendButton.textContent?.trim()).toBe('В черновик');
    appendButton.click();
    flushSync();
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: b; СЕНТИНЕЛ-97', token: 'tok-1' }]);
    // Повторный щелчок невозможен: кнопка присоединения исчезла после успеха, текста дубля нет.
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(container.querySelector('[data-dil="appended"]')?.textContent).toContain('Добавлено в черновик');
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  test('changing_any_input_after_preview_invalidates_it_until_a_new_click', () => {
    const { session, appended } = sessionWithBinding();
    const container = show(session, keyOf(session, FORM), FORM);
    const modelButton = container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!;
    modelButton.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');

    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    typeInto(area, 'другое');
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(appended).toHaveLength(0);

    modelButton.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; другое');
  });

  test('state_survives_unmount_virtualization_but_not_a_new_chat_or_changed_source', () => {
    const { session } = sessionWithBinding();
    const key = keyOf(session, FORM);
    let container = show(session, key, FORM);
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    radios[1]!.click();
    flushSync();
    typeInto(container.querySelector<HTMLTextAreaElement>('textarea')!, 'после прокрутки');
    hide();

    // Строка виртуализировалась и смонтировалась снова в том же сеансе: значения на месте.
    container = show(session, key, FORM);
    const again = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(again[1]!.checked).toBe(true);
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('после прокрутки');
    hide();

    // Другой разговор: тот же блок и текст не переносят локальные правки.
    const other = new DilSession('chat-2');
    container = show(other, other.keyFor('block-1', 0, FORM), FORM);
    const fresh = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(fresh[0]!.checked).toBe(true);
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
    hide();

    // Источник той же длины с другим содержимым: ключ другой, форма снова по умолчанию.
    const changed = FORM.replace('Альфа', 'Альфб');
    expect(changed).not.toBe(FORM);
    expect(changed).toHaveLength(FORM.length);
    container = show(session, keyOf(session, changed), changed);
    const reset = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(reset[0]!.checked).toBe(true);
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
  });

  test('teardown_clears_local_state', () => {
    const { session } = sessionWithBinding();
    const key = keyOf(session, FORM);
    const container = show(session, key, FORM);
    typeInto(container.querySelector<HTMLTextAreaElement>('textarea')!, 'временное');
    expect(session.preview(key)).toBeNull();
    session.clear();
    expect(session.values(key, cardOf(FORM).declarations).get('note')).toBe('');
    hide();
    const again = show(session, key, FORM);
    expect(again.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
  });

  test('a_binding_of_another_conversation_cannot_append_here', () => {
    const session = new DilSession('chat-1');
    const foreign: DilAppendRequest[] = [];
    session.registerBinding({
      conversationId: 'chat-2',
      capture: () => 'tok-foreign',
      appendSuggestion: (request) => {
        foreign.push(request);
        return true;
      }
    });
    const key = keyOf(session, FORM);
    const container = show(session, key, FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    // Предпросмотр виден для чтения, но присоединять его может только редактор этого разговора.
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(session.append(keyOf(session, FORM))).toBe(false);
    expect(foreign).toHaveLength(0);
  });

  test('a_refused_binding_keeps_the_preview_and_adds_nothing', () => {
    const session = new DilSession('chat-1');
    session.registerBinding({ conversationId: 'chat-1', capture: () => 'tok-1', appendSuggestion: () => false });
    const container = show(session, keyOf(session, FORM), FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    expect(container.querySelector('[data-dil="append"]')).not.toBeNull();
    expect(container.querySelector('[data-role="dil-append-error"]')).not.toBeNull();
  });

  test('binding_disposal_detaches_the_composer', () => {
    const { session, appended } = sessionWithBinding();
    const dispose = session.registerBinding({
      conversationId: 'chat-1',
      capture: () => 'tok-b',
      appendSuggestion: (request) => {
        appended.push({ ...request, preview: `disposed:${request.preview}` });
        return true;
      }
    });
    dispose();
    const container = show(session, keyOf(session, FORM), FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    // Первая привязка всё ещё действует: снята только вторая, а не глобальное состояние.
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: a; ', token: 'tok-1' }]);
  });

  test('export_clone_has_no_unsent_field_or_preview_sentinel', () => {
    const { session } = sessionWithBinding();
    const source = FORM;
    const container = show(session, keyOf(session, source), source);
    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    typeInto(area, 'НЕОТПРАВЛЕННЫЙ-СЕНТИНЕЛ-97');
    container.querySelectorAll<HTMLInputElement>('input[type="radio"]')[1]!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();

    const doc = document.createElement('div');
    doc.dataset.block = 'block-1';
    doc.dataset.dilDocument = 'final';
    const part = document.createElement('div');
    part.className = 'dil-part';
    part.appendChild(container.querySelector<HTMLElement>('[data-dil="card"]')!.cloneNode(true));
    doc.appendChild(part);
    const block = { id: 'block-1', kind: 'text', state: 'final', text: source } as unknown as BlockModel;
    const exported = sanitizeDilExportClone(doc.cloneNode(true) as HTMLElement, [block]);
    expect(exported.textContent).not.toContain('НЕОТПРАВЛЕННЫЙ-СЕНТИНЕЛ-97');
    expect(exported.textContent).not.toContain('Выбор: b');
    expect(exported.textContent).toContain('Альфа');
  });

  test('repeated_controls_in_one_card_keep_independent_radio_groups', () => {
    const source = [
      '{@body const [one, setOne] = DIL.useState("a", { key: "one" })}',
      '{@body const [two, setTwo] = DIL.useState("a", { key: "two" })}',
      '<box>',
      '<radio-group value={one} onChange={setOne}><radio value="a">Один А</radio><radio value="b">Один Б</radio></radio-group>',
      '<radio-group value={two} onChange={setTwo}><radio value="a">Два А</radio><radio value="b">Два Б</radio></radio-group>',
      '</box>'
    ].join('\n');
    const { session } = sessionWithBinding();
    const container = show(session, keyOf(session, source), source);
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(radios[0]!.name).toBeTruthy();
    expect(radios[0]!.name).not.toBe(radios[2]!.name);
    radios[3]!.click();
    flushSync();
    expect(radios[0]!.checked).toBe(true);
    expect(radios[3]!.checked).toBe(true);
  });
});

describe('preview consent does not resurrect or transfer', () => {
  test('returning_to_a_previous_value_does_not_restore_the_preview', () => {
    const { session, appended } = sessionWithBinding();
    const container = show(session, keyOf(session, FORM), FORM);
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    radios[1]!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    radios[0]!.click();
    flushSync();
    // Прежнее согласие не воскресает: нужен новый явный щелчок по кнопке модели.
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(appended).toHaveLength(0);
  });

  test('a_failed_second_suggestion_clears_the_previous_preview', () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '<box>',
      '<button onClick={() => GenUI.issueNewTurn(`Выбор: ${choice}`)}>Хороший</button>',
      '<button onClick={() => GenUI.issueNewTurn(`/side ${choice}`)}>Плохой</button>',
      '</box>'
    ].join('\n');
    const { session, appended } = sessionWithBinding();
    const container = show(session, keyOf(session, source), source);
    const buttons = [...container.querySelectorAll<HTMLButtonElement>('button[data-dil="button"]')];
    expect(buttons).toHaveLength(2);
    buttons[0]!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a');
    buttons[1]!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(container.querySelector('[data-dil="preview-error"]')?.textContent).toContain('служебной команды');
    expect(appended).toHaveLength(0);
  });

  test('a_preview_without_an_editor_stays_read_only_even_after_binding_arrives', () => {
    const session = new DilSession('chat-1');
    const container = show(session, keyOf(session, FORM), FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    expect(container.querySelector('[data-dil="append"]')).toBeNull();

    // Редактор смонтировался позже: задним числом вставку он не разрешает.
    const appended: DilAppendRequest[] = [];
    session.registerBinding({
      conversationId: 'chat-1',
      capture: () => 'tok-late',
      appendSuggestion: (request) => { appended.push(request); return true; }
    });
    flushSync();
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(session.append(keyOf(session, FORM))).toBe(false);
    expect(appended).toHaveLength(0);

    // Новый явный показ предпросмотра уже захватывает редактора.
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: a; ', token: 'tok-late' }]);
  });

  test('binding_replacement_and_disposal_clear_a_captured_preview', () => {
    const { session } = sessionWithBinding();
    const key = keyOf(session, FORM);
    const container = show(session, key, FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="append"]')).not.toBeNull();

    const second: DilAppendRequest[] = [];
    const disposeSecond = session.registerBinding({
      conversationId: 'chat-1',
      capture: () => 'tok-2',
      appendSuggestion: (request) => { second.push(request); return true; }
    });
    flushSync();
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(session.append(key)).toBe(false);
    expect(second).toHaveLength(0);

    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="append"]')).not.toBeNull();
    disposeSecond();
    flushSync();
    expect(container.querySelector('[data-dil="preview"]')).toBeNull();
    expect(session.append(key)).toBe(false);
    expect(second).toHaveLength(0);
  });

  test('a_changed_destination_draft_rejects_the_captured_token', () => {
    let draftToken = 'rev1';
    const appended: DilAppendRequest[] = [];
    const session = new DilSession('chat-1');
    session.registerBinding({
      conversationId: 'chat-1',
      capture: () => draftToken,
      appendSuggestion: (request) => {
        if (request.token !== draftToken) return false;
        appended.push(request);
        return true;
      }
    });
    const container = show(session, keyOf(session, FORM), FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    // Владелец напечатал в поле после предпросмотра: снимок черновика устарел.
    draftToken = 'rev2 после печати';
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    expect(appended).toHaveLength(0);
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    expect(container.querySelector('[data-role="dil-append-error"]')).not.toBeNull();
  });

  test('source_replacement_back_to_the_original_revokes_old_edits', () => {
    const { session } = sessionWithBinding();
    let container = show(session, keyOf(session, FORM), FORM);
    typeInto(container.querySelector<HTMLTextAreaElement>('textarea')!, 'черновик формы');
    hide();

    const changed = FORM.replace('Альфа', 'Альфб');
    container = show(session, keyOf(session, changed), changed);
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
    hide();

    // Вернулся исходный текст: прежние несохранённые правки не воскресают.
    container = show(session, keyOf(session, FORM), FORM);
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
  });

  test('revoke_block_clears_only_that_block', () => {
    const { session } = sessionWithBinding();
    const key = keyOf(session, FORM);
    const container = show(session, key, FORM);
    typeInto(container.querySelector<HTMLTextAreaElement>('textarea')!, 'временное');
    session.revokeBlock('block-1');
    flushSync();
    expect(container.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('');
    hide();
  });

  test('a_static_card_allocates_no_session_entry', () => {
    const { session } = sessionWithBinding();
    show(session, keyOf(session, '<box><text>Статика</text></box>'), '<box><text>Статика</text></box>');
    expect(session.size).toBe(0);
  });
});

describe('only declared change bindings make fields editable', () => {
  test('a_textarea_without_onchange_stays_read_only_in_interactive_mode', () => {
    const source = [
      '{@body const [note, setNote] = DIL.useState("исходное", { key: "note" })}',
      '<box><textarea value={note} placeholder="Только чтение" rows={2} /></box>'
    ].join('\n');
    const { session } = sessionWithBinding();
    const container = show(session, keyOf(session, source), source);
    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    expect(area.disabled).toBe(true);
    expect(area.value).toBe('исходное');
    typeInto(area, 'подделка');
    // Событие ввода у отключённого поля состояние сеанса не трогает.
    expect(session.values(keyOf(session, source), cardOf(source).declarations).get('note')).toBe('исходное');
  });

  test('a_radio_group_without_onchange_is_rejected_by_the_strict_grammar', () => {
    // #93 требует пару value+onChange у группы: без setter карточка целиком уходит в литерал,
    // поэтому включить её интерактивно не выйдет даже при живом сеансе.
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '<box><radio-group value={choice}><radio value="a">А</radio><radio value="b">Б</radio></radio-group></box>'
    ].join('\n');
    const doc = parseDilDocument(source, true);
    expect(doc.parts.some((part) => part.kind === 'card')).toBe(false);
    expect(doc.parts.some((part) => part.kind === 'literal')).toBe(true);
  });

  test('a_conditional_wrapped_radio_group_keeps_its_name_and_updates_state', () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '<box>',
      '{#if choice === "a"}<radio-group value={choice} onChange={setChoice}><radio value="a">А</radio><radio value="b">Б</radio></radio-group>{:else}<text>Выбрано Б</text>{/if}',
      '</box>'
    ].join('\n');
    const { session } = sessionWithBinding();
    const container = show(session, keyOf(session, source), source);
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(radios).toHaveLength(2);
    expect(radios[0]!.name).toBeTruthy();
    expect(radios[0]!.name).toBe(radios[1]!.name);
    radios[1]!.click();
    flushSync();
    expect(container.textContent).toContain('Выбрано Б');
    expect(container.querySelectorAll('input[type="radio"]')).toHaveLength(0);
  });

  test('the_generic_preview_note_is_hidden_in_interactive_mode', () => {
    const { session } = sessionWithBinding();
    const interactiveContainer = show(session, keyOf(session, FORM), FORM);
    expect(interactiveContainer.textContent).not.toContain('Предпросмотр формы: без отправки');
    expect(interactiveContainer.querySelector('[data-dil="preview-note"]')).toBeNull();
    hide();
    const plain = show(null, null, FORM);
    expect(plain.querySelector('[data-dil="preview-note"]')?.textContent).toContain('Предпросмотр формы: без отправки');
  });
});

describe('many mounted forms stay lazy and bounded', () => {
  test('mounting_more_forms_than_capacity_allocates_nothing_until_edited', () => {
    const { session } = sessionWithBinding();
    const card = cardOf(FORM);
    target = document.createElement('div');
    document.body.append(target);
    const instances: Mounted[] = [];
    const areas: HTMLTextAreaElement[] = [];
    for (let i = 0; i < 40; i += 1) {
      const host = document.createElement('div');
      target.append(host);
      instances.push(mount(DilCardView, {
        target: host,
        props: { card, session, cardKey: session.keyFor(`block-${i}`, 0, FORM) }
      }));
      areas.push(host.querySelector<HTMLTextAreaElement>('textarea[data-dil="textarea"]')!);
    }
    flushSync();
    // Показ сам по себе записи не создаёт: вытеснять друг друга нечему, цикла нет.
    expect(session.size).toBe(0);
    expect(areas).toHaveLength(40);
    areas.forEach((area, i) => typeInto(area, `значение ${i}`));
    expect(session.size).toBeLessThanOrEqual(32);
    // Последняя правка на месте и переживает перемонтирование; самая старая
    // вытеснена границей, но карточка снова отзывчива к новым правкам.
    const last = areas.at(-1)!;
    expect(session.values(session.keyFor('block-39', 0, FORM), card.declarations).get('note')).toBe('значение 39');
    for (const item of instances) void unmount(item);
    instances.length = 0;
    expect(last.isConnected).toBe(false);
    const again = document.createElement('div');
    document.body.append(again);
    instance = mount(DilCardView, {
      target: again,
      props: { card, session, cardKey: session.keyFor('block-39', 0, FORM) }
    });
    flushSync();
    expect(again.querySelector<HTMLTextAreaElement>('textarea')!.value).toBe('значение 39');
  });
});

describe('each control is gated by its own setter binding', () => {
  test('same_variable_read_only_and_editable_textareas_stay_distinct_across_branches', () => {
    const source = [
      '{@body const [note, setNote] = DIL.useState("", { key: "note" })}',
      '<box>',
      '<textarea value={note} placeholder="Только чтение" rows={1} />',
      '{#if note === ""}<textarea value={note} onChange={setNote} placeholder="Пиши сюда" rows={1} />{:else}<textarea value={note} onChange={setNote} placeholder="Продолжай" rows={1} />{/if}',
      '</box>'
    ].join('\n');
    const { session } = sessionWithBinding();
    const container = show(session, keyOf(session, source), source);
    const areas = [...container.querySelectorAll<HTMLTextAreaElement>('textarea[data-dil="textarea"]')];
    expect(areas).toHaveLength(2);
    expect(areas[0]!.disabled).toBe(true);
    expect(areas[0]!.getAttribute('aria-label')).toBe('Предпросмотр поля');
    expect(areas[1]!.disabled).toBe(false);
    typeInto(areas[1]!, 'x');
    const after = [...container.querySelectorAll<HTMLTextAreaElement>('textarea[data-dil="textarea"]')];
    expect(after).toHaveLength(2);
    expect(after[0]!.disabled).toBe(true);
    expect(after[0]!.value).toBe('x');
    expect(after[1]!.disabled).toBe(false);
    expect(after[1]!.value).toBe('x');
    expect(after[1]!.getAttribute('placeholder')).toBe('Продолжай');
  });
});

describe('slot bookkeeping stays bounded by retained entries', () => {
  test('observing_many_static_slots_stores_nothing', () => {
    const session = new DilSession('chat-1');
    const declarations = cardOf(FORM).declarations;
    for (let i = 0; i < 100; i += 1) {
      session.noteSlot(session.keyFor(`block-${i}`, 0, FORM));
    }
    expect(session.size).toBe(0);
    expect(session.slotSize).toBe(0);
    // Единственная запись появляется только с первой правкой.
    const key = session.keyFor('block-0', 0, FORM);
    session.setValue(key, 'note', 'записано', declarations);
    expect(session.slotSize).toBe(1);
    session.revokeBlock('block-0');
    expect(session.slotSize).toBe(0);
  });

  test('reconcile_drops_entries_outside_the_current_card_set', () => {
    const { session } = sessionWithBinding();
    const declarations = cardOf(FORM).declarations;
    const kept = session.keyFor('block-1', 10, FORM);
    const gone = session.keyFor('block-1', 0, FORM);
    session.setValue(gone, 'note', 'уйдёт', declarations);
    session.setValue(kept, 'note', 'останется', declarations);
    session.reconcileBlock('block-1', new Set([kept]));
    expect(session.values(gone, declarations).get('note')).toBe('');
    expect(session.values(kept, declarations).get('note')).toBe('останется');
    expect(session.slotSize).toBe(1);
  });
});

describe('a stale destination token hides append immediately', () => {
  test('draft_change_after_preview_shows_fresh_preview_required_without_losing_text', () => {
    const trigger = new SvelteMap<string, number>();
    let draftToken = 'rev1';
    const appended: DilAppendRequest[] = [];
    const session = new DilSession('chat-1');
    session.registerBinding({
      conversationId: 'chat-1',
      capture: () => draftToken,
      generation: () => trigger.get('generation') ?? 0,
      tokenCurrent: (token) => token === draftToken,
      appendSuggestion: (request) => {
        if (request.token !== draftToken) return false;
        appended.push(request);
        return true;
      }
    });
    const container = show(session, keyOf(session, FORM), FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    expect(container.querySelector('[data-dil="append"]')).not.toBeNull();

    // Владелец напечатал в обычном поле: поколение выросло, штамп мёртв.
    draftToken = 'rev2 после печати';
    trigger.set('generation', 1);
    flushSync();
    expect(container.querySelector('[data-dil="append"]')).toBeNull();
    expect(container.querySelector('[data-dil="preview-text"]')?.textContent).toBe('Выбор: a; ');
    expect(container.querySelector('[data-dil="preview-stale"]')?.textContent).toContain('изменился после предпросмотра');
    expect(session.append(keyOf(session, FORM))).toBe(false);
    expect(appended).toHaveLength(0);

    // Новый показ захватывает актуальный черновик и снова разрешает добавление.
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: a; ', token: 'rev2 после печати' }]);
  });
});
