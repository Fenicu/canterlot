/**
 * Подсказка следующего сообщения в основном ответе Pi, Codex и OpenCode.
 *
 * Здесь только проверка текста и ответа хаба: строка `⟦next: …⟧` — обычный
 * недоверенный текст, пока хаб не подтвердит происхождение блока. Claude Code
 * со своим `prompt_suggestions_v1` сюда не входит и живёт отдельно.
 */

import type { components } from "#lib/api/generated/openapi.js";
import { standaloneTopLevelParagraph } from "#lib/render/dil/document.js";
import { isMainAgent } from "#lib/timeline/present.js";

export type InlineSuggestionView = components["schemas"]["InlineSuggestionView"];
export type InlineSuggestionText = components["schemas"]["InlineSuggestionText"];
export type InlineSuggestionInsert = components["schemas"]["InlineSuggestionInsert"];
export type InlineSuggestionSource = components["schemas"]["InlineSuggestionSource"];
export type InsertSuggestion = components["schemas"]["InsertSuggestion"];

export const INLINE_HARNESSES = ["pi", "codex", "opencode"] as const;
export type InlineHarness = (typeof INLINE_HARNESSES)[number];

const MARKER_OPEN = "⟦next: ";
const MARKER_CLOSE = "⟧";
const MAX_MARKER_BYTES = 512;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function isInlineHarness(value: string | null | undefined): value is InlineHarness {
  return value === "pi" || value === "codex" || value === "opencode";
}

/** Верхнеуровневый абзац ответа до подсказки; границы заданы и в символах, и в байтах UTF-8. */
export interface TerminalMarker {
  /** Сама фраза без служебной оболочки. */
  text: string;
  /** Начало фразы в тексте блока, в байтах UTF-8. */
  start: number;
  /** Конец фразы (не включая `⟧`), в байтах UTF-8. */
  end: number;
  /** Начало строки метки в символах UTF-16. */
  charStart: number;
  /** Конец строки метки в символах UTF-16. */
  charEnd: number;
  /** Номер строки метки с нуля. */
  line: number;
  /** Ответ без строки метки и пустой строки перед ней. */
  display: string;
}

/** Проверенная историческая проекция: текст, который можно показать вместо метки. */
export interface InlineProjection {
  blockId: string;
  rev: number;
  text: string;
  start: number;
  end: number;
  source: InlineSuggestionSource;
  /** Ответ без служебной строки; метка в нём не исполняется и не разбирается как разметка. */
  display: string;
  marker: TerminalMarker;
}

export interface InlineSuggestionBlock {
  id: string;
  rev: number;
  text: string;
  state: string;
  kind: string;
  mainAssistantText: boolean;
  parentId: string | null;
  agent: string;
  truncated: boolean;
  sawGap: boolean;
  revisionGap: boolean;
  rewoundBy: string | null;
}

function utf8Length(text: string): number {
  return encoder.encode(text).length;
}

/** Управляющие и невидимые кодпоинты: те же, что отклоняет хаб в фразе метки. */
function isHiddenChar(ch: string): boolean {
  if (ch === "\n" || ch === "\t") return false;
  const cp = ch.codePointAt(0) ?? 0;
  if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return true;
  return (
    cp === 0x2800 ||
    cp === 0x00ad ||
    cp === 0x034f ||
    cp === 0x061c ||
    (cp >= 0x115f && cp <= 0x1160) ||
    (cp >= 0x17b4 && cp <= 0x17b5) ||
    (cp >= 0x180b && cp <= 0x180f) ||
    (cp >= 0x200b && cp <= 0x200f) ||
    (cp >= 0x202a && cp <= 0x202e) ||
    (cp >= 0x2028 && cp <= 0x2029) ||
    (cp >= 0x2060 && cp <= 0x206f) ||
    cp === 0x3164 ||
    (cp >= 0xfe00 && cp <= 0xfe0f) ||
    cp === 0xfeff ||
    cp === 0xffa0 ||
    (cp >= 0xfff0 && cp <= 0xffff) ||
    (cp >= 0x1bca0 && cp <= 0x1bca3) ||
    (cp >= 0x1d173 && cp <= 0x1d17a) ||
    (cp >= 0xe0000 && cp <= 0xe0fff)
  );
}

