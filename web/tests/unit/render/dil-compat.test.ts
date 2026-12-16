import { describe, expect, test } from 'vitest';
import {
  DIL_LIMITS,
  parseDilDocument,
  tryDilDocument,
  type DilCard,
  type DilCardPart,
  type DilDocument,
  type DilElement,
  type DilLiteralPart,
  type DilMarkdownPart,
  type DilNode
} from '../../../src/lib/render/dil';
import {
  attrValue,
  numberAttr,
  stringAttr,
  svgMaxWidth
} from '../../../src/lib/render/dil/presentation';

function cardParts(doc: DilDocument): DilCardPart[] {
  return doc.parts.filter((part): part is DilCardPart => part.kind === 'card');
}

function onlyCard(doc: DilDocument): DilCard {
  const parts = cardParts(doc);
  expect(parts).toHaveLength(1);
  return parts[0]!.card;
}

function literalReason(doc: DilDocument): string {
  const part = doc.parts.find((entry): entry is DilLiteralPart => entry.kind === 'literal');
  expect(part).toBeDefined();
  return part!.reason;
}

function expectContiguous(doc: DilDocument, source: string): void {
  let cursor = 0;
  for (const part of doc.parts) {
    expect(part.start).toBe(cursor);
    expect(part.end).toBeGreaterThanOrEqual(part.start);
    cursor = part.end;
  }
  expect(cursor).toBe(source.length);
}

function findElement(node: DilNode, tag: string): DilElement | undefined {
  if (node.kind === 'element') {
    if (node.tag === tag) return node;
    for (const child of node.children) {
      const hit = findElement(child, tag);
      if (hit) return hit;
    }
    return undefined;
  }
  if (node.kind === 'conditional') {
    for (const child of [...node.consequent, ...node.alternate]) {
      const hit = findElement(child, tag);
      if (hit) return hit;
    }
  }
  return undefined;
}

function allElements(node: DilNode, tag: string): DilElement[] {
  const found: DilElement[] = [];
  const visit = (child: DilNode): void => {
    if (child.kind === 'element') {
      if (child.tag === tag) found.push(child);
      for (const descendant of child.children) visit(descendant);
    } else if (child.kind === 'conditional') {
      for (const descendant of [...child.consequent, ...child.alternate]) visit(descendant);
    }
  };
  visit(node);
  return found;
}

function expectLiteral(doc: DilDocument, source: string): string {
  expect(cardParts(doc), source).toHaveLength(0);
  const literal = doc.parts.find((entry): entry is DilLiteralPart => entry.kind === 'literal');
  expect(literal, source).toBeDefined();
  expect(literal!.html, source).not.toContain('<box');
  expect(literal!.html, source).not.toContain('<svg');
  return literal!.reason;
}

