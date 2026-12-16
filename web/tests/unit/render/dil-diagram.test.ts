import { afterEach, describe, expect, test, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import DilCardView from '#lib/render/dil/DilCardView.svelte';
import {
  parseDilDocument,
  type DilCard,
  type DilCardPart
} from '../../../src/lib/render/dil';
import { sizeClass } from '../../../src/lib/render/dil/presentation';

type Mounted = ReturnType<typeof mount>;

let instance: Mounted | undefined;
let target: HTMLElement | undefined;

function resetView(): void {
  if (instance) void unmount(instance);
  instance = undefined;
  target = undefined;
  document.body.textContent = '';
}

afterEach(() => {
  resetView();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function cardOf(source: string): DilCard {
  const doc = parseDilDocument(source, true);
  const part = doc.parts.find((entry): entry is DilCardPart => entry.kind === 'card');
  if (!part) {
    const reason = doc.parts.map((entry) => ('reason' in entry ? entry.reason : entry.kind)).join(', ');
    throw new Error(`карточка не разобрана: ${reason}`);
  }
  return part.card;
}

function show(source: string): HTMLElement {
  target = document.createElement('div');
  document.body.append(target);
  instance = mount(DilCardView, { target, props: { card: cardOf(source) } });
  flushSync();
  return target;
}

function byTag(container: HTMLElement, tag: string, index = 0): HTMLElement {
  const found = container.querySelectorAll<HTMLElement>(`[data-dil="${tag}"]`)[index];
  expect(found, `нет узла ${tag} #${index}`).toBeDefined();
  return found!;
}

describe('DIL static diagram presentation', () => {
  test('declared_svg_font_sizes_are_not_overridden_and_absent_size_keeps_the_css_fallback', () => {
    const container = show([
      '<box><svg viewBox="0 0 320 226">',
      '<rect x={0} y={0} width={320} height={226} fill="accent"/>',
      '<text x={100} y={50} font-size={10} text-anchor="middle">Десять</text>',
      '<text x={100} y={100} font-size={24} text-anchor="middle">Двадцать четыре</text>',
      '<text x={100} y={150}>Без размера</text>',
      '</svg></box>'
    ].join(''));
    const texts = [...container.querySelectorAll<SVGTextElement>('[data-dil="svg-text"]')];
    expect(texts).toHaveLength(3);
    expect(texts[0]!.getAttribute('font-size')).toBe('10');
    expect(texts[0]!.style.getPropertyValue('font-size')).toBe('10px');
    expect(texts[1]!.getAttribute('font-size')).toBe('24');
    expect(texts[1]!.style.getPropertyValue('font-size')).toBe('24px');
    expect(texts[2]!.getAttribute('font-size')).toBeNull();
    expect(texts[2]!.style.getPropertyValue('font-size')).toBe('');
    expect(texts[0]!.getAttribute('text-anchor')).toBe('middle');
    const svg = byTag(container, 'svg');
    expect(svg.getAttribute('preserveAspectRatio')).toBe('xMidYMid meet');
  });

  test('diagram_exposes_textual_labels_accessibly', () => {
    const container = show([
      '<box><svg viewBox="0 0 200 80">',
      '<rect x={0} y={0} width={80} height={40} fill="accent"/>',
      '<text x={10} y={20} fill="default">Вариант А</text>',
      '<text x={100} y={20} fill="muted">Вариант Б</text>',
      '</svg></box>'
    ].join(''));
    const svg = byTag(container, 'svg');
    const label = svg.getAttribute('aria-label') ?? '';
    expect(label).toContain('Схема');
    expect(label).toContain('Вариант А');
    expect(label).toContain('Вариант Б');
    expect(container.textContent).toContain('Вариант А');
    expect(container.textContent).toContain('Вариант Б');
  });

  test('diagram_has_a_bounded_focusable_inspection_path_with_a_keyboard_toggle', () => {
    const container = show([
      '<box><svg viewBox="0 0 800 600">',
      '<rect x={0} y={0} width={780} height={580} fill="none" stroke="accent"/>',
      '<text x={400} y={300} font-size={18} text-anchor="middle" fill="default">Подпись</text>',
      '</svg></box>'
    ].join(''));
    const frame = byTag(container, 'svg-frame');
    const scroller = byTag(container, 'svg-scroll');
    expect(frame.contains(scroller)).toBe(true);
    expect(scroller.contains(byTag(container, 'svg'))).toBe(true);
    expect(scroller.getAttribute('tabindex')).toBe('0');
    const toggle = container.querySelector<HTMLButtonElement>('button[data-dil="svg-expand"]');
    expect(toggle).not.toBeNull();
    expect(toggle!.type).toBe('button');
    expect(toggle!.disabled).toBe(false);
    expect(toggle!.textContent?.trim()).toBe('Увеличить схему');
    expect(toggle!.getAttribute('aria-expanded')).toBe('false');
    expect(scroller.classList.contains('expanded')).toBe(false);

    toggle!.click();
    flushSync();
    expect(toggle!.getAttribute('aria-expanded')).toBe('true');
    expect(toggle!.textContent?.trim()).toBe('Свернуть схему');
    expect(scroller.classList.contains('expanded')).toBe(true);

    toggle!.click();
    flushSync();
    expect(toggle!.getAttribute('aria-expanded')).toBe('false');
    expect(toggle!.textContent?.trim()).toBe('Увеличить схему');
    expect(scroller.classList.contains('expanded')).toBe(false);
  });

  test('explicit_numeric_svg_dimensions_are_caps_while_responsive_width_has_no_pixel_cap', () => {
    const capped = show([
      '<box><svg viewBox="0 0 200 120" width={200} height={120}>',
      '<rect x={0} y={0} width={200} height={120} fill="accent"/>',
      '</svg></box>'
    ].join(''));
    const cappedSvg = byTag(capped, 'svg');
    expect(cappedSvg.style.getPropertyValue('--dil-svg-max')).toBe('200px');
    expect(cappedSvg.style.getPropertyValue('--dil-svg-max-height')).toBe('120px');

    resetView();

    const responsive = show([
      '<box><svg width="100%" viewBox="0 0 320 226">',
      '<rect x={12} y={5} width={110} height={72} rx={4} fill="#5080aa"/>',
      '<text x={135} y={100} font-size={10} text-anchor="middle" fill="currentColor">A</text>',
      '</svg></box>'
    ].join(''));
    const svg = byTag(responsive, 'svg');
    expect(svg.style.getPropertyValue('--dil-svg-max')).toBe('');
    expect(svg.style.getPropertyValue('--dil-svg-max-height')).toBe('');
    expect(byTag(responsive, 'rect').getAttribute('width')).toBe('110');
    expect(svg.getAttribute('preserveAspectRatio')).toBe('xMidYMid meet');
  });

  test('accepts_2xl_as_a_distinct_normal_text_size_and_keeps_it_out_of_badges_and_icons', () => {
    expect(sizeClass('2xl')).toBe('size-2xl');
    expect(sizeClass('2xl')).not.toBe('size-xl');
    const container = show([
      '<box><title size="2xl">Заголовок</title>',
      '<text size="2xl">Текст</text>',
      '<caption size="2xl">Подпись</caption></box>'
    ].join(''));
    for (const tag of ['title', 'text', 'caption']) {
      const node = byTag(container, tag);
      expect(node.classList.contains('size-2xl')).toBe(true);
      expect(node.classList.contains('size-xl')).toBe(false);
    }
    for (const source of [
      '<box><badge size="2xl">x</badge></box>',
      '<box><icon name="check" size="2xl"/></box>'
    ]) {
      const doc = parseDilDocument(source, true);
      expect(doc.parts.some((part) => part.kind === 'card'), source).toBe(false);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
  });

  test('renders_distinct_hex_colors_current_color_and_independent_fill_and_stroke', () => {
    const container = show([
      '<box><svg viewBox="0 0 100 60">',
      '<rect x={0} y={0} width={20} height={20} fill="#5080aa" stroke="#5081aa" stroke-width={1}/>',
      '<rect x={25} y={0} width={20} height={20} fill="none" stroke="#AABBCC"/>',
      '<circle cx={60} cy={10} r={5} fill="currentColor" stroke="#abc"/>',
      '<polyline points="0,30 20,35 40,30" fill="none" stroke="currentColor"/>',
      '<text x={5} y={50} fill="#5080aa">Метка</text>',
      '</svg></box>'
    ].join(''));
    const rects = [...container.querySelectorAll<SVGRectElement>('[data-dil="rect"]')];
    expect(rects).toHaveLength(2);
    const first = rects[0]!;
    expect(first.classList.contains('fill-rgb')).toBe(true);
    expect(first.classList.contains('stroke-rgb')).toBe(true);
    expect(first.style.getPropertyValue('--dil-fill')).toBe('#5080aa');
    expect(first.style.getPropertyValue('--dil-stroke')).toBe('#5081aa');
    expect(first.classList.contains('fill-accent')).toBe(false);

    const second = rects[1]!;
    expect(second.classList.contains('fill-none')).toBe(true);
    expect(second.classList.contains('fill-rgb')).toBe(false);
    expect(second.style.getPropertyValue('--dil-fill')).toBe('');
    expect(second.classList.contains('stroke-rgb')).toBe(true);
    expect(second.style.getPropertyValue('--dil-stroke')).toBe('#aabbcc');

    const circle = byTag(container, 'circle');
    expect(circle.classList.contains('fill-current')).toBe(true);
    expect(circle.classList.contains('stroke-rgb')).toBe(true);
    expect(circle.style.getPropertyValue('--dil-stroke')).toBe('#aabbcc');
    expect(circle.classList.contains('fill-default')).toBe(false);

    const polyline = byTag(container, 'polyline');
    expect(polyline.classList.contains('fill-none')).toBe(true);
    expect(polyline.classList.contains('stroke-current')).toBe(true);
    expect(polyline.classList.contains('stroke-default')).toBe(false);

    const text = byTag(container, 'svg-text');
    expect(text.classList.contains('fill-rgb')).toBe(true);
    expect(text.style.getPropertyValue('--dil-fill')).toBe('#5080aa');
    expect(container.querySelector('[style*="javascript"], [style*="url("]')).toBeNull();

    resetView();

    const semantic = show(
      '<box><svg viewBox="0 0 20 20"><circle cx={5} cy={5} r={4} fill="accent" stroke="none"/>' +
      '<text x={1} y={18} fill="default">A</text></svg></box>'
    );
    const semanticCircle = byTag(semantic, 'circle');
    expect(semanticCircle.classList.contains('fill-accent')).toBe(true);
    expect(semanticCircle.classList.contains('stroke-none')).toBe(true);
    expect(semanticCircle.style.getPropertyValue('--dil-fill')).toBe('');
    expect(byTag(semantic, 'svg-text').classList.contains('fill-default')).toBe(true);
  });

  test('signposts_fixed_literal_color_limitations_only_for_literal_rgb_diagrams', () => {
    const hex = show([
      '<box><svg viewBox="0 0 40 20">',
      '<rect width={20} height={20} fill="#5080aa"/>',
      '</svg></box>'
    ].join(''));
    const note = hex.querySelector<HTMLElement>('[data-dil="svg-color-note"]');
    expect(note).not.toBeNull();
    expect(note!.textContent).toContain('Цвета схемы фиксированные');
    expect(note!.textContent).toContain('не следуют теме');

    resetView();

    const semantic = show(
      '<box><svg viewBox="0 0 40 20"><rect width={20} height={20} fill="accent"/></svg></box>'
    );
    expect(semantic.querySelector('[data-dil="svg-color-note"]')).toBeNull();

    resetView();

    const current = show(
      '<box><svg viewBox="0 0 40 20"><rect width={20} height={20} fill="currentColor"/></svg></box>'
    );
    expect(current.querySelector('[data-dil="svg-color-note"]')).toBeNull();
  });
});