/** Фраза — одна строка без краев, управления, невидимых знаков и служебных префиксов CLI. */
function validPhrase(text: string): boolean {
  if (text === "" || text.trim() !== text) return false;
  if (utf8Length(text) > MAX_MARKER_BYTES) return false;
  if (text.startsWith("/") || text.startsWith("!")) return false;
  for (const ch of text) {
    if (ch === "\n" || ch === "\t" || ch === "⟦" || ch === "⟧" || isHiddenChar(ch)) return false;
  }
  return true;
}

/** Незакрытое ограждение кода до метки: служебная строка не может быть содержимым блока кода. */
function fencesClosed(main: string): boolean {
  let open: { ch: string; run: number } | null = null;
  for (const line of main.split("\n")) {
    const without = line.replace(/^ +/, "");
    if (line.length - without.length > 3) continue;
    const first = without[0];
    if (first !== "`" && first !== "~") continue;
    let run = 0;
    while (without[run] === first) run += 1;
    if (run < 3) continue;
    if (!open) open = { ch: first, run };
    else if (open.ch === first && run >= open.run) open = null;
  }
  return open === null;
}

/**
 * Последняя строка ответа — ровно `⟦next: фраза⟧` после непустого текста и одной
 * пустой строки. Повторяет авторитетное выделение хаба, включая байтовые границы.
 */
export function terminalMarker(content: string): TerminalMarker | null {
  if (content.includes("\0")) return null;
  // Один необязательный перевод строки в самом конце; два и больше — уже пустой абзац.
  const body = content.endsWith("\n") ? content.slice(0, -1) : content;
  if (body.endsWith("\n")) return null;
  const split = body.lastIndexOf("\n");
  if (split < 0) return null;
  const line = body.slice(split + 1);
  if (!line.startsWith(MARKER_OPEN) || !line.endsWith(MARKER_CLOSE)) return null;
  const phrase = line.slice(MARKER_OPEN.length, line.length - MARKER_CLOSE.length);
  if (!validPhrase(phrase)) return null;

  const head = body.slice(0, split);
  if (!head.endsWith("\n")) return null;
  const main = head.slice(0, -1);
  if (main === "" || main.trim() === "" || main.endsWith("\n") || main.endsWith("\r")) return null;
  if (main.includes("⟦next") || main.includes("<<<CANTERLOT-") || !fencesClosed(main)) return null;

  const charStart = split + 1;
  const charEnd = charStart + line.length;
  const start = utf8Length(body.slice(0, charStart + MARKER_OPEN.length));
  const end = start + utf8Length(phrase);
  const lineIndex = body.slice(0, charStart).split("\n").length - 1;
  return { text: phrase, start, end, charStart, charEnd, line: lineIndex, display: main };
}

/** Смещения и текст совпадают с меткой, посчитанной локально по полному тексту блока. */
function sameMarker(marker: TerminalMarker, start: number, end: number, text: string): boolean {
  return marker.start === start && marker.end === end && marker.text === text;
}

function safeCount(value: unknown, min: number): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= min;
}

function validId(value: unknown): value is string {
  return typeof value === "string" && UUID.test(value) && value !== "00000000-0000-0000-0000-000000000000";
}

function validSource(source: InlineSuggestionSource | null | undefined): source is InlineSuggestionSource {
  return (
    !!source &&
    validId(source.block_id) &&
    safeCount(source.block_revision, 0) &&
    validId(source.execution_id) &&
    safeCount(source.execution_generation, 1) &&
    validId(source.input_command_id) &&
    validId(source.input_id) &&
    safeCount(source.consent_revision, 1)
  );
}

