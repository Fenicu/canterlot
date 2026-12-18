import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import {
  safeInlineInsert,
  terminalMarker,
  validateInlineView,
  type InlineSuggestionBlock,
  type InlineSuggestionView
} from '#lib/composer/inlineSuggestion.js';
import { standaloneTopLevelParagraph } from '#lib/render/dil/document.js';
import { parseDilDocument, type DilCardPart } from '#lib/render/dil/index.js';

const INLINE_ASSET = readFileSync(
  '../crates/canterlot-worker/src/adapter/inline_next_guidance.txt',
  'utf8'
);
const DIL_ASSET = readFileSync(
  '../crates/canterlot-worker/src/adapter/dil_guidance.txt',
  'utf8'
);

function inlineExamples(asset: string): string[] {
  return asset
    .split('\n')
    .filter(
      (line) =>
        line.startsWith('⟦next: ') &&
        line.endsWith('⟧') &&
        !line.includes('<') &&
        !line.includes('>')
    );
}

function dilSample(asset: string, name: string): string {
  const pattern = new RegExp(
    `\\[\\[DIL-SAMPLE:${name}\\]\\]\\n([\\s\\S]*?)\\n\\[\\[/DIL-SAMPLE\\]\\]`
  );
  const match = pattern.exec(asset);
  expect(match, name).not.toBeNull();
  return match![1]!.trim();
}

const BLOCK: InlineSuggestionBlock = {
  id: '00000000-0000-4000-8000-000000000101',
  rev: 7,
  text: 'Ответ.\n\n⟦next: Проверить 日本語 и 🚀.⟧',
  state: 'final',
  kind: 'text',
  mainAssistantText: true,
  parentId: null,
  agent: 'main',
  truncated: false,
  sawGap: false,
  revisionGap: false,
  rewoundBy: null
};

const SOURCE = {
  block_id: BLOCK.id,
  block_revision: BLOCK.rev,
  execution_id: '00000000-0000-4000-8000-000000000201',
  execution_generation: 3,
  input_command_id: '00000000-0000-4000-8000-000000000301',
  input_id: '00000000-0000-4000-8000-000000000401',
  consent_revision: 5
};

function view(patch: Partial<InlineSuggestionView> = {}): InlineSuggestionView {
  const marker = terminalMarker(BLOCK.text)!;
  return {
    block_id: BLOCK.id,
    revision: BLOCK.rev,
    suggestion: {
      text: marker.text,
      start: marker.start,
      end: marker.end,
      source: { ...SOURCE }
    },
    insert: null,
    ...patch
  };
}

function bytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

describe('terminalMarker', () => {
  it('finds the exact terminal phrase and its UTF-8 byte bounds', () => {
    const marker = terminalMarker(BLOCK.text)!;
    expect(marker.text).toBe('Проверить 日本語 и 🚀.');
    expect(marker.start).toBe(bytes('Ответ.\n\n⟦next: '));
    expect(marker.end).toBe(marker.start + bytes(marker.text));
    expect(marker.display).toBe('Ответ.');
    // Перевод строки в конце ответа не мешает.
    expect(terminalMarker(`${BLOCK.text}\n`)?.text).toBe(marker.text);
  });

  it('keeps a closed code block before the marker as Markdown', () => {
    const text = 'Пример:\n\n```text\nстрока\n```\n\n⟦next: Продолжить.⟧';
    expect(terminalMarker(text)?.display).toBe('Пример:\n\n```text\nстрока\n```');
  });

  it('rejects ordinary prose without asking the hub', () => {
    expect(terminalMarker('Обычный ответ без подсказки.')).toBeNull();
    expect(terminalMarker('')).toBeNull();
  });

  it('rejects malformed markers and ambiguous terminal paragraphs', () => {
    for (const text of [
      '⟦next: Без ответа.⟧',
      'Ответ.\n⟦next: Без пустой строки.⟧',
      'Ответ.\n\n\n⟦next: Лишняя пустая строка.⟧',
      'Ответ.\n\n ⟦next: Отступ.⟧',
      'Ответ.\n\n> ⟦next: Цитата.⟧',
      'Ответ.\n\n⟦next:  Два пробела.⟧',
      'Ответ.\n\n⟦next: Край. ⟧',
      'Ответ.\n\n⟦next: Одна.⟧\n\n⟦next: Вторая.⟧',
      'Ответ.\n\n⟦next: Старая.⟧\nхвост',
      'Ответ.\n\n⟦next: Перевод\nстроки.⟧',
      'Ответ.\n\n⟦next: Таб\tвнутри.⟧',
      'Ответ.\n\n⟦next: Невидимый\u202eхвост.⟧',
      'Ответ.\n\n```\n⟦next: В коде.⟧\n```',
      'Ответ.\n\n~~~\nкод\n\n⟦next: В коде без закрытия.⟧',
      '\n\n⟦next: Без ответа.⟧',
      '   \n\n⟦next: Только пробелы.⟧',
      'Ответ.\n\n⟦next: /команда.⟧',
      'Ответ.\n\n⟦next: !команда.⟧'
    ]) {
      expect(terminalMarker(text), text).toBeNull();
    }
  });

  it('rejects CRLF marker lines instead of guessing byte bounds', () => {
    expect(terminalMarker('Ответ.\r\n\r\n⟦next: Продолжить.⟧')).toBeNull();
  });

  it('limits the phrase to 512 UTF-8 bytes', () => {
    expect(terminalMarker(`Ответ.\n\n⟦next: ${'я'.repeat(256)}⟧`)).not.toBeNull();
    expect(terminalMarker(`Ответ.\n\n⟦next: ${'я'.repeat(257)}⟧`)).toBeNull();
  });
});

