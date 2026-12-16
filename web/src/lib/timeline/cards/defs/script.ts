// Скрипт: Pi (`codemode`) показывает вложенные вызовы отдельными строками ленты, а свою строку
// оставляет только на ошибку самого скрипта; чистый поиск инструментов через `api()` — своей
// компактной карточкой. OpenCode (`execute`) перечисляет вызовы под строкой и показывает код.
import { fmt } from '#lib/format/ru.js';
import { clip, say } from '../copy';
import { str } from '../json';
import { toolFamily, toolId } from '../toolId';
import { lookupOperationName } from './tools';
import type { CardCall, CardLogic } from '../types';

const MAX_CODE = 8192;
const MAX_LOOKUPS = 64;
const MAX_NAME = 200;
const MAX_PREVIEW_ITEMS = 4;
const MAX_PREVIEW_CHARS = 72;
const MAX_PREVIEW_NAME = 28;
const MAX_PROVIDER = 24;
const TOOL_NAME = /^[A-Za-z0-9_.:/-]+$/;
const MCP_NAME = /^mcp__[A-Za-z0-9_-]+__[A-Za-z0-9_.:/-]+$/;
const SERVER_TOOL_NAME = /^[A-Za-z0-9_-]+\.[A-Za-z0-9_.:/-]+$/;

const PROVIDERS: Record<string, string> = {
  taiga: 'Taiga',
  context7: 'Context7',
  canterlot: 'Canterlot',
  forgejo: 'Forgejo',
  gitlab: 'GitLab',
  wiki: 'Вики',
  meeting: 'Встречи',
  browser: 'Браузер'
};

export interface LookupData {
  code: string;
  names: string[];
  /** Общий сервер всех запрошенных инструментов; пусто, если серверы разные или неизвестны. */
  provider: string;
}

export interface ScriptData {
  calls: number;
  /** Разобранный чистый поиск инструментов; у скрипта с вызовами `null`. */
  lookup: LookupData | null;
}

export interface LookupPreviewItem {
  text: string;
  full: string;
}

export interface LookupPreview {
  items: LookupPreviewItem[];
  /** Сколько имён не попало в сводку; они видны в раскрытии. */
  hidden: number;
}

/** Короткая сводка имён для закрытой карточки: длинные и лишние имена ждут раскрытия. */
export function lookupPreview(names: readonly string[]): LookupPreview {
  const items: LookupPreviewItem[] = [];
  let used = 0;
  for (const full of names) {
    if (items.length >= MAX_PREVIEW_ITEMS) break;
    const text = full.length > MAX_PREVIEW_NAME ? `${full.slice(0, MAX_PREVIEW_NAME - 1).trimEnd()}…` : full;
    const next = used + (items.length > 0 ? 3 : 0) + text.length;
    if (items.length > 0 && next > MAX_PREVIEW_CHARS) break;
    items.push({ text, full });
    used = next;
  }
  return { items, hidden: names.length - items.length };
}

function isBoundary(code: string, at: number): boolean {
  return !/[A-Za-z0-9_$]/.test(code[at] ?? '');
}

function isLineTerminator(char: string): boolean {
  return char === '\n' || char === '\r' || char === '\u2028' || char === '\u2029';
}

function skipSpace(code: string, at: number): number {
  while (at < code.length && /\s/.test(code[at]!)) at += 1;
  return at;
}

/** Пробелы после `return` без перевода строки: иначе JS ставит точку с запятой до вызова. */
function skipReturnSpace(code: string, at: number): number {
  while (at < code.length && /\s/.test(code[at]!) && !isLineTerminator(code[at]!)) at += 1;
  return at;
}

function keyword(code: string, at: number, word: string): number | null {
  if (!code.startsWith(word, at) || !isBoundary(code, at + word.length)) return null;
  return at + word.length;
}

/** Простой строковый литерал в кавычках без экранирования и перевода строк. */
function literal(code: string, at: number): { value: string; next: number } | null {
  const quote = code[at];
  if (quote !== '"' && quote !== "'") return null;
  let end = at + 1;
  while (end < code.length) {
    const char = code[end]!;
    if (char === quote) {
      const value = code.slice(at + 1, end);
      return value ? { value, next: end + 1 } : null;
    }
    if (char === '\\' || char === '\n' || char === '\r' || char === '\u2028' || char === '\u2029' || char < ' ' || char === '\u007f') return null;
    if (end - at - 1 >= MAX_NAME) return null;
    end += 1;
  }
  return null;
}

function acceptedName(name: string): boolean {
  if (name.length === 0 || name.length > MAX_NAME || !TOOL_NAME.test(name)) return false;
  if (MCP_NAME.test(name)) return true;
  const id = toolId(name);
  if (!id.startsWith('other.') && !id.startsWith('mcp.')) return true;
  return SERVER_TOOL_NAME.test(name);
}

/**
 * Узкий разбор чистого поиска: только `return [await] api("имя", …)` с простыми строковыми
 * литералами и необязательными пробелами, завершающей запятой, точкой с запятой и переводом строки.
 * Никакого исполнения и чтения ответа: имена и число берутся только из литералов скрипта.
 */
