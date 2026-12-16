// Общие форматтеры карточек MCP-инструментов: имена файлов, числа, единицы,
// длительности, параметры команд и ошибки без догадок о неизвестных полях.
import { fmt } from '#lib/format/ru.js';
import { clip, firstLine } from '../copy';
import { bool, isObject, list, num, parseJson, str, type Json, type JsonObject } from '../json';
import type { CardCall, StateWord } from '../types';

const UNITS: Record<string, string> = {
  mm: 'мм',
  mm2: 'мм²',
  mm3: 'мм³',
  cm: 'см',
  cm2: 'см²',
  cm3: 'см³',
  m: 'м',
  m2: 'м²',
  m3: 'м³',
  deg: '°',
  degree: '°',
  degrees: '°',
  g: 'г',
  kg: 'кг',
  s: 'с',
  '%': '%'
};

export function unitText(unit: string): string {
  return Object.hasOwn(UNITS, unit) ? UNITS[unit]! : unit;
}

export function numberText(value: number): string {
  return fmt.number(value);
}

export function durationSeconds(seconds: number): string {
  return fmt.durationCoarse(Math.max(0, seconds) * 1000);
}

export function plural(n: number, forms: [string, string, string]): string {
  return fmt.plural(n, forms);
}

export function baseName(path: string): string {
  const clean = path.trim().replace(/[\\/]+$/, '');
  if (!clean) return '';
  const parts = clean.split(/[\\/]/);
  return parts[parts.length - 1] ?? '';
}

export function shortName(value: Json | undefined, fallback = ''): string {
  return baseName(str(value)) || fallback;
}

const SAFE_PARAM_KEYS = new Set([
  'radius',
  'diameter',
  'height',
  'width',
  'length',
  'depth',
  'thickness',
  'distance',
  'angle',
  'count',
  'segments',
  'edges',
  'sides',
  'faces',
  'bodies',
  'size',
  'min',
  'max',
  'tol',
  'preview'
]);

function safeParamValue(value: Json): string {
  if (typeof value === 'number') return Number.isFinite(value) ? numberText(value) : '';
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (Array.isArray(value)) {
    if (value.length === 0 || value.length > 4) return '';
    if (!value.every((item) => typeof item === 'number' && Number.isFinite(item))) return '';
    return `[${value.map((item) => numberText(item as number)).join(', ')}]`;
  }
  return '';
}

/** Только известные безопасные числовые/логические параметры вызова: `radius 2, edges [1, 2]`. */
export function paramsText(value: Json | undefined): string {
  if (!isObject(value)) return '';
  const parts: string[] = [];
  for (const [key, item] of Object.entries(value)) {
    if (parts.length >= 3) break;
    if (!SAFE_PARAM_KEYS.has(key) || item === undefined || item === null) continue;
    const text = safeParamValue(item);
    if (text) parts.push(`${key} ${text}`);
  }
  return clip(parts.join(', '), 120);
}

export function changesCount(value: Json | undefined): number {
  return Object.keys(isObject(value) ? value : {}).length;
}

export function stringList(value: Json | undefined): string[] {
  return list(value).flatMap((item) => {
    if (typeof item === 'string' && item.trim()) return [item.trim()];
    return [];
  });
}

export interface AnswerEvidence {
  answer: JsonObject;
  outerFailed: boolean;
  outerError: string;
  outerIncomplete: boolean;
}

