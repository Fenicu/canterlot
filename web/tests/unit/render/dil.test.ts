import { describe, expect, test } from 'vitest';
import {
  DIL_LIMITS,
  parseDilDocument,
  tryDilDocument,
  type DilCard,
  type DilCardPart,
  type DilConditional,
  type DilDocument,
  type DilElement,
  type DilMarkdownPart,
  type DilLiteralPart,
  type DilPendingPart,
  type DilTextNode
} from '../../../src/lib/render/dil';

const FORM_DOCUMENT = [
  '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
  '{@body const [note, setNote] = DIL.useState("", { key: "note" })}',
  '<box gap={2}>',
  '  <title>Сравнение</title>',
  '  <radio-group value={choice} onChange={setChoice}>',
  '    <radio value="a">Локально</radio>',
  '    <radio value="b">На сервере</radio>',
  '  </radio-group>',
  '  {#if choice === "a"}',
  '    <text>Данные остаются на устройстве.</text>',
  '  {:else}',
  '    <text>Данные уходят на сервер.</text>',
  '  {/if}',
  '  <textarea value={note} placeholder="Заметка" rows={3} />',
  '  <button onClick={() => GenUI.issueNewTurn(`Выбрано: ${choice}`)}>В черновик</button>',
  '</box>'
].join('\n');

function cardParts(doc: DilDocument): DilCardPart[] {
  return doc.parts.filter((part): part is DilCardPart => part.kind === 'card');
}

function onlyCard(doc: DilDocument): DilCard {
  const parts = cardParts(doc);
  expect(parts).toHaveLength(1);
  return parts[0]!.card;
}

function childTag(node: DilElement, tag: string): DilElement {
  const found = node.children.find(
    (child): child is DilElement => child.kind === 'element' && child.tag === tag
  );
  expect(found, `нет узла <${tag}>`).toBeDefined();
  return found!;
}

function nodeText(node: DilElement): string {
  return node.children
    .map(child => (child.kind === 'text' ? child.text : child.kind === 'element' ? nodeText(child) : ''))
    .join('');
}