export function parseLookupScript(code: string): { code: string; names: string[] } | null {
  if (code.length === 0 || code.length > MAX_CODE) return null;
  let at = skipSpace(code, 0);
  const ret = keyword(code, at, 'return');
  if (ret === null) return null;
  at = skipReturnSpace(code, ret);
  const awaited = keyword(code, at, 'await');
  if (awaited !== null) at = skipSpace(code, awaited);
  const api = keyword(code, at, 'api');
  if (api === null) return null;
  at = skipSpace(code, api);
  if (code[at] !== '(') return null;
  at += 1;
  const names: string[] = [];
  for (;;) {
    at = skipSpace(code, at);
    if (code[at] === ')') {
      if (names.length === 0) return null;
      at += 1;
      break;
    }
    const parsed = literal(code, at);
    if (!parsed || !acceptedName(parsed.value)) return null;
    names.push(parsed.value);
    if (names.length > MAX_LOOKUPS) return null;
    at = skipSpace(code, parsed.next);
    if (code[at] === ',') {
      at = skipSpace(code, at + 1);
      if (code[at] === ')') {
        at += 1;
        break;
      }
      continue;
    }
    if (code[at] === ')') {
      at += 1;
      break;
    }
    return null;
  }
  at = skipSpace(code, at);
  if (code[at] === ';') at = skipSpace(code, at + 1);
  if (at !== code.length) return null;
  return { code, names };
}

function providerOf(raw: string): { key: string; label: string } {
  const id = toolId(raw);
  const family = toolFamily(id);
  if (Object.hasOwn(PROVIDERS, family)) return { key: family, label: PROVIDERS[family]! };
  if (id.startsWith('mcp.')) {
    const server = id.split('.')[1] ?? '';
    return server ? { key: `mcp:${server}`, label: server } : { key: '', label: '' };
  }
  if (id.startsWith('other.')) {
    const rest = id.slice('other.'.length);
    const dot = rest.indexOf('.');
    if (dot > 0) {
      const server = rest.slice(0, dot);
      return { key: `server:${server}`, label: server };
    }
  }
  return { key: family ? `family:${family}` : '', label: '' };
}

function lookupData(code: string, names: string[]): LookupData {
  const providers = names.map(providerOf);
  const first = providers[0];
  const same = first && first.key !== '' && providers.every((item) => item.key === first.key);
  return {
    code,
    names: names.map((raw) => lookupOperationName(toolId(raw)) ?? raw),
    provider: same ? first.label : ''
  };
}

function lookupLine(call: CardCall, data: LookupData): string {
  const provider = data.provider ? clip(data.provider, MAX_PROVIDER) : '';
  const where = provider ? ` ${provider}` : '';
  const tail = ` · ${data.names.length}`;
  if (call.state === 'running') return say(call.voice, `Изучает инструменты${where}${tail}`, `Изучение инструментов${where}${tail}`);
  if (call.state === 'done') return say(call.voice, `Изучила инструменты${where}${tail}`, `Изучение инструментов${where}${tail}`);
  if (call.state === 'error') return say(call.voice, `Не изучила инструменты${where}${tail}`, `Изучение инструментов${where}${tail}`);
  return `Изучение инструментов${where}${tail}`;
}

export const script: CardLogic<ScriptData> = {
  // Скрипт без вызовов остаётся обычным блоком инструмента и сворачивается вместе с соседним шумом.
  noise: true,
  parse: (call) => {
    if (call.nested > 0) return { calls: call.nested, lookup: null };
    if (call.partial || call.block.truncated) return null;
    if (!call.hasInput || Object.keys(call.input).some((key) => key !== 'code')) return null;
    const code = str(call.input.code);
    if (!code.trim()) return null;
    const parsed = parseLookupScript(code);
    if (!parsed) return null;
    return { calls: 0, lookup: lookupData(parsed.code, parsed.names) };
  },
  summary: (call, data) => {
    if (data.lookup) return lookupLine(call, data.lookup);
    return `Скрипт: ${data.calls} ${fmt.plural(data.calls, ['вызов', 'вызова', 'вызовов'])}`;
  }
};

export interface ExecuteData {
  /** Код из входа вызова; история может оборвать его хвост. */
  code: string;
  /** Код пришёл не целиком. */
  cut: boolean;
  /** Сколько вызовов сделал скрипт; у OpenCode они видны карточками под строкой. */
  calls: number;
}

export const execute: CardLogic<ExecuteData> = {
  noise: true,
  label: 'Скрипт',
  parse(call) {
    const code = str(call.input.code);
    if (!code.trim()) return null;
    return { code, cut: call.partial, calls: call.nested };
  },
  summary: (_call, data) =>
    data.calls > 0
      ? `Скрипт: ${data.calls} ${fmt.plural(data.calls, ['вызов', 'вызова', 'вызовов'])}`
      : 'Скрипт'
};