function safeErrorLine(text: string): string {
  let line = firstLine(text).trim();
  if (!line) return '';
  if (/^(?:\{|\[|"|')/.test(line)) return '';
  const jsonAt = line.search(/[\[{]\s*"/);
  if (jsonAt >= 0) line = line.slice(0, jsonAt).replace(/[:\s-]+$/, '').trim();
  if (!line) return '';
  return clip(line, 240);
}

function errorField(value: Json | undefined): { present: boolean; message: string } {
  if (value === undefined || value === null || value === false) return { present: false, message: '' };
  if (typeof value === 'string') {
    const text = value.trim();
    if (!text) return { present: false, message: '' };
    return { present: true, message: safeErrorLine(text) };
  }
  return { present: true, message: '' };
}

function failedStatus(value: Json | undefined): boolean {
  if (typeof value !== 'string') return false;
  const text = value.trim().toLowerCase();
  return text === 'error' || text === 'failed' || text === 'failure';
}

function errorMessageFromEnvelope(raw: JsonObject): string {
  for (const key of ['error', 'message', 'detail'] as const) {
    const found = errorField(raw[key]);
    if (found.present && found.message) return found.message;
  }
  if (Array.isArray(raw.content)) {
    for (const part of raw.content) {
      if (!isObject(part) || str(part.type) !== 'text') continue;
      const safe = safeErrorLine(str(part.text));
      if (safe) return safe;
    }
  }
  return '';
}

function incompleteFlag(raw: JsonObject): boolean {
  return raw.partial === true || raw.incomplete === true || raw.truncated === true || raw.complete === false || raw.pending === true;
}

/** Блок целый только если он финальный, без обрыва, дыр, провизорности и ожидающих дельт. */
export function blockIncomplete(block: CardCall['block'] | CardCall['result']): boolean {
  if (!block) return false;
  return (
    block.state !== 'final' ||
    block.truncated ||
    block.provisional ||
    block.revisionGap ||
    block.sawGap ||
    block.incompleteReason != null ||
    block.pending.length > 0
  );
}

/** Видимая часть вызова или результата оборвана, имеет разрыв ревизий или ещё пишется. */
export function fragmentIncomplete(call: CardCall): boolean {
  if (call.partial || blockIncomplete(call.block) || blockIncomplete(call.result)) return true;
  const resultText = (call.result?.text ?? '').trim();
  if (resultText.startsWith('{') || resultText.startsWith('[')) {
    if (parseJson(resultText).partial) return true;
  }
  return false;
}

/**
 * Ответ MCP в существующих обёртках: `structuredContent`, `{result: {...}}`
 * или `content` из текстовых частей с JSON. Внешние error/isError/обрыв
 * сохраняются отдельно и не теряются при разворачивании вложенного ответа.
 */
export function answerEvidence(call: CardCall): AnswerEvidence {
  const raw = call.answer;
  if (!raw) return { answer: {}, outerFailed: false, outerError: '', outerIncomplete: false };
  let answer: JsonObject = raw;
  let envelope = false;
  let contentIncomplete = false;
  if (isObject(raw.structuredContent)) {
    answer = raw.structuredContent;
    envelope = true;
  } else if (
    isObject(raw.result) &&
    Object.keys(raw).every((key) => key === 'result' || key === 'isError' || key === 'structuredContent' || key === 'content')
  ) {
    answer = raw.result;
    envelope = true;
  } else if (Array.isArray(raw.content)) {
    envelope = true;
    let found = false;
    for (const part of raw.content) {
      if (!isObject(part) || str(part.type) !== 'text') continue;
      const parsed = parseJson(str(part.text));
      if (parsed.partial) {
        contentIncomplete = true;
        continue;
      }
      if (!found && isObject(parsed.value)) {
        answer = parsed.value;
        found = true;
      }
    }
  }
  const outerErrorField = errorField(raw.error);
  const outerFailed =
    raw.isError === true ||
    raw.success === false ||
    raw.ok === false ||
    failedStatus(raw.state) ||
    failedStatus(raw.status) ||
    (envelope && outerErrorField.present);
  const outerError = outerFailed ? (outerErrorField.message || errorMessageFromEnvelope(raw)) : '';
  const outerIncomplete = incompleteFlag(raw) || contentIncomplete || (answer !== raw && incompleteFlag(answer));
  return { answer, outerFailed, outerError, outerIncomplete };
}

function innerFailureMessage(answer: JsonObject, statusResult: boolean): string {
  const directError = errorField(answer.error);
  if (directError.present) return directError.message || 'Операция не выполнена';
  if (answer.ok === false || answer.success === false || answer.isError === true) {
    for (const key of ['message', 'detail'] as const) {
      const found = errorField(answer[key]);
      if (found.present && found.message) return found.message;
    }
    return 'Операция не выполнена';
  }
  const statuses = [str(answer.state).trim().toLowerCase(), str(answer.status).trim().toLowerCase()].filter(Boolean);
  if (statuses.some((value) => value === 'error' || value === 'failed' || value === 'failure')) {
    for (const key of ['message', 'detail'] as const) {
      const found = errorField(answer[key]);
      if (found.present && found.message) return found.message;
    }
    return 'Операция не выполнена';
  }
  const pendingStatus = statuses.some(
    (value) =>
      value === 'timeout' ||
      value === 'cancelled' ||
      value === 'canceled' ||
      value === 'pending' ||
      value === 'queued' ||
      value === 'waiting' ||
      value === 'running' ||
      value === 'slicing' ||
      value === 'in_progress' ||
      value === 'processing' ||
      value === 'cancelling' ||
      value === 'canceling'
  );
  if (answer.ok === true || answer.success === true) {
    const failed = finiteNumber(answer.failed);
    if (
      (!statusResult && pendingStatus) ||
      (failed !== null && failed > 0) ||
      answer.valid === false ||
      answer.saved === false ||
      answer.applied === false
    ) {
      return 'Ответ инструмента противоречит успеху';
    }
  }
  if (answer.saved === true && pendingStatus) return 'Ответ инструмента противоречит успеху';
  if (answer.applied === true && pendingStatus) return 'Ответ инструмента противоречит успеху';
  return '';
}

export interface ErrorOptions {
  /** Ответ описывает состояние другой операции (запрос статуса, отмена): ok не спорит с running/cancelled. */
  statusResult?: boolean;
}

export function errorText(call: CardCall, evidence: AnswerEvidence, options: ErrorOptions = {}): string {
  if (evidence.outerError) return evidence.outerError;
  const inner = innerFailureMessage(evidence.answer, options.statusResult === true);
  if (inner) return inner;
  if (evidence.outerFailed || call.state === 'error') {
    return safeErrorLine(call.output) || 'Инструмент сообщил об ошибке';
  }
  return '';
}

export function hasErrorState(call: CardCall): boolean {
  return call.state === 'error';
}

/** Слово состояния вызова по умолчанию, если у карточки нет своего исхода. */
export function callStateWord(call: CardCall): StateWord | null {
  switch (call.state) {
    case 'running':
      return { word: 'идёт', tone: 'accent', live: true };
    case 'error':
      return { word: 'ошибка', tone: 'danger' };
    case 'interrupted':
      return { word: 'прервано', tone: 'warning' };
    default:
      return null;
  }
}

export function failureStateWord(call: CardCall, failed: boolean): StateWord | null {
  if (call.state === 'done' && failed) return { word: 'ошибка', tone: 'danger' };
  return callStateWord(call);
}

export function formatWeight(value: number): string {
  return `${numberText(value)} г`;
}

export function deltaNumber(diff: number, unit = ''): string {
  const rounded = Math.round(diff * 1000) / 1000;
  const sign = rounded > 0 ? '+' : rounded < 0 ? '−' : '';
  const text = `${sign}${numberText(Math.abs(rounded))}`;
  return unit ? `${text} ${unit}` : text;
}

export function deltaDuration(seconds: number): string {
  const rounded = Math.round(seconds);
  const sign = rounded > 0 ? '+' : rounded < 0 ? '−' : '';
  const body = rounded === 0 ? '0 с' : durationSeconds(Math.abs(rounded));
  return `${sign}${body}`;
}

export function valueOrEmpty(value: Json | undefined): string {
  return typeof value === 'string' ? value.trim() : '';
}

export function finiteNumber(value: Json | undefined): number | null {
  const n = num(value);
  return n === null ? null : n;
}

export function positiveIndex(value: Json | undefined): string {
  const n = finiteNumber(value);
  return n === null ? '' : String(n);
}

export function booleanFlag(value: Json | undefined): boolean | null {
  return bool(value);
}

export function dataList(value: Json | undefined): JsonObject[] {
  return list(value).filter(isObject);
}

export function completeDimensions(bbox: JsonObject): { x: number; y: number; z: number } | null {
  const min = list(bbox.min);
  const max = list(bbox.max);
  if (min.length < 3 || max.length < 3) return null;
  const values = [0, 1, 2].map((index) => {
    const lo = finiteNumber(min[index]);
    const hi = finiteNumber(max[index]);
    return lo === null || hi === null ? null : Math.abs(hi - lo);
  });
  if (values.some((item) => item === null)) return null;
  return { x: values[0]!, y: values[1]!, z: values[2]! };
}
