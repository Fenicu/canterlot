import { describe, expect, it } from 'vitest';
import { appendDilDraft, previewDilSuggestion } from '#lib/composer/dilDraft.js';
import { parseDilDocument, type DilCardPart, type DilTemplate } from '#lib/render/dil/index.js';

function template(...parts: DilTemplate['parts']): DilTemplate {
  return { parts };
}

function text(value: string): DilTemplate['parts'][number] {
  return { kind: 'text', text: value };
}

function field(name: string): DilTemplate['parts'][number] {
  return { kind: 'value', name };
}

const values = (entries: Record<string, string>): ReadonlyMap<string, string> => new Map(Object.entries(entries));

describe('previewDilSuggestion', () => {
  it('interpolates declared values in order, each occurrence once, as literal text', () => {
    const result = previewDilSuggestion(
      template(text('Выбрано: '), field('choice'), text(' / '), field('choice')),
      values({ choice: '${choice} {choice} локально' })
    );
    expect(result).toEqual({
      ok: true,
      text: 'Выбрано: ${choice} {choice} локально / ${choice} {choice} локально'
    });
  });

  it('accepts an empty bound value and preserves emoji, Cyrillic, LF and TAB', () => {
    const result = previewDilSuggestion(
      template(text('Первая строка\t'), field('note'), text('\n👩\u200d💻 готово')),
      values({ note: '' })
    );
    expect(result).toEqual({ ok: true, text: 'Первая строка\t\n👩\u200d💻 готово' });
  });

  it('uses a template produced by the real DIL parser', () => {
    const doc = parseDilDocument(
      [
        '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
        '<box><button onClick={() => GenUI.issueNewTurn(`Выбрано: ${choice}`)}>В черновик</button></box>'
      ].join('\n'),
      true
    );
    const card = doc.parts.find((part): part is DilCardPart => part.kind === 'card');
    expect(card).toBeDefined();
    const button = card!.card.root.children[0]!;
    expect(button.kind).toBe('element');
    const onClick = button.kind === 'element' ? button.attrs.find(attr => attr.name === 'onClick') : undefined;
    expect(onClick).toBeDefined();
    const suggestion = onClick!.value.kind === 'suggestion' ? onClick!.value.template : undefined;
    expect(suggestion).toBeDefined();
    expect(previewDilSuggestion(suggestion!, values({ choice: 'b' }))).toEqual({ ok: true, text: 'Выбрано: b' });
  });

  it('returns invalid_template instead of throwing for malformed runtime parts', () => {
    const malformed: unknown[] = [
      { parts: [{ kind: 'text' }] },
      { parts: [{ kind: 'text', text: 42 }] },
      { parts: [{ kind: 'text', text: null }] },
      { parts: [{ kind: 'value', name: 42 }] },
      { parts: [{ kind: 'value' }] },
      { parts: [{ kind: 'value', name: null }] },
      { parts: [null] },
      { parts: ['x'] },
      { parts: [{ kind: 'other', text: 'x' }] },
      {},
      null
    ];
    for (const bad of malformed) {
      expect(previewDilSuggestion(bad as DilTemplate, values({ x: 'y' })), JSON.stringify(bad)).toEqual({
        ok: false,
        reason: 'invalid_template'
      });
    }
  });

  it('rejects a missing binding instead of substituting an empty string', () => {
    expect(previewDilSuggestion(template(text('x'), field('note')), values({ other: 'y' }))).toEqual({
      ok: false,
      reason: 'missing_value'
    });
  });

  it('rejects blank final suggestions', () => {
    expect(previewDilSuggestion(template(), values({}))).toEqual({ ok: false, reason: 'empty_suggestion' });
    expect(previewDilSuggestion(template(text(' \n\t'), field('note')), values({ note: '' }))).toEqual({
      ok: false,
      reason: 'empty_suggestion'
    });
  });

  it('enforces the field limit in JS string length, accepting the exact boundary', () => {
    expect(previewDilSuggestion(template(field('note')), values({ note: 'a'.repeat(4096) }))).toEqual({
      ok: true,
      text: 'a'.repeat(4096)
    });
    expect(previewDilSuggestion(template(field('note')), values({ note: 'a'.repeat(4097) }))).toEqual({
      ok: false,
      reason: 'field_too_long'
    });
  });

  it('enforces the suggestion limit including repeated substitutions', () => {
    const repeated = template(field('note'), text(' '), field('note'));
    expect(previewDilSuggestion(repeated, values({ note: 'a'.repeat(4095) })).ok).toBe(true);
    const tooLong = template(field('note'), field('note'), field('note'));
    expect(previewDilSuggestion(tooLong, values({ note: 'a'.repeat(4096) }))).toEqual({
      ok: false,
      reason: 'suggestion_too_long'
    });
    // Два полных поля плюс шаблонный текст ровно на границе 8192 тоже проходит.
    const exact = template(text('ab'), field('note'), field('note'));
    expect(previewDilSuggestion(exact, values({ note: 'a'.repeat(4095) })).ok).toBe(true);
  });

  it('refuses a slash command at the first non-whitespace character, including leading blank lines', () => {
    expect(previewDilSuggestion(template(text('\n\n  /side'), field('x')), values({ x: ' t' }))).toEqual({
      ok: false,
      reason: 'slash_command'
    });
    expect(previewDilSuggestion(template(field('note')), values({ note: '\t/side' }))).toEqual({
      ok: false,
      reason: 'slash_command'
    });
    expect(previewDilSuggestion(template(text('текст /side')), values({}))).toEqual({
      ok: true,
      text: 'текст /side'
    });
  });

  it('rejects unpaired surrogates in template text and in values', () => {
    for (const bad of ['\ud800', '\udc00', 'текст\ud800x', '\udc00\ud800']) {
      expect(previewDilSuggestion(template(text(bad)), values({})), JSON.stringify(bad)).toEqual({
        ok: false,
        reason: 'invalid_unicode'
      });
      expect(previewDilSuggestion(template(field('note')), values({ note: bad })), JSON.stringify(bad)).toEqual({
        ok: false,
        reason: 'invalid_unicode'
      });
    }
  });

  it('rejects control and invisible bidi characters but allows LF and TAB', () => {
    const forbidden = ['\u0000', '\u0007', '\u000b', '\r', '\u001b', '\u007f', '\u0085', '\u202e', '\u2066', '\u2069', '\u200f', '\u061c'];
    for (const bad of forbidden) {
      expect(previewDilSuggestion(template(text(`x${bad}y`)), values({})), JSON.stringify(bad)).toEqual({
        ok: false,
        reason: 'forbidden_character'
      });
      expect(previewDilSuggestion(template(field('note')), values({ note: bad })), JSON.stringify(bad)).toEqual({
        ok: false,
        reason: 'forbidden_character'
      });
    }
    expect(previewDilSuggestion(template(text('a\tb\nc')), values({}))).toEqual({ ok: true, text: 'a\tb\nc' });
  });
});