function literalReason(doc: DilDocument): string {
  const part = doc.parts.find(part => part.kind === 'literal');
  expect(part).toBeDefined();
  return (part as DilLiteralPart).reason;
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

describe('DIL document recognition', () => {
  test('a_standalone_root_becomes_one_card_with_a_typed_tree', () => {
    const source = '<box gap={2}><badge>OK</badge></box>';
    const doc = parseDilDocument(source, true);

    expect(doc.parts).toHaveLength(1);
    expect(doc.parts[0]).toMatchObject({ kind: 'card', start: 0, end: source.length });
    const card = onlyCard(doc);
    expect(card.root.tag).toBe('box');
    expect(card.root.attrs).toEqual([{ name: 'gap', value: { kind: 'number', value: 2 } }]);

    const badge = childTag(card.root, 'badge');
    expect(badge.children).toEqual([{ kind: 'text', text: 'OK' }]);
    expect(tryDilDocument(source, true)).not.toBeNull();
  });

  test('plain_markdown_stays_on_the_fast_path_and_keeps_its_html', () => {
    const source = '**Обычный** ответ с [ссылкой](https://example.com).';
    expect(tryDilDocument(source, true)).toBeNull();

    const doc = parseDilDocument(source, true);
    expect(doc.parts).toHaveLength(1);
    expect(doc.parts[0]!.kind).toBe('markdown');
    const part = doc.parts[0] as DilMarkdownPart;
    expect(part.html).toContain('<strong>Обычный</strong>');
    expect(part.html).toContain('href="https://example.com"');
  });

  test('markdown_before_and_after_a_card_keeps_its_context', () => {
    const source = '# Заголовок\n\n<box><text>Схема</text></box>\n\n- первый\n- второй';
    const doc = parseDilDocument(source, true);

    expectContiguous(doc, source);
    expect(cardParts(doc)).toHaveLength(1);
    const markdown = doc.parts.filter((part): part is DilMarkdownPart => part.kind === 'markdown');
    expect(markdown).toHaveLength(2);
    expect(markdown[0]!.html).toContain('<h1>Заголовок</h1>');
    expect(markdown[1]!.html).toContain('<li>первый</li>');
    expect(markdown[0]!.html).not.toContain('box');
    expect(markdown[1]!.html).not.toContain('box');
  });

  test('fences_quotes_indented_code_and_inline_code_never_open_a_card', () => {
    const source = [
      '```html',
      '<box><badge>OK</badge></box>',
      '```',
      '',
      '~~~',
      '<row><text>не карточка</text></row>',
      '~~~',
      '',
      '> <col><text>цитата</text></col>',
      '',
      '    <grid><text>код</text></grid>',
      '',
      '`<box>` и ``<row>``'
    ].join('\n');

    const doc = parseDilDocument(source, true);
    expect(cardParts(doc)).toHaveLength(0);
    expect(tryDilDocument(source, true)).toBeNull();
    expectContiguous(doc, source);
  });

  test('lists_escaped_tags_unclosed_fences_and_unclosed_inline_stay_markdown', () => {
    const nested = [
      '- <box><text>в списке</text></box>',
      '',
      '1. <row><text>нумерованный</text></row>',
      '',
      '\\<col><text>экранировано</text></col>',
      '',
      '`<grid><text>инлайн</text></grid>`'
    ].join('\n');
    for (const source of [nested, '```\n<box><text>незакрытая ограда</text></box>', '`<box><text>инлайн</text></box>']) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(tryDilDocument(source, true), source).toBeNull();
    }
  });

  test('a_card_needs_a_standalone_top_level_paragraph', () => {
    const source = 'Вступление\n<box><text>продолжение абзаца</text></box>';
    const doc = parseDilDocument(source, true);
    expect(cardParts(doc)).toHaveLength(0);
    expect(tryDilDocument(source, true)).toBeNull();
  });

  test('reference_definitions_resolve_on_both_sides_of_a_card', () => {
    const before = '[до][ref]\n\n<box><text>карточка</text></box>';
    const withDefinitionAfter = `${before}\n\n[ref]: https://example.com/a`;
    const afterDoc = parseDilDocument(withDefinitionAfter, true);
    const afterMarkdown = afterDoc.parts.find(
      (part): part is DilMarkdownPart => part.kind === 'markdown'
    );
    expect(afterMarkdown?.html).toContain('href="https://example.com/a"');

    const withDefinitionBefore = `[ref]: https://example.com/b\n\n<box><text>карточка</text></box>\n\n[после][ref]`;
    const beforeDoc = parseDilDocument(withDefinitionBefore, true);
    const markdownParts = beforeDoc.parts.filter(
      (part): part is DilMarkdownPart => part.kind === 'markdown'
    );
    expect(markdownParts[markdownParts.length - 1]!.html).toContain('href="https://example.com/b"');
  });

  test('literal_marker_text_after_entity_decoding_cannot_move_boundaries', () => {
    const noise = Array.from({ length: 200 }, (_, index) => `DILPART_${index}`).join(' ');
    const source = [
      'DILPART&#95;&#95;0~',
      '',
      noise,
      '',
      '<box><text>карточка</text></box>'
    ].join('\n');
    const doc = parseDilDocument(source, true);

    expect(cardParts(doc)).toHaveLength(1);
    expectContiguous(doc, source);
    const markdown = doc.parts.filter(
      (part): part is DilMarkdownPart => part.kind === 'markdown'
    );
    expect(markdown[0]!.html).toContain('DILPART__0~');
    expect(markdown[0]!.html).toContain('DILPART_199');
    expect(markdown[0]!.html).not.toContain('DILPART__0~</p>\n<box');
  });

  test('token_ranges_keep_shared_references_quotes_and_offsets', () => {
    const source =
      '> цитата с [ссылкой][ref]\n\n<box><text>карточка</text></box>\n\n[ref]: https://example.com/q';
    const doc = parseDilDocument(source, true);

    expectContiguous(doc, source);
    const card = cardParts(doc)[0]!;
    expect(source.slice(card.start, card.end)).toBe('<box><text>карточка</text></box>\n');
    const markdown = doc.parts.filter(
      (part): part is DilMarkdownPart => part.kind === 'markdown'
    );
    expect(markdown[0]!.html).toContain('<blockquote>');
    expect(markdown[0]!.html).toContain('href="https://example.com/q"');
  });

  test('excess_candidates_become_one_escaped_tail_after_the_card_limit', () => {
    const blocks = Array.from(
      { length: DIL_LIMITS.maxCards + 20 },
      (_, index) => `<box><text>${index}</text></box>`
    );
    const starts: number[] = [];
    let cursor = 0;
    for (const block of blocks) {
      starts.push(cursor);
      cursor += block.length + 2;
    }
    const source = blocks.join('\n\n');
    const doc = parseDilDocument(source, true);

    expectContiguous(doc, source);
    expect(cardParts(doc)).toHaveLength(DIL_LIMITS.maxCards);
    const literals = doc.parts.filter(
      (part): part is DilLiteralPart => part.kind === 'literal'
    );
    expect(literals).toHaveLength(1);
    expect(literals[0]!.reason).toBe('too-many-cards');
    expect(literals[0]!.start).toBe(starts[DIL_LIMITS.maxCards]);
    expect(literals[0]!.end).toBe(source.length);
    expect(literals[0]!.html).toContain('&lt;box&gt;');
    expect(doc.parts.length).toBeLessThan(2 * DIL_LIMITS.maxCards + 4);
  });

  test('oversized_input_is_skipped_before_dil_work', () => {
    const huge = `<box>${'a'.repeat(DIL_LIMITS.maxSourceBytes)}</box>`;
    expect(tryDilDocument(huge, true)).toBeNull();
    const doc = parseDilDocument(huge, true);
    expect(cardParts(doc)).toHaveLength(0);
    expect(doc.parts).toHaveLength(1);
    expect(doc.parts[0]!.kind).toBe('markdown');
  });

  test('crlf_keeps_original_utf16_offsets', () => {
    const source = 'До\r\n\r\n<box>\r\n  <text>Привет</text>\r\n</box>\r\n\r\nПосле';
    const doc = parseDilDocument(source, true);

    expectContiguous(doc, source);
    const card = cardParts(doc)[0]!;
    expect(source.slice(card.start, card.end)).toBe('<box>\r\n  <text>Привет</text>\r\n</box>\r\n');
    expect(nodeText(childTag(card.card.root, 'text'))).toBe('Привет');
  });

  test('every_prefix_is_safe_and_keeps_the_source_contiguous', () => {
    const source = `${FORM_DOCUMENT}\n\nПосле карточки.\n\nАбзац с \`<box>\` в коде.`;

    for (const final of [false, true]) {
      for (let end = 0; end <= source.length; end += 1) {
        const prefix = source.slice(0, end);
        const doc = parseDilDocument(prefix, final);
        expectContiguous(doc, prefix);
        for (const part of doc.parts) {
          if (part.kind === 'card') {
            expect(part.card.root.kind).toBe('element');
          }
          if (part.kind === 'literal' || part.kind === 'pending') {
            expect(part.html).not.toContain('<box>');
          }
        }
      }
    }
  });

  test('streaming_stays_pending_until_a_boundary_or_the_final_snapshot', () => {
    const pending = parseDilDocument('<box><text>хвост', false);
    expect(pending.parts).toHaveLength(1);
    expect(pending.parts[0]!.kind).toBe('pending');
    expect((pending.parts[0] as DilPendingPart).reason).toBe('incomplete');

    const completeInStream = parseDilDocument('<box><text>готово</text></box>', false);
    expect(completeInStream.parts[0]!.kind).toBe('pending');

    const completeWithBoundary = parseDilDocument('<box><text>готово</text></box>\n\n', false);
    expect(cardParts(completeWithBoundary)).toHaveLength(1);

    const invalidated = parseDilDocument('<box><text>готово</text></box>\n<bad>', false);
    expect(invalidated.parts[0]!.kind).toBe('literal');
    expect((invalidated.parts[0] as DilLiteralPart).reason).toBe('unexpected');

    const partialDeclaration = parseDilDocument(
      '{@body const [choice, setChoice] = DIL.useState("a"',
      false
    );
    expect(partialDeclaration.parts[0]!.kind).toBe('pending');

    const partialDeclarationWithBoundary = parseDilDocument(
      '{@body const [choice, setChoice] = DIL.useState("a"\n\n',
      false
    );
    expect(partialDeclarationWithBoundary.parts[0]!.kind).toBe('literal');
    expect((partialDeclarationWithBoundary.parts[0] as DilLiteralPart).reason).toBe(
      'invalid-declaration'
    );

    const final = parseDilDocument('<box><text>готово</text></box>', true);
    expect(cardParts(final)).toHaveLength(1);

    const closedByBlankLine = parseDilDocument('<box><text>хвост\n\nследующий абзац', false);
    expect(closedByBlankLine.parts[0]!.kind).toBe('literal');
    expect((closedByBlankLine.parts[0] as DilLiteralPart).reason).toBe('unclosed');

    const finalIncomplete = parseDilDocument('<box><text>хвост', true);
    expect(finalIncomplete.parts[0]!.kind).toBe('literal');
    expect((finalIncomplete.parts[0] as DilLiteralPart).reason).toBe('unclosed');
  });

  test('a_rejected_card_is_one_escaped_literal_without_a_second_search', () => {
    const source = [
      '<box>',
      '  <unknown />',
      '  <text>внутри</text>',
      '  <box><text>вложенный кандидат</text></box>',
      '</box>'
    ].join('\n');
    const doc = parseDilDocument(source, true);

    expect(cardParts(doc)).toHaveLength(0);
    expect(doc.parts).toHaveLength(1);
    const literal = doc.parts[0] as DilLiteralPart;
    expect(literal.kind).toBe('literal');
    expect(literal.reason).toBe('unknown-tag');
    expect(literal.html).toContain('&lt;unknown /&gt;');
    expect(literal.html).toContain('&lt;box&gt;');
    expect(literal.html).not.toContain('<box>');
    expect(literal.end - literal.start).toBe(source.length);
  });
});