describe('validateInlineView', () => {
  it('accepts a verified projection with multibyte byte offsets', () => {
    const projection = validateInlineView(BLOCK, view());
    expect(projection?.text).toBe('Проверить 日本語 и 🚀.');
    expect(projection?.display).toBe('Ответ.');
    expect(projection?.start).toBe(terminalMarker(BLOCK.text)!.start);
  });

  it('accepts the orchestrator main label of Pi and OpenCode, rejects children', () => {
    expect(validateInlineView({ ...BLOCK, agent: 'orchestrator' }, view())?.text).toBe('Проверить 日本語 и 🚀.');
    expect(validateInlineView({ ...BLOCK, agent: '' }, view())?.text).toBe('Проверить 日本語 и 🚀.');
    for (const agent of ['general', 'explore', 'subagent', 'helper', 'Explore', 'Orchestrator']) {
      expect(validateInlineView({ ...BLOCK, agent }, view()), agent).toBeNull();
    }
  });

  it('rejects a foreign block, stale revision or a different phrase', () => {
    expect(validateInlineView(BLOCK, view({ block_id: '00000000-0000-4000-8000-000000000999' }))).toBeNull();
    expect(validateInlineView(BLOCK, view({ revision: BLOCK.rev - 1 }))).toBeNull();
    const altered = view();
    altered.suggestion!.text = 'Другая фраза.';
    expect(validateInlineView(BLOCK, altered)).toBeNull();
  });

  it('rejects byte bounds that do not fall on the exact phrase', () => {
    const shifted = view();
    shifted.suggestion!.start += 1;
    shifted.suggestion!.end += 1;
    expect(validateInlineView(BLOCK, shifted)).toBeNull();

    const half = view();
    half.suggestion!.end -= 1;
    expect(validateInlineView(BLOCK, half)).toBeNull();
  });

  it('rejects a marker that a real DIL parse would keep inside a card', () => {
    // Сама метка хаба требует пустую строку перед собой, а карточка DIL кончается
    // на пустой строке. Поэтому проверяем отдельно разбор: строка внутри карточки
    // не является верхнеуровневым абзацем, даже если бы метка там оказалась.
    expect(standaloneTopLevelParagraph('{@body\n⟦next: Продолжить.⟧', 1)).toBe(false);
  });

  it('accepts a marker after a closed DIL card', () => {
    const text = '{@body\nПроверка\n}\n\n⟦next: Продолжить.⟧';
    const block = { ...BLOCK, text };
    const marker = terminalMarker(text)!;
    const v: InlineSuggestionView = {
      block_id: block.id,
      revision: block.rev,
      suggestion: { text: marker.text, start: marker.start, end: marker.end, source: { ...SOURCE } },
      insert: null
    };
    expect(validateInlineView(block, v)?.text).toBe('Продолжить.');
  });

  it('does not trust numbers outside the safe integer range', () => {
    const unsafe = view();
    unsafe.revision = Number.MAX_SAFE_INTEGER + 2;
    expect(validateInlineView(BLOCK, unsafe)).toBeNull();

    const unsafeSource = view();
    unsafeSource.suggestion!.source.execution_generation = Number.MAX_SAFE_INTEGER + 2;
    expect(validateInlineView(BLOCK, unsafeSource)).toBeNull();
  });
});

