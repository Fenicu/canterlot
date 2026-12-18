import { readFileSync } from 'node:fs';
import { describe, expect, test } from 'vitest';
import {
  parseDilDocument,
  type DilCardPart,
  type DilElement,
  type DilNode
} from '../../../src/lib/render/dil';

// Единый источник правды — текстовый актив адаптеров воркера: тот же текст
// получают модели Pi, Codex, OpenCode и Claude Code, поэтому примеры ниже
// берутся не из копии в тесте, а из самого актива.
const ASSET = readFileSync(
  '../crates/canterlot-worker/src/adapter/dil_guidance.txt',
  'utf8'
);

function samples(asset: string): Map<string, string> {
  const found = new Map<string, string>();
  const pattern = /\[\[DIL-SAMPLE:([a-z]+)\]\]\n([\s\S]*?)\n\[\[\/DIL-SAMPLE\]\]/g;
  for (const match of asset.matchAll(pattern)) {
    found.set(match[1]!, match[2]!.trim());
  }
  return found;
}

function cards(source: string): DilCardPart[] {
  return parseDilDocument(source, true).parts.filter(
    (part): part is DilCardPart => part.kind === 'card'
  );
}

function findElement(node: DilNode, tag: string): DilElement | undefined {
  if (node.kind !== 'element') return undefined;
  if (node.tag === tag) return node;
  for (const child of node.children) {
    const hit = findElement(child, tag);
    if (hit) return hit;
  }
  return undefined;
}

function findElements(node: DilNode, tag: string): DilElement[] {
  if (node.kind !== 'element') return [];
  const found = node.tag === tag ? [node] : [];
  for (const child of node.children) found.push(...findElements(child, tag));
  return found;
}

function elementText(node: DilElement): string {
  return node.children
    .map((child) => {
      if (child.kind === 'text') return child.text;
      if (child.kind === 'element') return elementText(child);
      return '';
    })
    .join('')
    .trim();
}

function numberAttr(node: DilElement, name: string): number | undefined {
  const value = node.attrs.find((attr) => attr.name === name)?.value;
  return value?.kind === 'number' ? value.value : undefined;
}

function stringAttr(node: DilElement, name: string): string | undefined {
  const value = node.attrs.find((attr) => attr.name === name)?.value;
  return value?.kind === 'string' ? value.value : undefined;
}

