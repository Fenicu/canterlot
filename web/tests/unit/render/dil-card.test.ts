import { afterEach, describe, expect, test, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import DilCardView from '#lib/render/dil/DilCardView.svelte';
import { parseDilDocument, type DilCard, type DilCardPart, type DilElement, type DilMarkdownPart, type DilNode, type DilTag } from '../../../src/lib/render/dil';
import { backgroundClass, iconByName, padding, radiusClass, weightClass } from '../../../src/lib/render/dil/presentation';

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

function cardOf(source: string): DilCard {
  const document = parseDilDocument(source, true);
  const part = document.parts.find((entry): entry is DilCardPart => entry.kind === 'card');
  if (!part) {
    const reason = document.parts.map((entry) => ('reason' in entry ? entry.reason : entry.kind)).join(', ');
    throw new Error(`карточка не разобрана: ${reason}`);
  }
  return part.card;
}

function element(tag: DilTag, children: DilNode[] = [], attrs: DilElement['attrs'] = []): DilElement {
  return { kind: 'element', tag, attrs, children };
}

function show(card: DilCard): HTMLElement {
  target = document.createElement('div');
  document.body.append(target);
  instance = mount(DilCardView, { target, props: { card } });
  flushSync();
  return target;
}

function byTag(container: HTMLElement, tag: string, index = 0): HTMLElement {
  const found = container.querySelectorAll<HTMLElement>(`[data-dil="${tag}"]`)[index];
  expect(found, `нет узла ${tag} #${index}`).toBeDefined();
  return found!;
}

describe('DIL card presentation', () => {
  test('labels_an_agent_card_and_keeps_the_tree_out_of_raw_source', () => {
    const card = cardOf('<box border padding={2} gap={2}><title>Схема</title><text>Обычный текст</text></box>');
    const container = show(card);

    expect(byTag(container, 'agent-tag').textContent?.trim()).toBe('От агента');
    expect(byTag(container, 'card').getAttribute('aria-label')).toBe('Карточка от агента');
    expect(container.textContent).toContain('Схема');
    expect(container.textContent).not.toContain('<box');
    expect(container.querySelectorAll('[id]')).toHaveLength(0);
    expect(container.querySelector('form, a[href], iframe, img, object, embed')).toBeNull();
  });

  test('escapes_hostile_text_and_ignores_unknown_attributes_and_nodes', () => {
    const hostile = '<img src=x onerror="globalThis.__dilPwned = true">';
    const card: DilCard = {
      declarations: [],
      root: element('box', [
        { kind: 'text', text: hostile },
        element('script' as DilTag, [{ kind: 'text', text: '__dilScriptRan()' }]),
        element('text', [{ kind: 'text', text: 'Безопасно' }], [
          { name: 'onclick', value: { kind: 'string', value: 'globalThis.__dilPwned = true' } },
          { name: 'style', value: { kind: 'string', value: 'background:url(https://example.com/x)' } }
        ] as unknown as DilElement['attrs'])
      ])
    };
    const container = show(card);

    expect(container.querySelector('img, script')).toBeNull();
    expect(container.querySelector('[onclick]')).toBeNull();
    expect(container.querySelector('[style*="example.com"], [src*="example.com"]')).toBeNull();
    expect(container.textContent).toContain(hostile);
    expect(container.textContent).toContain('Безопасно');
    expect(container.textContent).not.toContain('__dilScriptRan()');
    expect((globalThis as { __dilPwned?: boolean }).__dilPwned).toBeUndefined();
  });

  test('maps_typed_spacing_grid_and_svg_geometry_to_bounded_presentation', () => {
    const card = cardOf([
      '<box border padding={3} gap={3}>',
      '  <grid columns={2} gap={1}>',
      '    <grid-item span={2}>',
      '      <svg viewBox="0 0 300 18">',
      '        <rect x={0} y={0} width={300} height={18} rx={6} fill="warning"/>',
      '      </svg>',
      '    </grid-item>',
      '  </grid>',
      '</box>'
    ].join('\n'));
    const container = show(card);
    const box = byTag(container, 'box');
    const grid = byTag(container, 'grid');
    const item = byTag(container, 'grid-item');
    const svg = byTag(container, 'svg');
    const rect = byTag(container, 'rect');

    expect(box.style.getPropertyValue('--dil-pad')).toBe('3');
    expect(box.style.getPropertyValue('--dil-gap')).toBe('3');
    expect(grid.style.getPropertyValue('--dil-cols')).toBe('2');
    expect(item.style.getPropertyValue('--dil-span')).toBe('2');
    expect(svg.getAttribute('viewBox')).toBe('0 0 300 18');
    expect(svg.getAttribute('preserveAspectRatio')).toBe('xMidYMid meet');
    expect(rect.getAttribute('width')).toBe('300');
    expect(rect.getAttribute('height')).toBe('18');
    expect(rect.getAttribute('rx')).toBe('6');
    expect(rect.getAttribute('class')).toContain('fill-warning');
    expect(rect.getAttribute('style')).toBeNull();
  });

  test('caps_padding_by_depth_and_keeps_root_spacing', () => {
    expect(padding(3, 0)).toBe('3');
    expect(padding(16, 0)).toBe('4');
    expect(padding(16, 1)).toBe('2');
    expect(padding(16, 2)).toBe('1');
    expect(padding(16, 3)).toBe('0');
    expect(padding(64, 23)).toBe('0');
  });

  test('uses_own_properties_for_presentation_maps', () => {
    expect(iconByName('constructor')).toBeNull();
    expect(iconByName('toString')).toBeNull();
    expect(backgroundClass('constructor')).toBe('');
    expect(radiusClass('constructor')).toBe('');
  });

  test('clamps_grid_span_to_the_actual_columns', () => {
    const container = show(cardOf([
      '<box>',
      '  <grid columns={1}><grid-item span={12}><text>Одна колонка</text></grid-item></grid>',
      '  <grid columns={12}><grid-item span={12}><text>Двенадцать колонок</text></grid-item></grid>',
      '</box>'
    ].join('\n')));
    const items = container.querySelectorAll<HTMLElement>('[data-dil="grid-item"]');

    expect(items[0]!.style.getPropertyValue('--dil-span')).toBe('1');
    expect(items[0]!.style.getPropertyValue('--dil-span-narrow')).toBe('1');
    expect(items[0]!.style.getPropertyValue('--dil-span-tight')).toBe('1');
    expect(items[1]!.style.getPropertyValue('--dil-span')).toBe('12');
    expect(items[1]!.style.getPropertyValue('--dil-span-narrow')).toBe('2');
    expect(items[1]!.style.getPropertyValue('--dil-span-tight')).toBe('1');
  });

  test('marks_numeric_badges_for_tabular_digits', () => {    const container = show(cardOf('<box><badge color="success">10 мин 29 с</badge><badge>Статус</badge></box>'));
    const badges = container.querySelectorAll<HTMLElement>('[data-dil="badge"]');

    expect(badges[0]!.dataset.numeric).toBe('true');
    expect(badges[1]!.dataset.numeric).toBeUndefined();
  });

  test('drops_an_unsafe_view_box_and_non_numeric_geometry', () => {
    const card: DilCard = {
      declarations: [],
      root: element('box', [
        element('svg', [element('rect')], [
          { name: 'viewBox', value: { kind: 'string', value: '0 0 10 10" onload="alert(1)' } }
        ]),
        element('rect', [], [
          { name: 'width', value: { kind: 'string', value: '10" onload="alert(1)' } },
          { name: 'fill', value: { kind: 'string', value: 'url(javascript:alert(1))' } }
        ])
      ])
    };
    const container = show(card);

    expect(container.querySelector('svg')).toBeNull();
    expect(container.querySelector('[onload], [fill*="javascript"], [width*="onload"]')).toBeNull();
    expect(container.textContent).not.toContain('onload');
    expect(container.textContent).not.toContain('javascript');
    expect(container.querySelector('[fill]')).toBeNull();
  });

  test('renders_defaults_conditionals_and_read_only_controls', () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '{@body const [note, setNote] = DIL.useState("по умолчанию", { key: "note" })}',
      '<box border padding={2} gap={2}>',
      '  <radio-group value={choice} onChange={setChoice}>',
      '    <radio value="a">А</radio>',
      '    <radio value="b">Б</radio>',
      '  </radio-group>',
      '  {#if choice === "a"}',
      '    <text>Ветка А</text>',
      '  {:else}',
      '    <text>Ветка Б</text>',
      '  {/if}',
      '  <textarea value={note} onChange={setNote} placeholder="Заметка" rows={3} />',
      '  <button onClick={() => GenUI.issueNewTurn(`Выбрано: ${choice}`)}>Ответить</button>',
      '</box>'
    ].join('\n');
    const container = show(cardOf(source));
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    const area = container.querySelector<HTMLTextAreaElement>('textarea')!;
    const button = container.querySelector<HTMLElement>('[data-dil="button"]')!;

    expect(radios).toHaveLength(2);
    expect(radios.every((radio) => radio.disabled)).toBe(true);
    expect(radios[0]!.checked).toBe(true);
    expect(radios[1]!.checked).toBe(false);
    expect(area.disabled).toBe(true);
    expect(area.value).toBe('по умолчанию');
    expect(area.getAttribute('placeholder')).toBe('Заметка');
    expect(area.rows).toBe(3);
    expect(button.getAttribute('role')).toBe('button');
    expect(button.getAttribute('aria-disabled')).toBe('true');
    expect(container.textContent).toContain('Ветка А');
    expect(container.textContent).not.toContain('Ветка Б');
    expect(container.querySelector('form, button')).toBeNull();
  });

  test('selects_the_default_conditional_branch_of_the_initial_scalar', () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("b", { key: "choice" })}',
      '<box><radio-group value={choice} onChange={setChoice}><radio value="a">А</radio><radio value="b">Б</radio></radio-group>',
      '{#if choice === "a"}<text>Ветка А</text>{:else}<text>Ветка Б</text>{/if}</box>'
    ].join('\n');
    const container = show(cardOf(source));
    const radios = [...container.querySelectorAll<HTMLInputElement>('input[type="radio"]')];

    expect(radios[0]!.checked).toBe(false);
    expect(radios[1]!.checked).toBe(true);
    expect(container.textContent).toContain('Ветка Б');
    expect(container.textContent).not.toContain('Ветка А');
  });

  test('keeps_preview_controls_inert_without_navigation_network_or_submit', () => {
    const fetchSpy = vi.fn();
    const openSpy = vi.fn();
    const submitSpy = vi.fn();
    vi.stubGlobal('fetch', fetchSpy);
    vi.stubGlobal('open', openSpy);
    vi.spyOn(HTMLFormElement.prototype, 'submit').mockImplementation(submitSpy);

    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '<box><radio-group value={choice} onChange={setChoice}><radio value="a">А</radio><radio value="b">Б</radio></radio-group>',
      '<button onClick={() => GenUI.issueNewTurn("Ответ")}>Ответить</button></box>'
    ].join('\n');
    const container = show(cardOf(source));
    const first = container.querySelector<HTMLInputElement>('input[type="radio"]')!;
    const second = container.querySelectorAll<HTMLInputElement>('input[type="radio"]')[1]!;
    const button = container.querySelector<HTMLElement>('[data-dil="button"]')!;

    second.click();
    button.click();
    flushSync();

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(openSpy).not.toHaveBeenCalled();
    expect(submitSpy).not.toHaveBeenCalled();
    expect(first.checked).toBe(true);
    expect(second.checked).toBe(false);
    expect(container.querySelector('form')).toBeNull();
  });

  test('renders_known_icons_and_an_accessible_fallback_for_unknown_names', () => {
    const container = show(cardOf('<box><icon name="arrow-down"/><icon name="no-such-icon"/><icon name="constructor"/></box>'));
    const svgs = container.querySelectorAll('svg[role="img"]');

    expect(svgs).toHaveLength(1);
    expect(svgs[0]!.getAttribute('aria-label')).toBe('Стрелка вниз');
    expect(svgs[0]!.querySelector('path')?.getAttribute('d')).toContain('M6 9l6 6 6-6');
    const fallbacks = container.querySelectorAll<HTMLElement>('[data-dil="icon-fallback"]');
    expect(fallbacks).toHaveLength(2);
    for (const fallback of fallbacks) {
      expect(fallback.getAttribute('role')).toBe('img');
      expect(fallback.getAttribute('aria-label')).toBe('Значок недоступен');
    }
  });

  test('renders_a_medium_weight_heading_from_a_stored_card_with_its_neighbours', () => {
    const source = [
      '<box border padding={3} gap={2}>',
      '  <row justify="between">',
      '    <title>Итог недели</title>',
      '    <badge color="success">готово</badge>',
      '  </row>',
      '  <divider/>',
      '  <text weight="medium">Сводка</text>',
      '  <text>- первый пункт</text>',
      '  <text>- второй пункт</text>',
      '  <caption>Черновик</caption>',
      '</box>',
      '',
      'Обычный **Markdown** после карточки.'
    ].join('\n');
    const parsed = parseDilDocument(source, true);
    const part = parsed.parts.find((entry): entry is DilCardPart => entry.kind === 'card');
    expect(part).toBeDefined();
    const container = show(part!.card);
    const texts = [...container.querySelectorAll<HTMLElement>('[data-dil="text"]')];
    const heading = texts.find((text) => text.textContent?.trim() === 'Сводка');

    expect(heading?.classList.contains('weight-medium')).toBe(true);
    expect(texts.filter((text) => text.textContent?.includes('пункт'))).toHaveLength(2);
    expect(container.querySelector('[data-dil="caption"]')?.textContent).toContain('Черновик');
    expect(container.textContent).not.toContain('<box');

    const markdown = parsed.parts.find(
      (entry): entry is DilMarkdownPart => entry.kind === 'markdown'
    );
    expect(markdown?.html).toContain('<strong>Markdown</strong>');

    for (const weight of ['normal', 'semibold', 'bold', 'medium'] as const) {
      expect(weightClass(weight)).toBe(`weight-${weight}`);
    }
    expect(weightClass('black')).toBe('');
  });

  test('gives_every_allowed_ast_element_a_presentation', () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '{@body const [note, setNote] = DIL.useState("", { key: "note" })}',
      '<box border padding={2} gap={2} background="surface" radius="lg">',
      '  <title size="lg">Заголовок</title>',
      '  <caption>Подпись</caption>',
      '  <text weight="semibold">Текст <bold>жирный</bold> <italic>курсив</italic> <code>код</code></text>',
      '  <CodeBlock language="ts">const a = 1;</CodeBlock>',
      '  <divider/>',
      '  <row gap={1} wrap align="center" justify="between"><badge color="accent" variant="solid">Метка</badge><icon name="arrow-down"/></row>',
      '  <col gap={1}><label>Подпись поля</label></col>',
      '  <grid cols={2} gap={1}><grid-item span={1}><text>Ячейка</text></grid-item></grid>',
      '  <radio-group value={choice} onChange={setChoice}><radio value="a">А</radio><radio value="b">Б</radio></radio-group>',
      '  <textarea value={note} onChange={setNote} placeholder="Заметка" rows={2} />',
      '  <button onClick={() => GenUI.issueNewTurn("Готово")}>Действие</button>',
      '  <svg viewBox="0 0 40 20"><g><circle cx={5} cy={5} r={4} fill="accent"/><rect x={10} y={2} width={8} height={6} rx={1} fill="success"/>',
      '    <line x1={0} y1={10} x2={40} y2={10} stroke="muted"/><polyline points="0,18 10,12 20,18" fill="none" stroke="accent"/>',
      '    <polygon points="25,18 35,12 45,18" fill="warning"/><text x={2} y={4} fill="muted">Схема</text></g></svg>',
      '</box>'
    ].join('\n');
    const container = show(cardOf(source));
    const tags = [
      'card', 'agent-tag', 'box', 'title', 'caption', 'text', 'bold', 'italic', 'code', 'code-block',
      'divider', 'row', 'col', 'grid', 'grid-item', 'badge', 'icon', 'label', 'radio-group', 'radio',
      'textarea', 'button', 'svg', 'g', 'circle', 'rect', 'line', 'polyline', 'polygon', 'svg-text'
    ];

    for (const tag of tags) expect(container.querySelector(`[data-dil="${tag}"]`), tag).not.toBeNull();
    expect(container.querySelector('pre code')?.textContent).toBe('const a = 1;');
  });
});