describe('DIL static card compatibility', () => {
  const canonicalDiagram = [
    '<box border padding={3} gap={3}>',
    '  <title>Сравнение</title>',
    '  <svg viewBox="0 0 320 226">',
    '    <rect x={12} y={5} width={110} height={72} rx={4} fill="muted"/>',
    '    <rect x={140} y={5} width={110} height={72} rx={4} fill="warning"/>',
    '    <text x={135} y={100} font-size={10} text-anchor="middle" fill="default">Вариант А</text>',
    '  </svg>',
    '</box>'
  ].join('\n');
  const diagramChanges = [
    ['percent', (sample: string) => sample.replace('<svg ', '<svg width="100%" ')],
    ['number', (sample: string) => sample.replace('x={12}', 'x="12"')],
    ['hex', (sample: string) => sample.replace('fill="muted"', 'fill="#5080aa"')],
    ['current', (sample: string) => sample.replace('fill="default"', 'fill="currentColor"')]
  ] as const;

  for (let mask = 0; mask < 16; mask += 1) {
    let sample = canonicalDiagram;
    const labels: string[] = [];
    diagramChanges.forEach(([label, change], index) => {
      if (mask & (1 << index)) {
        labels.push(label);
        sample = change(sample);
      }
    });
    const name = labels.join('+') || 'canonical';
    const combinationSample = sample;
    const combinationName = name;
    test(`the_${combinationName}_diagram_combination_parses_as_one_card_with_exact_source_and_markdown`, () => {
      const cardSource = `  ${combinationSample.replace(/\n/g, '\r\n')}\r\n`;
      const source = `Введение 🚀.\r\n\r\n${cardSource}\r\nЗаключение.`;
      const doc = parseDilDocument(source, true);

      expectContiguous(doc, source);
      const parts = cardParts(doc);
      expect(parts, combinationName).toHaveLength(1);
      const part = parts[0]!;
      expect(source.slice(part.start, part.end), combinationName).toBe(cardSource);
      const markdown = doc.parts.filter((entry): entry is DilMarkdownPart => entry.kind === 'markdown');
      expect(markdown, combinationName).toHaveLength(2);
      expect(markdown[0]!.html, combinationName).toContain('Введение 🚀.');
      expect(markdown[1]!.html, combinationName).toContain('Заключение.');

      const svg = findElement(part.card.root, 'svg')!;
      expect(stringAttr(svg, 'viewBox'), combinationName).toBe('0 0 320 226');
      if (stringAttr(svg, 'width') !== undefined) {
        expect(stringAttr(svg, 'width'), combinationName).toBe('100%');
      }
      expect(numberAttr(svg, 'width'), combinationName).toBeUndefined();

      const rects = allElements(part.card.root, 'rect');
      expect(rects, combinationName).toHaveLength(2);
      expect(numberAttr(rects[0]!, 'x'), combinationName).toBe(12);
      expect(numberAttr(rects[0]!, 'y'), combinationName).toBe(5);
      expect(numberAttr(rects[0]!, 'width'), combinationName).toBe(110);
      expect(numberAttr(rects[0]!, 'height'), combinationName).toBe(72);
      expect(numberAttr(rects[0]!, 'rx'), combinationName).toBe(4);
      expect(numberAttr(rects[1]!, 'x'), combinationName).toBe(140);
      expect(attrValue(rects[0]!, 'fill'), combinationName).toBeDefined();
      expect(attrValue(rects[1]!, 'fill'), combinationName).toBeDefined();

      const text = findElement(part.card.root, 'text')!;
      expect(numberAttr(text, 'x'), combinationName).toBe(135);
      expect(numberAttr(text, 'y'), combinationName).toBe(100);
      expect(numberAttr(text, 'font-size'), combinationName).toBe(10);
      expect(stringAttr(text, 'text-anchor'), combinationName).toBe('middle');
      expect(attrValue(text, 'fill'), combinationName).toBeDefined();
      expect(tryDilDocument(source, true), combinationName).not.toBeNull();
    });
  }

  test('quoted_svg_integers_use_the_brace_grammar_and_bounds_in_svg_slots_only', () => {
    const positive = [
      '<box><svg viewBox="0 0 320 226" width="4096" height="1">',
      '<rect x="12" y="-5" width="110" height="72" rx="4" ry="0" stroke-width="32" fill="#5080aa" stroke="#abc"/>',
      '<circle cx="10" cy="10" r="0" fill="none" stroke="currentColor" stroke-width="0"/>',
      '<line x1="-4096" y1="0" x2="4096" y2="0" stroke="#AABBCC"/>',
      '<polyline points="0,0 10,10" fill="none" stroke="#abc"/>',
      '<polygon points="0,0 10,0 5,10" fill="#123456"/>',
      '<text x="135" dx="-128" dy="128" y="100" font-size="10" text-anchor="middle" fill="currentColor">A</text>',
      '</svg></box>'
    ].join('');
    const card = onlyCard(parseDilDocument(positive, true));
    const svg = findElement(card.root, 'svg')!;
    expect(numberAttr(svg, 'width')).toBe(4096);
    expect(numberAttr(svg, 'height')).toBe(1);
    const rect = findElement(card.root, 'rect')!;
    expect(numberAttr(rect, 'x')).toBe(12);
    expect(numberAttr(rect, 'y')).toBe(-5);
    expect(numberAttr(rect, 'width')).toBe(110);
    expect(numberAttr(rect, 'height')).toBe(72);
    expect(numberAttr(rect, 'rx')).toBe(4);
    expect(numberAttr(rect, 'stroke-width')).toBe(32);
    const circle = findElement(card.root, 'circle')!;
    expect(numberAttr(circle, 'r')).toBe(0);
    expect(numberAttr(circle, 'stroke-width')).toBe(0);
    const line = findElement(card.root, 'line')!;
    expect(numberAttr(line, 'x1')).toBe(-4096);
    expect(numberAttr(line, 'x2')).toBe(4096);
    const text = findElement(card.root, 'text')!;
    expect(numberAttr(text, 'font-size')).toBe(10);
    expect(numberAttr(text, 'dx')).toBe(-128);
    expect(numberAttr(text, 'dy')).toBe(128);

    const quotedRectCard = onlyCard(
      parseDilDocument(
        '<box><svg viewBox="0 0 10 10"><rect width="10" height={10}/></svg></box>',
        true
      )
    );
    const quotedRect = findElement(quotedRectCard.root, 'rect')!;
    expect(numberAttr(quotedRect, 'width')).toBe(10);
    expect(numberAttr(quotedRect, 'height')).toBe(10);

    const negative = [
      '<box><svg viewBox="0 0 10 10"><rect width="10px" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="10.0" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="1e2" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="+10" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="50%" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect x="4097" width={10} height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect x="-4097" width={10} height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="-1" height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={10} height={10} stroke-width="33"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={10} height={10} stroke-width="-1"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={10} height={10} stroke-width="1e1"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><circle r="-1" fill="accent"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><circle r={1}/><text x={1} y={2} font-size="0">A</text></svg></box>',
      '<box><svg viewBox="0 0 10 10"><circle r={1}/><text x={1} y={2} font-size="257">A</text></svg></box>',
      '<box gap="2"><text>x</text></box>',
      '<box><grid cols="2"><grid-item span={1}><text>x</text></grid-item></grid></box>',
      '<box><grid columns={2}><grid-item span="1"><text>x</text></grid-item></grid></box>',
      '<box><svg viewBox="0 0 10 10" height="100%"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="0" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="4097" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="10.5" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
  });

  test('accepts_responsive_root_svg_width_only_and_requires_a_valid_viewbox', () => {
    const positive = [
      '<box><svg width="100%" viewBox="0 0 320 226">',
      '<rect x={12} y={5} width={110} height={72} rx={4} fill="accent"/>',
      '<text x={135} y={100} font-size={10} fill="default">A</text>',
      '</svg></box>'
    ].join('');
    const card = onlyCard(parseDilDocument(positive, true));
    const svg = findElement(card.root, 'svg')!;
    expect(stringAttr(svg, 'viewBox')).toBe('0 0 320 226');
    expect(svgMaxWidth(svg)).toBeUndefined();
    expect(numberAttr(svg, 'width')).toBeUndefined();

    const canonical = onlyCard(
      parseDilDocument(
        '<box><svg width={100} viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
        true
      )
    );
    const canonicalSvg = findElement(canonical.root, 'svg')!;
    expect(numberAttr(canonicalSvg, 'width')).toBe(100);
    expect(svgMaxWidth(canonicalSvg)).toBe('100px');

    const negative = [
      '<box><svg width="100%"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100%" viewBox="0 0 0 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100%" viewBox="0 0 10 0"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100%" viewBox="0 -1 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100%" viewBox="0 0 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100%" height="100%" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="101%" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg width="100 %" viewBox="0 0 10 10"><rect width={10} height={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width="100%" height={10}/></svg></box>',
      '<row width="100%"><text>x</text></row>',
      '<box><svg viewBox="0 0 10 10"><rect width={10} height={10} fill="url(#x)"/></svg></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
  });

  test('accepts_exact_hex_and_current_color_paint_only_in_svg_fill_and_stroke_slots', () => {
    const positive = [
      '<box><svg viewBox="0 0 100 60">',
      '<rect width={20} height={20} fill="#abc" stroke="#5080AA"/>',
      '<circle cx={40} cy={10} r={5} fill="none" stroke="currentColor"/>',
      '<line x1={0} y1={30} x2={40} y2={30} stroke="#000"/>',
      '<polyline points="0,40 20,45 40,40" fill="none" stroke="accent"/>',
      '<text x={5} y={55} fill="currentColor">A</text>',
      '<path d="M0 0" fill="#abc"/>',
      '</svg></box>'
    ].join('');
    const pathDoc = parseDilDocument(positive, true);
    expect(cardParts(pathDoc)).toHaveLength(0);
    expect(literalReason(pathDoc)).toBe('unknown-tag');

    const valid = [
      '<box><svg viewBox="0 0 100 60">',
      '<rect width={20} height={20} fill="#abc" stroke="#5080AA"/>',
      '<circle cx={40} cy={10} r={5} fill="none" stroke="currentColor"/>',
      '<line x1={0} y1={30} x2={40} y2={30} stroke="#000"/>',
      '<text x={5} y={55} fill="currentColor">A</text>',
      '</svg></box>'
    ].join('');
    const card = onlyCard(parseDilDocument(valid, true));
    const rect = findElement(card.root, 'rect')!;
    expect(attrValue(rect, 'fill')).toBeDefined();
    expect(attrValue(rect, 'stroke')).toBeDefined();
    const circle = findElement(card.root, 'circle')!;
    expect(stringAttr(circle, 'fill')).toBe('none');
    expect(attrValue(circle, 'stroke')).toBeDefined();
    const line = findElement(card.root, 'line')!;
    expect(attrValue(line, 'stroke')).toBeDefined();
    const text = findElement(card.root, 'text')!;
    expect(attrValue(text, 'fill')).toBeDefined();

    const semantic =
      '<box><svg viewBox="0 0 20 20"><circle cx={5} cy={5} r={4} fill="accent" stroke="none"/>' +
      '<text x={1} y={18} fill="default">A</text></svg></box>';
    const semanticCard = onlyCard(parseDilDocument(semantic, true));
    expect(stringAttr(findElement(semanticCard.root, 'circle')!, 'fill')).toBe('accent');
    expect(stringAttr(findElement(semanticCard.root, 'circle')!, 'stroke')).toBe('none');
    expect(stringAttr(findElement(semanticCard.root, 'text')!, 'fill')).toBe('default');

    const negative = [
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#abcd"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#5080aaff"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#5080a"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#gggggg"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="rgb(1,2,3)"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="rgba(1,2,3,1)"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="url(#x)"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="red"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="currentcolor"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="CURRENTCOLOR"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill=" currentColor"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="currentColor "/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="none "/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="transparent"/></svg></box>',
      '<box color="#5080aa"><text>x</text></box>',
      '<box><title color="#5080aa">x</title></box>',
      '<box><badge color="#5080aa">x</badge></box>',
      '<box><text color="currentColor">x</text></box>',
      '<box background="#5080aa"><text>x</text></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#5080aa" stroke-dasharray="2"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#5080aa" fill-opacity={0.5}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#5080aa"></rect></svg></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
      expect((doc.parts[0] as DilLiteralPart).html, source).not.toContain('<rect');
    }
  });

  test('maps_local_svg_alias_names_and_rejects_duplicates_in_both_orders', () => {
    const source = [
      '<box><svg viewbox="0 0 80 40">',
      '<rect x="2" y="2" width="10" height="10" fill="#abc" strokeWidth="1"/>',
      '<text x="5" y="5" fontSize="10" textAnchor="middle">A</text>',
      '</svg></box>'
    ].join('');
    const card = onlyCard(parseDilDocument(source, true));
    const svg = findElement(card.root, 'svg')!;
    expect(stringAttr(svg, 'viewBox')).toBe('0 0 80 40');
    expect(attrValue(svg, 'viewbox')).toBeUndefined();
    const rect = findElement(card.root, 'rect')!;
    expect(numberAttr(rect, 'stroke-width')).toBe(1);
    expect(attrValue(rect, 'strokeWidth')).toBeUndefined();
    const text = findElement(card.root, 'text')!;
    expect(numberAttr(text, 'font-size')).toBe(10);
    expect(stringAttr(text, 'text-anchor')).toBe('middle');
    expect(attrValue(text, 'fontSize')).toBeUndefined();
    expect(attrValue(text, 'textAnchor')).toBeUndefined();

    const duplicates = [
      '<box><svg viewBox="0 0 10 10" viewbox="0 0 10 10"><rect width={8} height={8}/></svg></box>',
      '<box><svg viewbox="0 0 10 10" viewBox="0 0 10 10"><rect width={8} height={8}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} stroke-width={1} strokeWidth={2}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} strokeWidth={2} stroke-width={1}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} font-size={10} fontSize={11}>A</text></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} fontSize={11} font-size={10}>A</text></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} text-anchor="middle" textAnchor="start">A</text></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} textAnchor="start" text-anchor="middle">A</text></svg></box>',
      '<box><svg width="100%" width="100%" viewBox="0 0 10 10"><rect width={8} height={8}/></svg></box>'
    ];
    for (const duplicate of duplicates) {
      const doc = parseDilDocument(duplicate, true);
      expectLiteral(doc, duplicate);
      expect(literalReason(doc), duplicate).toBe('duplicate-attribute');
      expect(doc.parts[0]!.start, duplicate).toBe(0);
      expect(doc.parts[0]!.end, duplicate).toBe(duplicate.length);
    }

    const localOnly = [
      '<box viewbox="0 0 10 10"><text>x</text></box>',
      '<box strokeWidth={1}><text>x</text></box>',
      '<box><svg viewBox="0 0 10 10" strokeWidth={1}><rect width={8} height={8}/></svg></box>',
      '<box><svg viewBox="0 0 10 10" textAnchor="middle"><rect width={8} height={8}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fontSize={10}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} viewBox="0 0 10 10"/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} viewbox="0 0 10 10">A</text></svg></box>',
      '<box><text fontSize="10">x</text></box>',
      '<box><text textAnchor="middle">x</text></box>',
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} StrokeWidth={1}/></svg></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} fontsize={10}>A</text></svg></box>'
    ];
    for (const bad of localOnly) {
      const doc = parseDilDocument(bad, true);
      expectLiteral(doc, bad);
      expect(literalReason(doc), bad).toBe('unknown-attribute');
    }
  });

  test('adds_2xl_only_as_a_distinct_size_for_title_text_and_caption', () => {
    const positive =
      '<box><title size="2xl">Заголовок</title>' +
      '<text size="2xl">Текст</text><caption size="2xl">Подпись</caption></box>';
    const card = onlyCard(parseDilDocument(positive, true));
    for (const tag of ['title', 'text', 'caption']) {
      expect(stringAttr(findElement(card.root, tag)!, 'size')).toBe('2xl');
    }

    const fontSizeCard = onlyCard(
      parseDilDocument(
        '<box><svg viewBox="0 0 10 10"><text x={1} y={2} fontSize={10}>x</text></svg></box>',
        true
      )
    );
    expect(numberAttr(findElement(fontSizeCard.root, 'text')!, 'font-size')).toBe(10);

    const negative = [
      '<box><badge size="2xl">x</badge></box>',
      '<box><icon name="check" size="2xl"/></box>',
      '<box><text weight="medium" size="2xl">x</text><badge size="2xl">y</badge></box>',
      '<box size="2xl"><text>x</text></box>',
      '<box><svg viewBox="0 0 10 10"><text x={1} y={2} size="2xl">x</text></svg></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
  });

  test('requires_essential_geometry_for_compatibility_diagrams_without_equating_zero_with_missing', () => {
    const positive = [
      '<box><svg viewbox="0 0 40 20">',
      '<rect width="0" height="0" fill="#abc"/>',
      '<circle r="0" fill="none" stroke="currentColor"/>',
      '<polyline points="0,0 10,10" fill="none" stroke="#abc"/>',
      '<polygon points="0,0 10,0 5,10" fill="#abc"/>',
      '<line x1="0" y1="0" x2="10" y2="10" stroke="#abc"/>',
      '</svg></box>'
    ].join('');
    const card = onlyCard(parseDilDocument(positive, true));
    const rect = findElement(card.root, 'rect')!;
    expect(numberAttr(rect, 'width')).toBe(0);
    expect(numberAttr(rect, 'height')).toBe(0);
    expect(numberAttr(findElement(card.root, 'circle')!, 'r')).toBe(0);

    const negative = [
      '<box><svg viewbox="0 0 40 20"><rect width="8" fill="#abc"/></svg></box>',
      '<box><svg viewbox="0 0 40 20"><rect height="8" fill="#abc"/></svg></box>',
      '<box><svg viewbox="0 0 40 20"><circle cx="5" cy="5" fill="#abc"/></svg></box>',
      '<box><svg viewbox="0 0 40 20"><polyline fill="none" stroke="#abc"/></svg></box>',
      '<box><svg viewbox="0 0 40 20"><polyline points="0,0" fill="none" stroke="#abc"/></svg></box>',
      '<box><svg viewbox="0 0 40 20"><polygon points="0,0 10,0" fill="#abc"/></svg></box>',
      '<box><svg width="100%"><rect width={8} height={8}/></svg></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expectLiteral(doc, source);
      expect(doc.parts[0]!.start, source).toBe(0);
      expect(doc.parts[0]!.end, source).toBe(source.length);
    }

    const canonical =
      '<box><svg viewBox="0 0 40 20"><rect width={8} rx={1} fill="accent"/>' +
      '<polyline points="0,0" fill="none" stroke="muted"/></svg></box>';
    expect(cardParts(parseDilDocument(canonical, true))).toHaveLength(1);
  });

  test('keeps_any_new_spelling_inert_in_regions_with_declarations_conditions_controls_or_buttons', () => {
    const declaration =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}';
    const extras = [
      '<svg width="100%" viewBox="0 0 10 10"><rect width={8} height={8}/></svg>',
      '<svg viewBox="0 0 10 10"><rect x="1" width={8} height={8}/></svg>',
      '<svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#abc"/></svg>',
      '<svg viewBox="0 0 10 10"><rect width={8} height={8} fill="currentColor"/></svg>',
      '<svg viewbox="0 0 10 10"><rect width={8} height={8}/></svg>',
      '<svg viewBox="0 0 10 10"><rect width={8} height={8} strokeWidth={1}/></svg>',
      '<svg viewBox="0 0 10 10"><text x="1" y="2">A</text></svg>',
      '<svg viewBox="0 0 10 10"><text x={1} y={2} fontSize={10}>A</text></svg>',
      '<svg viewBox="0 0 10 10"><text x={1} y={2} textAnchor="middle">A</text></svg>',
      '<text size="2xl">Крупно</text>'
    ];
    for (const extra of extras) {
      const declarationOnly = `${declaration}\n<box>${extra}</box>`;
      let doc = parseDilDocument(declarationOnly, true);
      expectLiteral(doc, declarationOnly);
      expect(doc.parts[0]!.start, declarationOnly).toBe(0);
      expect(doc.parts[0]!.end, declarationOnly).toBe(declarationOnly.length);

      const controlWithoutDeclarations =
        `<box><button onClick={() => GenUI.issueNewTurn("X")}>X</button>${extra}</box>`;
      doc = parseDilDocument(controlWithoutDeclarations, true);
      expectLiteral(doc, controlWithoutDeclarations);
    }

    const bareButton = [
      '<box><svg viewBox="0 0 20 20"><rect x="1" width={8} height={8}/></svg>',
      '<button onClick={() => GenUI.issueNewTurn("Proceed")}>Preview</button></box>'
    ].join('');
    expectLiteral(parseDilDocument(bareButton, true), bareButton);

    const inactiveBranch = [
      declaration,
      '<box>',
      '<radio-group value={choice} onChange={setChoice}><radio value="a">A</radio><radio value="b">B</radio></radio-group>',
      '{#if choice === "a"}<text>Да</text>{:else}<svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#abc"/></svg>{/if}',
      '</box>'
    ].join('\n');
    expectLiteral(parseDilDocument(inactiveBranch, true), inactiveBranch);

    const canonicalForm = [
      declaration,
      '<box>',
      '<radio-group value={choice} onChange={setChoice}><radio value="a">A</radio><radio value="b">B</radio></radio-group>',
      '{#if choice === "a"}<text>Да</text>{:else}<text>Нет</text>{/if}',
      '<button onClick={() => GenUI.issueNewTurn("X")}>X</button>',
      '</box>'
    ].join('\n');
    expect(cardParts(parseDilDocument(canonicalForm, true))).toHaveLength(1);

    const codeBlockIsInert = [
      declaration,
      '<box>',
      '<CodeBlock language="html"><svg width="100%"><rect x="1" fill="#abc"/></svg></CodeBlock>',
      '<button onClick={() => GenUI.issueNewTurn("X")}>X</button>',
      '</box>'
    ].join('\n');
    expect(cardParts(parseDilDocument(codeBlockIsInert, true))).toHaveLength(1);

    const rejectedForm = `${declaration}\n<box>${extras[2]}</box>`;
    const canonicalStatic = '<box><title>Отдельная карточка</title><text>Всё в порядке</text></box>';
    for (const source of [
      `${rejectedForm}\n\n${canonicalStatic}`,
      `${canonicalStatic}\n\n${rejectedForm}`
    ]) {
      const doc = parseDilDocument(source, true);
      expectContiguous(doc, source);
      expect(cardParts(doc)).toHaveLength(1);
      const literals = doc.parts.filter((part): part is DilLiteralPart => part.kind === 'literal');
      expect(literals).toHaveLength(1);
      expect(literals[0]!.reason).not.toBe('too-many-cards');
      expect(cardParts(doc)[0]!.card).toBeDefined();
    }
  });

  test('counts_compatibility_spellings_in_attribute_boundary_and_aggregate_point_budget', () => {
    const unknown22 = Array.from({ length: 22 }, (_, index) => `a${index}`).join(' ');
    const attributes24 =
      `<box><svg viewBox="0 0 10 10" width="100%" ${unknown22}>` +
      '<rect width={8} height={8}/></svg></box>';
    const doc24 = parseDilDocument(attributes24, true);
    expectLiteral(doc24, attributes24);
    expect(literalReason(doc24)).toBe('unknown-attribute');

    const unknown23 = Array.from({ length: 23 }, (_, index) => `a${index}`).join(' ');
    const attributes25 =
      `<box><svg viewBox="0 0 10 10" width="100%" ${unknown23}>` +
      '<rect width={8} height={8}/></svg></box>';
    const doc25 = parseDilDocument(attributes25, true);
    expectLiteral(doc25, attributes25);
    expect(literalReason(doc25)).toBe('too-many-attributes');

    const points = (count: number) =>
      Array.from({ length: count }, (_, index) => `${index},${index % 10}`).join(' ');
    const fullElement = `<polyline points="${points(DIL_LIMITS.maxPointsPerElement)}" fill="none" stroke="#abc"/>`;
    const fullCard =
      `<box><svg viewBox="0 0 100 100">${fullElement.repeat(DIL_LIMITS.maxPoints / DIL_LIMITS.maxPointsPerElement)}</svg></box>`;
    const overCard =
      '<box><svg viewBox="0 0 10 10"><polyline points="0,0 1,1" fill="none" stroke="accent"/></svg></box>';
    const pointsSource = `${fullCard}\n\n${overCard}`;
    const pointsDoc = parseDilDocument(pointsSource, true);
    expectContiguous(pointsDoc, pointsSource);
    expect(cardParts(pointsDoc)).toHaveLength(1);
    const literal = pointsDoc.parts.find((part): part is DilLiteralPart => part.kind === 'literal');
    expect(literal).toBeDefined();
    expect(literal!.reason).toBe('too-many-points');
    expect(literal!.start).toBe(fullCard.length + 2);
    expect(literal!.end).toBe(pointsSource.length);
  });

  test('honors_exact_byte_and_card_budget_boundaries_with_compatibility_content', () => {
    const encoder = new TextEncoder();
    const card = '<box><svg viewSection="nope" viewBox="0 0 10 10"><rect width={8} height={8} fill="#abc"/></svg></box>';
    const compatCard = card.replace(' viewSection="nope"', '');
    const prefix = `${compatCard}\n\n`;
    const rest = DIL_LIMITS.maxSourceBytes - encoder.encode(prefix).length;
    const atLimit = `${prefix}${'a'.repeat(rest)}`;
    expect(encoder.encode(atLimit).length).toBe(DIL_LIMITS.maxSourceBytes);
    const atDoc = parseDilDocument(atLimit, true);
    expectContiguous(atDoc, atLimit);
    expect(cardParts(atDoc)).toHaveLength(1);
    expect(atLimit.slice(cardParts(atDoc)[0]!.start, cardParts(atDoc)[0]!.end)).toBe(`${compatCard}\n`);

    const overLimit = `${atLimit}a`;
    const overDoc = parseDilDocument(overLimit, true);
    expect(cardParts(overDoc)).toHaveLength(0);
    expect(overDoc.parts).toHaveLength(1);
    expect(overDoc.parts[0]!.kind).toBe('markdown');

    const multibyte = `<box><text>${'😀'.repeat(23_000)}${'a'.repeat(40_000)}</text></box>`;
    expect(multibyte.length).toBeLessThanOrEqual(DIL_LIMITS.maxSourceBytes);
    expect(encoder.encode(multibyte).length).toBeGreaterThan(DIL_LIMITS.maxSourceBytes);
    expect(tryDilDocument(multibyte, true)).toBeNull();
    const multibyteDoc = parseDilDocument(multibyte, true);
    expect(cardParts(multibyteDoc)).toHaveLength(0);
    expect(multibyteDoc.parts[0]!.kind).toBe('markdown');

    const cards = Array.from(
      { length: DIL_LIMITS.maxCards },
      (_, index) =>
        `<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#abc"/></svg><text>${index}</text></box>`
    );
    const extra = '<box><text>лишняя</text></box>';
    const tail = 'Важный вывод в хвосте.';
    const cardsSource = `${cards.join('\n\n')}\n\n${extra}\n\n${tail}`;
    const cardsDoc = parseDilDocument(cardsSource, true);
    expectContiguous(cardsDoc, cardsSource);
    expect(cardParts(cardsDoc)).toHaveLength(DIL_LIMITS.maxCards);
    const literals = cardsDoc.parts.filter((part): part is DilLiteralPart => part.kind === 'literal');
    expect(literals).toHaveLength(1);
    expect(literals[0]!.reason).toBe('too-many-cards');
    expect(cardsSource.slice(literals[0]!.start, literals[0]!.end)).toBe(`${extra}\n\n${tail}`);
  });

  test('keeps_negative_contexts_and_mixed_markdown_on_the_ordinary_path', () => {
    const compat =
      '<box><svg width="100%" viewBox="0 0 20 20"><rect x="1" width="8" height="8" fill="#abc"/></svg></box>';
    const contexts = [
      '```html\n' + compat + '\n```',
      '~~~\n' + compat + '\n~~~',
      '> ' + compat,
      '- ' + compat,
      '1. ' + compat,
      '    ' + compat,
      '\\<box><text>экранировано</text></box>',
      '`' + compat + '`',
      'Вступление\n' + compat,
      '<svg width="100%" viewBox="0 0 20 20"><rect width={8} height={8}/></svg>',
      '<Box><text>чужой регистр</text></Box>'
    ];
    for (const source of contexts) {
      const doc = parseDilDocument(source, true);
      expectContiguous(doc, source);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts.filter((part) => part.kind === 'literal'), source).toHaveLength(0);
      expect(tryDilDocument(source, true), source).toBeNull();
    }

    const mixed = `До 🚀\r\n\r\n${compat.replace(/\n/g, '\r\n')}\r\n\r\n[ссылка][ref]\r\n\r\n[ref]: https://example.com/dil`;
    const mixedDoc = parseDilDocument(mixed, true);
    expectContiguous(mixedDoc, mixed);
    expect(cardParts(mixedDoc)).toHaveLength(1);
    const markdown = mixedDoc.parts.filter((entry): entry is DilMarkdownPart => entry.kind === 'markdown');
    expect(markdown).toHaveLength(2);
    expect(markdown[1]!.html).toContain('href="https://example.com/dil"');
  });
});