function eligibleBlock(block: InlineSuggestionBlock): boolean {
  return (
    block.state === "final" &&
    block.kind === "text" &&
    block.mainAssistantText === true &&
    block.parentId === null &&
    isMainAgent(block.agent) &&
    !block.truncated &&
    !block.sawGap &&
    !block.revisionGap &&
    block.rewoundBy === null &&
    safeCount(block.rev, 0)
  );
}

/**
 * Ответ проекции против реального блока ленты: тот же блок, ревизия, фраза и
 * отдельный верхнеуровневый абзац. Любое расхождение оставляет буквальный текст.
 */
export function validateInlineView(
  block: InlineSuggestionBlock,
  view: InlineSuggestionView | null | undefined,
): InlineProjection | null {
  if (!view || !eligibleBlock(block)) return null;
  if (view.block_id !== block.id || view.revision !== block.rev || !safeCount(view.revision, 0)) return null;
  const suggestion = view.suggestion;
  if (!suggestion || !safeCount(suggestion.start, 0) || !safeCount(suggestion.end, 0)) return null;
  if (!validSource(suggestion.source)) return null;
  if (suggestion.source.block_id !== block.id || suggestion.source.block_revision !== block.rev) return null;
  const marker = terminalMarker(block.text);
  if (!marker) return null;
  if (!sameMarker(marker, suggestion.start, suggestion.end, suggestion.text)) return null;
  if (!standaloneTopLevelParagraph(block.text, marker.line)) return null;
  return {
    blockId: block.id,
    rev: block.rev,
    text: suggestion.text,
    start: suggestion.start,
    end: suggestion.end,
    source: suggestion.source,
    display: marker.display,
    marker,
  };
}

/** Живая привязка подстановки: закрытый набор полей и безопасные целые. */
export function safeInlineInsert(
  insert: InlineSuggestionInsert | null | undefined,
): InlineSuggestionInsert | null {
  if (!insert || typeof insert !== "object") return null;
  if (!/^[0-9a-f]{64}$/.test(insert.binding)) return null;
  if (!safeCount(insert.empty_revision, 0)) return null;
  if (!validSource(insert.source)) return null;
  return insert;
}

export function sameSource(left: InlineSuggestionSource, right: InlineSuggestionSource): boolean {
  return (
    left.block_id === right.block_id &&
    left.block_revision === right.block_revision &&
    left.execution_id === right.execution_id &&
    left.execution_generation === right.execution_generation &&
    left.input_command_id === right.input_command_id &&
    left.input_id === right.input_id &&
    left.consent_revision === right.consent_revision
  );
}

/** Тело POST: только идентификаторы и привязка, без текста и команд. */
export function insertBody(insert: InlineSuggestionInsert, deviceId: string): InsertSuggestion {
  return {
    binding: insert.binding,
    block_id: insert.source.block_id,
    block_revision: insert.source.block_revision,
    consent_revision: insert.source.consent_revision,
    device_id: deviceId,
    empty_revision: insert.empty_revision,
    execution_generation: insert.source.execution_generation,
    execution_id: insert.source.execution_id,
    input_command_id: insert.source.input_command_id,
    input_id: insert.source.input_id,
  };
}

/** Проверка ответа на подстановку: та же привязка, тот же источник и новая ревизия. */
export function validateInserted(
  body: InsertSuggestion,
  inserted: components["schemas"]["InlineSuggestionInserted"] | null | undefined,
): number | null {
  if (!inserted) return null;
  if (inserted.binding !== body.binding) return null;
  if (!safeCount(inserted.draft_revision, body.empty_revision)) return null;
  if (!validSource(inserted.source) || !validSource(body as unknown as InlineSuggestionSource)) {
    return null;
  }
  if (!sameSource(inserted.source, body as unknown as InlineSuggestionSource)) return null;
  return inserted.draft_revision;
}

// Отдельная ссылка на декодер оставлена для проверки байтовых границ в тестах и отладке.
export const strictUtf8 = decoder;