describe('appendDilDraft', () => {
  it('appends to an empty draft without a prefix', () => {
    expect(appendDilDraft('', 'готово')).toEqual({ ok: true, text: 'готово' });
  });

  it('preserves both parts byte-for-byte and joins with exactly two LF', () => {
    expect(appendDilDraft('черновик \n', 'далее\t')).toEqual({ ok: true, text: 'черновик \n\n\nдалее\t' });
    expect(appendDilDraft('  ', 'x')).toEqual({ ok: true, text: '  \n\nx' });
    expect(appendDilDraft('\n\n', 'x')).toEqual({ ok: true, text: '\n\n\n\nx' });
  });

  it('rechecks slash commands in both inputs even when the preview did not come from the helper', () => {
    expect(appendDilDraft('', '\n\n /side')).toEqual({ ok: false, reason: 'slash_command' });
    expect(appendDilDraft('текст', '/side')).toEqual({ ok: false, reason: 'slash_command' });
    expect(appendDilDraft(' \n/side', 'текст')).toEqual({ ok: false, reason: 'slash_command' });
    expect(appendDilDraft('/side', 'текст')).toEqual({ ok: false, reason: 'slash_command' });
    expect(appendDilDraft('текст /side', 'ещё /side')).toEqual({ ok: true, text: 'текст /side\n\nещё /side' });
  });

  it('rejects a preview over the suggestion limit at append even when the draft fits', () => {
    expect(appendDilDraft('', 'a'.repeat(8192)).ok).toBe(true);
    expect(appendDilDraft('', 'a'.repeat(8193))).toEqual({ ok: false, reason: 'suggestion_too_long' });
    expect(appendDilDraft('черновик', 'a'.repeat(8193))).toEqual({ ok: false, reason: 'suggestion_too_long' });
    // Лимит — в единицах JS: эмодзи занимает 2 единицы, 4096 штук — ровно граница.
    expect(appendDilDraft('', '😀'.repeat(4096)).ok).toBe(true);
    expect(appendDilDraft('', '😀'.repeat(4097))).toEqual({ ok: false, reason: 'suggestion_too_long' });
  });

  it('rejects a blank preview at append', () => {
    expect(appendDilDraft('черновик', '')).toEqual({ ok: false, reason: 'empty_suggestion' });
    expect(appendDilDraft('', ' \n\t')).toEqual({ ok: false, reason: 'empty_suggestion' });
  });

  it('rejects invalid Unicode and forbidden characters in either input at append', () => {
    expect(appendDilDraft('\ud800', 'x')).toEqual({ ok: false, reason: 'invalid_unicode' });
    expect(appendDilDraft('x', '\udc00')).toEqual({ ok: false, reason: 'invalid_unicode' });
    expect(appendDilDraft('x\u202e', 'y')).toEqual({ ok: false, reason: 'forbidden_character' });
    expect(appendDilDraft('x', 'y\u0007')).toEqual({ ok: false, reason: 'forbidden_character' });
    expect(appendDilDraft('x', 'y\rz')).toEqual({ ok: false, reason: 'forbidden_character' });
  });

  it('enforces the combined 65536 UTF-8 bytes including the separator, accepting the exact boundary', () => {
    // Текущий черновик: 65530 байт, разделитель: 2 байта, «бб»: 4 байта UTF-8.
    expect(appendDilDraft('a'.repeat(65530), 'бб')).toEqual({
      ok: true,
      text: `${'a'.repeat(65530)}\n\nбб`
    });
    expect(appendDilDraft('a'.repeat(65530), 'ббб')).toEqual({ ok: false, reason: 'draft_too_long' });
    // Эмодзи — 4 байта UTF-8: 65530 + 2 + 4 = ровно 65536; ещё один байт черновика — переполнение.
    expect(appendDilDraft('a'.repeat(65530), '😀').ok).toBe(true);
    expect(appendDilDraft('a'.repeat(65531), '😀')).toEqual({ ok: false, reason: 'draft_too_long' });
  });
});