describe('DIL tree validation', () => {
  test('attributes_and_semantic_variants_are_typed', () => {
    const source =
      '<box gap={3} padding={1} align="center" wrap border>' +
      '<title size="lg" color="accent">Заголовок</title>' +
      '<text tabularNums>1 234</text>' +
      '<badge variant="soft" color="success">готово</badge>' +
      '</box>';
    const card = onlyCard(parseDilDocument(source, true));

    expect(card.root.attrs).toEqual([
      { name: 'gap', value: { kind: 'number', value: 3 } },
      { name: 'padding', value: { kind: 'number', value: 1 } },
      { name: 'align', value: { kind: 'string', value: 'center' } },
      { name: 'wrap', value: { kind: 'boolean', value: true } },
      { name: 'border', value: { kind: 'boolean', value: true } }
    ]);
    expect(childTag(card.root, 'title').attrs).toEqual([
      { name: 'size', value: { kind: 'string', value: 'lg' } },
      { name: 'color', value: { kind: 'string', value: 'accent' } }
    ]);
    expect(childTag(card.root, 'text').attrs).toEqual([
      { name: 'tabularNums', value: { kind: 'boolean', value: true } }
    ]);
    expect(childTag(card.root, 'badge').attrs).toEqual([
      { name: 'variant', value: { kind: 'string', value: 'soft' } },
      { name: 'color', value: { kind: 'string', value: 'success' } }
    ]);
  });

  test('accepts_the_medium_weight_in_a_stored_card_and_keeps_adjacent_markdown', () => {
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
    const doc = parseDilDocument(source, true);

    expectContiguous(doc, source);
    const card = onlyCard(doc);
    expect(nodeText(childTag(card.root, 'text'))).toBe('Сводка');
    expect(childTag(card.root, 'text').attrs).toEqual([
      { name: 'weight', value: { kind: 'string', value: 'medium' } }
    ]);
    const markdown = doc.parts.find(
      (part): part is DilMarkdownPart => part.kind === 'markdown'
    );
    expect(markdown?.html).toContain('<strong>Markdown</strong>');
    expect(markdown?.html).not.toContain('weight');
  });

  test('keeps_the_existing_weight_values_and_rejects_anything_else', () => {
    for (const weight of ['normal', 'semibold', 'bold', 'medium']) {
      const card = onlyCard(
        parseDilDocument(`<box><text weight="${weight}">x</text></box>`, true)
      );
      expect(childTag(card.root, 'text').attrs).toEqual([
        { name: 'weight', value: { kind: 'string', value: weight } }
      ]);
    }

    const negative = [
      '<box><text weight="black">x</text></box>',
      '<box><text weight="600">x</text></box>',
      '<box><text weight="medium; background:url(https://example.com/x)">x</text></box>',
      '<box><text weight={medium}>x</text></box>'
    ];
    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      const literal = doc.parts[0] as DilLiteralPart;
      expect(literal.kind, source).toBe('literal');
      expect(literal.reason, source).toBe('invalid-attribute');
      expect(literal.html, source).not.toContain('<text');
    }
  });

  test('unknown_tags_attributes_enums_and_raw_html_reject_the_card', () => {
    const cases: Array<[string, string]> = [
      ['<box><script>alert(1)</script></box>', 'unknown-tag'],
      ['<box><img src="x" onerror="alert(1)"></box>', 'unknown-tag'],
      ['<box style="color: red">x</box>', 'unknown-attribute'],
      ['<box color="chartreuse">x</box>', 'invalid-attribute'],
      ['<box gap={-1}>x</box>', 'invalid-attribute'],
      ['<box gap="2">x</box>', 'invalid-attribute'],
      ['<box><text>незакрыто</box>', 'invalid-tree'],
      ['<box></row>', 'invalid-tree'],
      ['<box><text>x</text></box><box></box>', 'unexpected'],
      ['<box/>', 'invalid-tree']
    ];

    for (const [source, reason] of cases) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc)).toHaveLength(0);
      const literal = doc.parts[0] as DilLiteralPart;
      expect(literal.kind).toBe('literal');
      expect(literal.reason, source).toBe(reason);
      expect(literal.html).not.toContain('<script');
      expect(literal.html).not.toContain('<img');
    }
  });

  test('duplicate_names_attributes_and_keys_reject_the_card', () => {
    const duplicateVariable = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      '{@body const [choice, setOther] = DIL.useState("b", { key: "other" })}',
      '<box><text>x</text></box>'
    ].join('\n');
    expect((parseDilDocument(duplicateVariable, true).parts[0] as DilLiteralPart).reason).toBe(
      'duplicate-name'
    );

    const duplicateSetter = [
      '{@body const [a, setChoice] = DIL.useState("a", { key: "a" })}',
      '{@body const [b, setChoice] = DIL.useState("b", { key: "b" })}',
      '<box><text>x</text></box>'
    ].join('\n');
    expect((parseDilDocument(duplicateSetter, true).parts[0] as DilLiteralPart).reason).toBe(
      'duplicate-name'
    );

    const duplicateKey = [
      '{@body const [a, setA] = DIL.useState("a", { key: "same" })}',
      '{@body const [b, setB] = DIL.useState("b", { key: "same" })}',
      '<box><text>x</text></box>'
    ].join('\n');
    expect((parseDilDocument(duplicateKey, true).parts[0] as DilLiteralPart).reason).toBe(
      'duplicate-name'
    );

    const duplicateAttribute = '<box gap={1} gap={2}><text>x</text></box>';
    expect((parseDilDocument(duplicateAttribute, true).parts[0] as DilLiteralPart).reason).toBe(
      'duplicate-attribute'
    );
  });

  test('conditionals_only_allow_equality_of_a_declared_field_and_a_literal', () => {
    const declarations = '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n';
    const valid = `${declarations}<box>{#if choice === "a"}<text>да</text>{:else}<text>нет</text>{/if}</box>`;
    const card = onlyCard(parseDilDocument(valid, true));
    const conditional = card.root.children.find(
      (child): child is DilConditional => child.kind === 'conditional'
    );
    expect(conditional?.condition).toEqual({ variable: 'choice', operator: '===', literal: 'a' });
    const positive = conditional?.consequent.find(
      (child): child is DilElement => child.kind === 'element' && child.tag === 'text'
    );
    expect(positive && nodeText(positive)).toBe('да');

    const unknownBranch = `${declarations}<box>{#if choice === "a"}<text>да</text>{:else if choice === "b"}<text>нет</text>{/if}</box>`;
    expect((parseDilDocument(unknownBranch, true).parts[0] as DilLiteralPart).reason).toBe(
      'unknown-condition'
    );

    const unknownVariable = '<box>{#if choice === "a"}<text>да</text>{/if}</box>';
    expect((parseDilDocument(unknownVariable, true).parts[0] as DilLiteralPart).reason).toBe(
      'unknown-condition'
    );

    const propertyAccess = `${declarations}<box>{#if choice.length === "a"}<text>да</text>{/if}</box>`;
    expect((parseDilDocument(propertyAccess, true).parts[0] as DilLiteralPart).reason).toBe(
      'unknown-condition'
    );
  });

  test('conditional_and_inactive_branch_nesting_count_against_depth', () => {
    const declaration =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n';

    let active = '';
    let inactive = '';
    for (let index = 0; index < DIL_LIMITS.maxDepth; index += 1) {
      active = `{#if choice === "a"}${active}{:else}{/if}`;
      inactive = `{#if choice === "a"}{:else}${inactive}{/if}`;
    }

    for (const body of [active, inactive]) {
      const doc = parseDilDocument(`${declaration}<box>${body}</box>`, true);
      expect(cardParts(doc)).toHaveLength(0);
      expect(literalReason(doc)).toBe('too-deep');
    }
  });

  test('parent_child_grammar_rejects_cross_context_content', () => {
    const declaration =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n';
    const button = '<button onClick={() => GenUI.issueNewTurn("x")}>A</button>';
    const positive =
      `${declaration}<box><svg viewBox="0 0 10 10"><g>` +
      '<circle cx={5} cy={5} r={4} fill="accent" />' +
      '<text x={5} y={6} text-anchor="middle">A</text></g></svg></box>';
    expect(cardParts(parseDilDocument(positive, true))).toHaveLength(1);

    const cases = [
      `${declaration}<box><svg viewBox="0 0 10 10"><circle cx={1} cy={1} r={1}><text x={1} y={1}>x</text></circle></svg></box>`,
      `${declaration}<box><svg viewBox="0 0 10 10"><text x={1} y={1}><bold>x</bold></text></svg></box>`,
      `${declaration}<box><svg viewBox="0 0 10 10"><g><box><text>x</text></box></g></svg></box>`,
      `${declaration}<box><svg viewBox="0 0 10 10"><g><text x={1} y={1}><button onClick={() => GenUI.issueNewTurn("x")}>x</button></text></g></svg></box>`,
      `${declaration}<box><radio value="a">A</radio></box>`,
      `${declaration}<box><radio-group value={choice} onChange={setChoice}><radio value="a">${button}</radio></radio-group></box>`,
      `${declaration}<box>${button.replace('A</button>', '<radio value="a">A</radio></button>')}</box>`,
      `${declaration}<box><grid columns={2}><text>x</text></grid></box>`,
      `${declaration}<box><radio-group value={choice} onChange={setChoice}>просто текст<radio value="a">A</radio></radio-group></box>`,
      `${declaration}<box><icon name="check"><text>x</text></icon></box>`
    ];

    for (const source of cases) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(literalReason(doc), source).toBe('invalid-tree');
    }
  });

  test('radio_group_and_textarea_bindings_match_one_declaration', () => {
    const declarations =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n' +
      '{@body const [note, setNote] = DIL.useState("", { key: "note" })}\n';

    const positive =
      `${declarations}<box>` +
      '<radio-group value={choice} onChange={setChoice}>' +
      '<radio value="a">A</radio><radio value="b">B</radio>' +
      '</radio-group>' +
      '<textarea value={note} onChange={setNote} />' +
      '<textarea value={note} />' +
      '</box>';
    expect(cardParts(parseDilDocument(positive, true))).toHaveLength(1);

    const cases = [
      `${declarations}<box><radio-group onChange={setChoice}><radio value="a">A</radio></radio-group></box>`,
      `${declarations}<box><radio-group value={choice}><radio value="a">A</radio></radio-group></box>`,
      `${declarations}<box><radio-group value={choice} onChange={setNote}><radio value="a">A</radio></radio-group></box>`,
      `${declarations}<box><radio-group value={choice} onChange={setChoice}><radio value="a">A</radio><radio value="a">B</radio></radio-group></box>`,
      `${declarations}<box><textarea value={note} onChange={setChoice} /></box>`
    ];

    expect(literalReason(parseDilDocument(cases[0]!, true))).toBe('invalid-attribute');
    expect(literalReason(parseDilDocument(cases[1]!, true))).toBe('invalid-attribute');
    expect(literalReason(parseDilDocument(cases[2]!, true))).toBe('invalid-attribute');
    expect(literalReason(parseDilDocument(cases[3]!, true))).toBe('duplicate-value');
    expect(literalReason(parseDilDocument(cases[4]!, true))).toBe('invalid-attribute');
  });

  test('state_and_setter_names_share_one_identifier_namespace', () => {
    const cases = [
      '{@body const [a, a] = DIL.useState("", { key: "a" })}\n<box><text>x</text></box>',
      '{@body const [a, setA] = DIL.useState("", { key: "a" })}\n{@body const [setA, setB] = DIL.useState("", { key: "b" })}\n<box><text>x</text></box>',
      '{@body const [a, setA] = DIL.useState("", { key: "a" })}\n{@body const [b, a] = DIL.useState("", { key: "b" })}\n<box><text>x</text></box>'
    ];

    for (const source of cases) {
      expect(literalReason(parseDilDocument(source, true)), source).toBe('duplicate-name');
    }
  });

  test('suggestion_envelope_rejects_escapes_and_extra_backticks', () => {
    const declaration =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n';
    const button = (argument: string) =>
      `${declaration}<box><button onClick={() => GenUI.issueNewTurn(${argument})}>x</button></box>`;

    expect(cardParts(parseDilDocument(button('`Выбрано: ${choice}`'), true))).toHaveLength(1);
    expect(cardParts(parseDilDocument(button('"Просто строка"'), true))).toHaveLength(1);

    const negative = [
      button('`x` + `y`'),
      declaration +
        '<box><button onClick={() => GenUI.issueNewTurn(`a \\${choice}`)}>x</button></box>',
      declaration +
        '<box><button onClick={() => GenUI.issueNewTurn("a \\ b")}>x</button></box>',
      button('`a ${choice} ${unknown}`'),
      declaration +
        '<box><button onClick={() => GenUI.issueNewTurn("x"); globalThis.__dilPwned = true}>x</button></box>'
    ];

    for (const source of negative) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
    expect((globalThis as { __dilPwned?: boolean }).__dilPwned).toBeUndefined();
  });

  test('reference_syntax_aliases_and_semantic_tokens_are_supported', () => {
    const declarations =
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n' +
      '{@body const [note, setNote] = DIL.useState("", { key: "note" })}\n';
    const source = [
      declarations.trimEnd(),
      '<box background="surface-secondary" radius="lg" border padding={3} gap={2}>',
      '  <grid columns={2} gap={1}>',
      '    <grid-item span={1}><badge color="success">OK</badge></grid-item>',
      '  </grid>',
      '  <textarea value={note} onChange={setNote} placeholder="Заметка" rows={3} />',
      '</box>'
    ].join('\n');

    const legacy = `${declarations}<box><grid cols={2}><grid-item span={1} /></grid></box>`;
    expect(cardParts(parseDilDocument(legacy, true))).toHaveLength(1);

    const card = onlyCard(parseDilDocument(source, true));
    expect(card.root.attrs).toEqual([
      { name: 'background', value: { kind: 'string', value: 'surface-secondary' } },
      { name: 'radius', value: { kind: 'string', value: 'lg' } },
      { name: 'border', value: { kind: 'boolean', value: true } },
      { name: 'padding', value: { kind: 'number', value: 3 } },
      { name: 'gap', value: { kind: 'number', value: 2 } }
    ]);
    const grid = childTag(card.root, 'grid');
    expect(grid.attrs).toEqual([
      { name: 'columns', value: { kind: 'number', value: 2 } },
      { name: 'gap', value: { kind: 'number', value: 1 } }
    ]);
    const textarea = childTag(card.root, 'textarea');
    expect(textarea.attrs).toEqual([
      { name: 'value', value: { kind: 'variable', name: 'note' } },
      { name: 'onChange', value: { kind: 'handler', name: 'setNote' } },
      { name: 'placeholder', value: { kind: 'string', value: 'Заметка' } },
      { name: 'rows', value: { kind: 'number', value: 3 } }
    ]);

    const negative: Array<[string, string]> = [
      [`${declarations}<box><grid cols={2} columns={2}><grid-item span={1} /></grid></box>`, 'invalid-attribute'],
      [`${declarations}<box background="url(x)">x</box>`, 'invalid-attribute'],
      [`${declarations}<box radius="12px">x</box>`, 'invalid-attribute'],
      [`${declarations}<box constructor={1}>x</box>`, 'unknown-attribute'],
      [`${declarations}<box toString="x">x</box>`, 'unknown-attribute'],
      [`${declarations}<box><grid columns={0}><grid-item span={1} /></grid></box>`, 'invalid-attribute'],
      [`${declarations}<box padding={999}>x</box>`, 'invalid-attribute'],
      [`${declarations}<box><svg viewBox="0 0 10 10"><rect width={99999} height={10} /></svg></box>`, 'invalid-attribute']
    ];

    for (const [badSource, reason] of negative) {
      expect(literalReason(parseDilDocument(badSource, true)), badSource).toBe(reason);
    }
  });

  test('form_declarations_and_fields_are_typed_data', () => {
    const card = onlyCard(parseDilDocument(FORM_DOCUMENT, true));

    expect(card.declarations).toEqual([
      { name: 'choice', setter: 'setChoice', initial: 'a', key: 'choice' },
      { name: 'note', setter: 'setNote', initial: '', key: 'note' }
    ]);

    const group = childTag(card.root, 'radio-group');
    expect(group.attrs).toEqual([
      { name: 'value', value: { kind: 'variable', name: 'choice' } },
      { name: 'onChange', value: { kind: 'handler', name: 'setChoice' } }
    ]);
    const radios = group.children.filter(
      (child): child is DilElement => child.kind === 'element' && child.tag === 'radio'
    );
    expect(radios).toHaveLength(2);
    expect(radios[0]!.attrs).toEqual([{ name: 'value', value: { kind: 'string', value: 'a' } }]);
    expect(nodeText(radios[0]!)).toBe('Локально');
    expect(nodeText(radios[1]!)).toBe('На сервере');

    const textarea = childTag(card.root, 'textarea');
    expect(textarea.attrs).toEqual([
      { name: 'value', value: { kind: 'variable', name: 'note' } },
      { name: 'placeholder', value: { kind: 'string', value: 'Заметка' } },
      { name: 'rows', value: { kind: 'number', value: 3 } }
    ]);

    const button = childTag(card.root, 'button');
    expect(button.attrs).toEqual([
      {
        name: 'onClick',
        value: {
          kind: 'suggestion',
          template: {
            parts: [
              { kind: 'text', text: 'Выбрано: ' },
              { kind: 'value', name: 'choice' }
            ]
          }
        }
      }
    ]);
  });

  test('unsupported_expressions_and_arbitrary_code_reject_the_card', () => {
    const declarations = '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}\n';
    const cases = [
      `${declarations}<box><button onClick={() => GenUI.issueNewTurn("x"); alert(1)}>x</button></box>`,
      `${declarations}<box><button onClick={() => GenUI.issueNewTurn(choice)}>x</button></box>`,
      `${declarations}<box><textarea value={choice.length} /></box>`,
      `${declarations}<box><radio-group onChange={() => setChoice("b")} /></box>`,
      `${declarations}<box>{#if choice !== "a"}<text>x</text>{/if}</box>`,
      '<box><text>{choice}</text></box>',
      '<box><text value={1 + 1}>x</text></box>'
    ];

    for (const source of cases) {
      const doc = parseDilDocument(source, true);
      expect(cardParts(doc), source).toHaveLength(0);
      expect(doc.parts[0]!.kind, source).toBe('literal');
    }
  });

  test('svg_is_limited_to_geometry_and_tests_its_points_budget', () => {
    const valid =
      '<box><svg viewBox="0 0 200 80"><line x1={0} y1={40} x2={200} y2={40} stroke="muted" />' +
      '<polyline points="0,40 40,20 80,40" fill="none" stroke="accent" />' +
      '<text x={100} y={20} text-anchor="middle">Итог</text></svg></box>';
    const card = onlyCard(parseDilDocument(valid, true));
    const svg = childTag(card.root, 'svg');
    expect(svg.attrs).toEqual([{ name: 'viewBox', value: { kind: 'string', value: '0 0 200 80' } }]);
    expect(childTag(svg, 'polyline').attrs).toContainEqual({
      name: 'points',
      value: { kind: 'string', value: '0,40 40,20 80,40' }
    });

    const path = '<box><svg viewBox="0 0 10 10"><path d="M0 0" /></svg></box>';
    expect((parseDilDocument(path, true).parts[0] as DilLiteralPart).reason).toBe('unknown-tag');

    const external = '<box><svg viewBox="0 0 10 10"><text href="https://example.com">x</text></svg></box>';
    expect((parseDilDocument(external, true).parts[0] as DilLiteralPart).reason).toBe(
      'unknown-attribute'
    );

    const tooManyPoints = `<box><svg viewBox="0 0 10 10"><polyline points="${Array.from(
      { length: DIL_LIMITS.maxPointsPerElement + 1 },
      (_, index) => `${index},0`
    ).join(' ')}" /></svg></box>`;
    expect((parseDilDocument(tooManyPoints, true).parts[0] as DilLiteralPart).reason).toBe(
      'too-many-points'
    );
  });

  test('a_blank_line_inside_a_codeblock_ends_the_first_version_card', () => {
    const source = '<box><CodeBlock>строка\n\nвторая</CodeBlock></box>';
    const doc = parseDilDocument(source, true);
    expect(cardParts(doc)).toHaveLength(0);
    expect(doc.parts[0]!.kind).toBe('literal');
    expect((doc.parts[0] as DilLiteralPart).reason).toBe('unclosed');
  });

  test('void_elements_must_be_self_closing', () => {
    const valid = '<box><divider orientation="horizontal" /><text>x</text></box>';
    expect(onlyCard(parseDilDocument(valid, true)).root.children).toHaveLength(2);

    const paired = '<box><divider>x</divider></box>';
    expect((parseDilDocument(paired, true).parts[0] as DilLiteralPart).reason).toBe('invalid-tree');
  });

  test('codeblock_text_is_literal_including_tags_and_braces', () => {
    const source =
      '<box><CodeBlock language="html"><box>{#if x}<badge>не тег</badge>{/if}</box></CodeBlock></box>';
    const card = onlyCard(parseDilDocument(source, true));
    const block = childTag(card.root, 'CodeBlock');
    expect(block.attrs).toEqual([{ name: 'language', value: { kind: 'string', value: 'html' } }]);
    expect(block.children).toEqual([
      { kind: 'text', text: '<box>{#if x}<badge>не тег</badge>{/if}</box>' }
    ]);
  });

  test('long_unicode_is_preserved_and_oversized_input_skips_dil', () => {
    const longText = '😀'.repeat(5_000) + '漢字'.repeat(2_000);
    const card = onlyCard(
      parseDilDocument(`<box><text>${longText}</text></box>`, true)
    );
    expect((childTag(card.root, 'text').children[0] as DilTextNode).text).toBe(longText);

    const oversized = `<box><text>${'😀'.repeat(40_000)}</text></box>`;
    expect(tryDilDocument(oversized, true)).toBeNull();
    const doc = parseDilDocument(oversized, true);
    expect(cardParts(doc)).toHaveLength(0);
    expect(doc.parts[0]!.kind).toBe('markdown');
  });

  test('document_limits_reject_without_throwing', () => {
    const deep = `${'<box>'.repeat(DIL_LIMITS.maxDepth + 2)}<text>x</text>${'</box>'.repeat(
      DIL_LIMITS.maxDepth + 2
    )}`;
    expect((parseDilDocument(deep, true).parts[0] as DilLiteralPart).reason).toBe('too-deep');

    const manyCards = Array.from(
      { length: DIL_LIMITS.maxCards + 1 },
      (_, index) => `<box><text>${index}</text></box>`
    ).join('\n\n');
    const manyCardsDoc = parseDilDocument(manyCards, true);
    expect(cardParts(manyCardsDoc)).toHaveLength(DIL_LIMITS.maxCards);
    expect(manyCardsDoc.parts.at(-1)!.kind).toBe('literal');
    expect((manyCardsDoc.parts.at(-1) as DilLiteralPart).reason).toBe('too-many-cards');

    const manyNodes = `<box>${'<text>x</text>'.repeat(DIL_LIMITS.maxNodes)}</box>`;
    expect((parseDilDocument(manyNodes, true).parts[0] as DilLiteralPart).reason).toBe(
      'too-many-nodes'
    );

    const declarations = Array.from(
      { length: DIL_LIMITS.maxFields + 1 },
      (_, index) =>
        `{@body const [v${index}, setV${index}] = DIL.useState("", { key: "k${index}" })}`
    ).join('\n');
    expect(
      (parseDilDocument(`${declarations}\n<box><text>x</text></box>`, true).parts[0] as DilLiteralPart)
        .reason
    ).toBe('too-many-fields');

    const tooManyAttributes = `<box ${Array.from(
      { length: DIL_LIMITS.maxAttributes + 1 },
      (_, index) => `a${index}`
    ).join(' ')} />`;
    expect((parseDilDocument(tooManyAttributes, true).parts[0] as DilLiteralPart).reason).toBe(
      'too-many-attributes'
    );
  });

  test('literal_and_pending_parts_never_contain_raw_markup', () => {
    const literal = parseDilDocument('<box><script>alert(1)</script></box>', true).parts[0] as DilLiteralPart;
    expect(literal.html).toContain('&lt;script&gt;');
    expect(literal.html).not.toContain('<script>');

    const pending = parseDilDocument('<box>\n  <text>без закрытия', false).parts[0] as DilPendingPart;
    expect(pending.kind).toBe('pending');
    expect(pending.html).toContain('&lt;box&gt;');
    expect(pending.html).not.toContain('<box>');
  });
});
