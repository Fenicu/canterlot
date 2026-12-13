import { afterEach, describe, expect, test, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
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
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: b; СЕНТИНЕЛ-97' }]);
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
      appendSuggestion: (request) => {
        foreign.push(request);
        return true;
      }
    });
    const key = keyOf(session, FORM);
    const container = show(session, key, FORM);
    container.querySelector<HTMLButtonElement>('button[data-dil="button"]')!.click();
    flushSync();
    container.querySelector<HTMLButtonElement>('[data-dil="append"]')!.click();
    flushSync();
    expect(foreign).toHaveLength(0);
    expect(container.querySelector('[data-dil="append"]')).not.toBeNull();
  });

  test('a_refused_binding_keeps_the_preview_and_adds_nothing', () => {
    const session = new DilSession('chat-1');
    session.registerBinding({ conversationId: 'chat-1', appendSuggestion: () => false });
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
    expect(appended).toEqual([{ cardKey: keyOf(session, FORM), preview: 'Выбор: a; ' }]);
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
