/**
 * Предварительный просмотр и присоединение подсказки DIL к черновику.
 * Модуль ничего не отправляет, не сохраняет и не исполняет: только собирает
 * строку из уже объявленных шаблоном значений и проверяет её перед показом.
 */
import { DIL_LIMITS, type DilTemplate } from '../render/dil/types';

export type DilDraftReason =
  | 'missing_value'
  | 'field_too_long'
  | 'suggestion_too_long'
  | 'empty_suggestion'
  | 'invalid_unicode'
  | 'forbidden_character'
  | 'slash_command'
  | 'draft_too_long'
  | 'invalid_template';

export type DilDraftResult = { ok: true; text: string } | { ok: false; reason: DilDraftReason };

/** Тот же предел в UTF-8 байтах, что у серверного черновика (drafts.rs). */
const MAX_DRAFT_BYTES = 65_536;

function fail(reason: DilDraftReason): DilDraftResult {
  return { ok: false, reason };
}

function isForbiddenCodeUnit(code: number): boolean {
  // Обычные LF и TAB допустимы; остальные управляющие символы в программу не нужны.
  if (code === 0x09 || code === 0x0a) return false;
  if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) return true;
  // Невидимые направляющие метки и изоляторы могут скрыть команду.
  return (
    code === 0x061c ||
    code === 0x200e ||
    code === 0x200f ||
    (code >= 0x202a && code <= 0x202e) ||
    (code >= 0x2066 && code <= 0x2069)
  );
}

/** Причина отказа по строке или null, если строка пригодна к показу и вставке. */
function invalidReason(text: string): DilDraftReason | null {
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = text.charCodeAt(index + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return 'invalid_unicode';
      index += 1;
      continue;
    }
    if (code >= 0xdc00 && code <= 0xdfff) return 'invalid_unicode';
    if (isForbiddenCodeUnit(code)) return 'forbidden_character';
  }
  return null;
}

/** Длина в UTF-8 байтах без кодирования строки в новый буфер. Строка уже проверена. */
function utf8Bytes(text: string): number {
  let bytes = 0;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff) {
      bytes += 4;
      index += 1;
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

function startsWithSlashCommand(text: string): boolean {
  for (let index = 0; index < text.length; index += 1) {
    const ch = text[index]!;
    if (/\s/.test(ch)) continue;
    return ch === '/';
  }
  return false;
}

function isBlank(text: string): boolean {
  return !/\S/.test(text);
}

/**
 * Собирает подсказку по шаблону: значения подставляются буквально, по одному
 * разу на каждое место шаблона, без повторного разбора их содержимого.
 * Длина считается до сборки итоговой строки, чтобы отказ не требовал
 * промежуточной строки больше предела подсказки.
 */
export function previewDilSuggestion(
  template: DilTemplate,
  values: ReadonlyMap<string, string>
): DilDraftResult {
  if (!template || typeof template !== 'object' || !Array.isArray(template.parts)) {
    return fail('invalid_template');
  }
  const pieces: string[] = [];
  let total = 0;
  for (const part of template.parts) {
    if (!part || typeof part !== 'object' || (part.kind !== 'text' && part.kind !== 'value')) {
      return fail('invalid_template');
    }
    if (part.kind === 'text') {
      if (typeof part.text !== 'string') return fail('invalid_template');
      const bad = invalidReason(part.text);
      if (bad) return fail(bad);
      total += part.text.length;
      if (total > DIL_LIMITS.maxSuggestionChars) return fail('suggestion_too_long');
      pieces.push(part.text);
      continue;
    }
    if (typeof part.name !== 'string') return fail('invalid_template');
    if (!values.has(part.name)) return fail('missing_value');
    const value = values.get(part.name)!;
    if (typeof value !== 'string') return fail('missing_value');
    if (value.length > DIL_LIMITS.maxFieldChars) return fail('field_too_long');
    const bad = invalidReason(value);
    if (bad) return fail(bad);
    total += value.length;
    if (total > DIL_LIMITS.maxSuggestionChars) return fail('suggestion_too_long');
    pieces.push(value);
  }
  const text = pieces.join('');
  if (isBlank(text)) return fail('empty_suggestion');
  if (startsWithSlashCommand(text)) return fail('slash_command');
  return { ok: true, text };
}

/**
 * Присоединяет готовую подсказку к существующему черновику. Обе строки
 * проверяются заново: подсказка могла прийти не из previewDilSuggestion.
 * Существующий текст и подсказка сохраняются как есть, между ними — ровно
 * два перевода строки, а для пустого черновика разделителя нет.
 */
export function appendDilDraft(current: string, preview: string): DilDraftResult {
  if (typeof current !== 'string' || typeof preview !== 'string') return fail('invalid_template');
  const badCurrent = invalidReason(current);
  if (badCurrent) return fail(badCurrent);
  const badPreview = invalidReason(preview);
  if (badPreview) return fail(badPreview);
  if (preview.length > DIL_LIMITS.maxSuggestionChars) return fail('suggestion_too_long');
  if (startsWithSlashCommand(current) || startsWithSlashCommand(preview)) return fail('slash_command');
  if (isBlank(preview)) return fail('empty_suggestion');
  const separator = current === '' ? 0 : 2;
  if (utf8Bytes(current) + separator + utf8Bytes(preview) > MAX_DRAFT_BYTES) {
    return fail('draft_too_long');
  }
  return { ok: true, text: current === '' ? preview : `${current}\n\n${preview}` };
}