describe('DIL guidance asset', () => {
  test('is_delimited_compact_and_carries_parseable_samples', () => {
    const lines = ASSET.trimEnd().split('\n');
    expect(lines[0]).toBe('<<<CANTERLOT-DIL-GUIDANCE>>>');
    expect(lines[lines.length - 1]).toBe('<<<END-CANTERLOT-DIL-GUIDANCE>>>');
    expect(Buffer.byteLength(ASSET, 'utf8')).toBeLessThanOrEqual(2048);
    expect([...samples(ASSET).keys()]).toEqual(['comparison', 'diagram', 'choice']);
  });

  test('every_sample_parses_as_one_standalone_card_between_paragraphs', () => {
    for (const [name, sample] of samples(ASSET)) {
      const wrapped = `До карточки.\n\n${sample}\n\nПосле карточки.`;
      const found = cards(wrapped);
      expect(found, name).toHaveLength(1);
      expect(found[0]!.card.root.kind).toBe('element');
      // Без пустых строк вокруг карточка тем же парсером не признаётся:
      // образец обязан соблюдать именно эту границу.
      expect(cards(sample), name).toHaveLength(1);
      expect(sample).not.toMatch(/\n\s*\n/);
      expect(sample).not.toContain('```');
    }
  });

  test('teaches_the_canonical_subset_and_void_tags_without_root_dimensions_or_aliases', () => {
    // Канонические размеры текста и синтаксис должны быть в самом руководстве,
    // без требования перечислять все периферийные значения в 2048 байтах.
    for (const size of ['xs', 'sm', 'md', 'lg', 'xl']) {
      expect(ASSET, size).toMatch(new RegExp(`\\b${size}\\b`));
    }
    // 2xl — совместимое расширение, а не рекомендация старому клиенту.
    expect(ASSET).not.toMatch(/\b2xl\b/);
    expect(ASSET).toMatch(/self-close/i);
    expect(ASSET).toMatch(/numbers?\s+\{\.\.\}/i);

    // Корневые размеры SVG не рекламируются: отзывчивую ширину задаёт
    // представление, а не атрибуты корня в примерах руководства.
    expect(ASSET).toMatch(/viewBox/);
    expect(ASSET).not.toMatch(/viewBox\s+width\s+height/i);
    expect(ASSET).not.toContain('width="100%"');
    expect(ASSET).not.toMatch(/strokeWidth|fontSize|textAnchor|viewbox|currentColor/);
    expect(ASSET).not.toMatch(/#[0-9a-fA-F]{3,6}\b/);

    // Читаемость подписей и вывод в прозе — часть канонического контракта.
    expect(ASSET).toMatch(/readable labels/i);
    expect(ASSET).toMatch(/prose/i);
    expect(ASSET).toMatch(/key conclusion/i);

    const diagram = samples(ASSET).get('diagram')!;
    const part = cards(diagram)[0]!;
    const svg = findElement(part.card.root, 'svg')!;
    expect(svg.attrs.map((attr) => attr.name)).toEqual(['viewBox']);
    const labels = findElement(part.card.root, 'text');
    expect(labels).toBeDefined();
    expect(labels!.children.some((child) => child.kind === 'text' && child.text.trim() !== '')).toBe(true);
  });

  test('samples_use_only_canonical_values_and_no_compatibility_spelling', () => {
    for (const [name, sample] of samples(ASSET)) {
      expect(sample, name).not.toMatch(/strokeWidth|fontSize|textAnchor|viewbox|currentColor/);
      expect(sample, name).not.toContain('width="100%"');
      expect(sample, name).not.toMatch(/#[0-9a-fA-F]{3,6}\b/);
      expect(sample, name).not.toMatch(/\b(?:width|height|x|y|r)="\d+"/);
      expect(sample, name).not.toMatch(/\b2xl\b/);
    }
  });

  test('teaches_when_one_card_helps_and_when_plain_text_stays_plain', () => {
    const has = (pattern: RegExp) => expect(pattern.test(ASSET), pattern.source).toBe(true);
    has(/prefer\b[^.]*\bcard\b/i);
    for (const subject of [
      /side-by-side/i,
      /comparisons?/i,
      /statistics|metrics/i,
      /status|progress/i,
      /diagrams?/i,
      /choices?/i
    ]) {
      has(subject);
    }
    for (const plain of [
      /simple conversation/i,
      /\bcode\b/i,
      /exact|plain/i,
      /short replies?/i
    ]) {
      has(plain);
    }
    has(/\bURLs?\b/i);
    has(/privileged/i);
    has(/permission/i);
    has(/previews locally/i);
    has(/never sends or grants/i);
    has(/raw colors?/i);
  });

  test('comparison_sample_shows_numeric_side_by_side_metrics', () => {
    const sample = samples(ASSET).get('comparison')!;
    const [part] = cards(sample);
    expect(part).toBeDefined();
    const labels = findElements(part!.card.root, 'badge').map(elementText);
    expect(labels.length).toBeGreaterThanOrEqual(2);
    expect(labels.some((label) => /\d/.test(label))).toBe(true);
    expect(labels.some((label) => /\d\s*(?:ms|%|s|MB|GB)\b/.test(label))).toBe(true);
  });

  test('diagram_sample_has_explicit_font_size_and_safe_label_margins', () => {
    const sample = samples(ASSET).get('diagram')!;
    const [part] = cards(sample);
    expect(part).toBeDefined();
    const svg = findElement(part!.card.root, 'svg')!;
    const text = findElement(part!.card.root, 'text')!;
    const viewBox = stringAttr(svg, 'viewBox');
    const fontSize = numberAttr(text, 'font-size');
    const x = numberAttr(text, 'x');
    const y = numberAttr(text, 'y');
    expect(typeof viewBox).toBe('string');
    expect(typeof fontSize).toBe('number');
    expect(typeof x).toBe('number');
    expect(typeof y).toBe('number');
    const [, , widthText, heightText] = viewBox!.split(' ');
    const width = Number(widthText);
    const height = Number(heightText);
    const label = elementText(text);
    expect(fontSize!).toBeGreaterThanOrEqual(10);
    expect(x!).toBeGreaterThan(0);
    expect(y! - fontSize!).toBeGreaterThan(0);
    expect(y! + fontSize! * 0.3).toBeLessThan(height);
    expect(width - x!).toBeGreaterThan(label.length * fontSize! * 0.75);
  });

  test('the_choice_sample_is_a_scalar_preview_with_a_suggestion_button', () => {
    const sample = samples(ASSET).get('choice')!;
    const [part] = cards(sample);
    expect(part!.card.declarations).toHaveLength(1);
    const declaration = part!.card.declarations[0]!;
    const button = findElement(part!.card.root, 'button');
    expect(button).toBeDefined();
    const onClick = button!.attrs.find((attr) => attr.name === 'onClick');
    expect(onClick?.value.kind).toBe('suggestion');
    if (onClick?.value.kind === 'suggestion') {
      const template = onClick.value.template;
      expect(
        template.parts.some(
          (entry) => entry.kind === 'value' && entry.name === declaration.name
        )
      ).toBe(true);
    }
    const group = findElement(part!.card.root, 'radio-group');
    expect(group).toBeDefined();
  });
});
