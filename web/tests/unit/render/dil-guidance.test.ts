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