describe('inline next guidance asset', () => {
  it('keeps the delimiter, byte budget, active preference and safety contract', () => {
    const lines = INLINE_ASSET.trimEnd().split('\n');
    expect(lines[0] === '<<<CANTERLOT-INLINE-NEXT>>>').toBe(true);
    expect(lines[lines.length - 1] === '<<<END-CANTERLOT-INLINE-NEXT>>>').toBe(true);
    expect(new TextEncoder().encode(INLINE_ASSET).length).toBeLessThanOrEqual(1024);
    const has = (pattern: RegExp) => expect(pattern.test(INLINE_ASSET), pattern.source).toBe(true);
    has(/optional suggestion/i);
    has(/prefer one plausible short next (?:user )?message/i);
    has(/user's language/i);
    has(/outside any DIL card or code/i);
    has(/one blank line/i);
    has(/exactly one last line/i);
    has(/512 UTF-8 bytes/i);
    has(/leading or trailing spaces/i);
    has(/control, invisible or bidirectional characters/i);
    has(/Markdown/i);
    has(/HTML/i);
    has(/URLs?/i);
    has(/secrets/i);
    has(/permissions?/i);
    has(/paid or dangerous actions/i);
    has(/ambiguous guesses/i);
    has(/extra calls/i);
    has(/never replace the answer/i);
    has(/second line/i);
    has(/mention/i);
    has(/exact response format/i);
    has(/only result is code/i);
    has(/continuation/i);
  });

  it('offers one concrete example accepted by the marker contract after a DIL card', () => {
    const examples = inlineExamples(INLINE_ASSET);
    expect(examples.length, 'inline examples').toBe(1);
    const line = examples[0]!;
    const phrase = line.slice('⟦next: '.length, -1);
    expect(new TextEncoder().encode(phrase).length <= 512).toBe(true);
    expect(phrase.trim() === phrase).toBe(true);

    const plainMain = 'Готово, тест прошёл.';
    const plain = terminalMarker(`${plainMain}\n\n${line}`);
    expect(plain !== null).toBe(true);
    expect(plain?.text === phrase).toBe(true);
    expect(plain?.display === plainMain).toBe(true);

    const card = dilSample(DIL_ASSET, 'comparison');
    const main = `До карточки.\n\n${card}\n\nПосле карточки: вывод в прозе.`;
    const combined = `${main}\n\n${line}`;
    const marker = terminalMarker(combined);
    expect(marker !== null).toBe(true);
    expect(marker?.text === phrase).toBe(true);
    expect(marker?.display === main).toBe(true);

    const isCard = (part: { kind: string }): part is DilCardPart => part.kind === 'card';
    expect(parseDilDocument(marker!.display, true).parts.filter(isCard).length).toBe(1);
    const raw = parseDilDocument(combined, true);
    const rawCards = raw.parts.filter(isCard);
    expect(rawCards.length).toBe(1);
    const afterCard = combined.slice(rawCards[0]!.end);
    expect(afterCard.includes('После карточки: вывод в прозе.')).toBe(true);
    expect(afterCard.includes(line)).toBe(true);
  });
});

describe('safeInlineInsert', () => {
  it('accepts only a closed, canonical binding with safe integers', () => {
    const insert = {
      binding: 'a'.repeat(64),
      empty_revision: 4,
      source: SOURCE
    };
    expect(safeInlineInsert(insert)).toEqual(insert);
  });

  it('rejects a malformed binding and unsafe revisions', () => {
    const base = { binding: 'a'.repeat(64), empty_revision: 4, source: SOURCE };
    expect(safeInlineInsert({ ...base, binding: 'A'.repeat(64) })).toBeNull();
    expect(safeInlineInsert({ ...base, binding: 'a'.repeat(63) })).toBeNull();
    expect(safeInlineInsert({ ...base, empty_revision: -1 })).toBeNull();
    expect(safeInlineInsert({ ...base, empty_revision: Number.MAX_SAFE_INTEGER + 1 })).toBeNull();
    expect(
      safeInlineInsert({ ...base, source: { ...SOURCE, consent_revision: 0 } })
    ).toBeNull();
  });
});
