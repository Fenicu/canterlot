// MCP-сервер Agent F: он водит Firefox владельца. Значимые действия стоят своей строкой,
// чтения и служебные вызовы сворачиваются семейством «Смотрит в браузере».
import { fmt } from '#lib/format/ru.js';
import { toolTiming } from '#lib/timeline/present.js';
import { BROWSER_READS } from '../browserTools';
import { isObject, list, parseJson, str, type Json } from '../json';
import { clip, say } from '../copy';
import { agentFServer, toolId } from '../toolId';
import { domainOf } from './web';
import type { CardCall, CardLogic, StateWord } from '../types';

export { BROWSER_ACTIONS, BROWSER_READS } from '../browserTools';

/** Подряд идущие чтения и служебные вызовы браузера собираются в одну строку. */
export const BROWSER_FOLD = 'browser';

const SEARCH_OPS = new Set(['find', 'find_in_page', 'search_history', 'search_bookmarks']);
const MASK = '[скрыто]';

export interface BrowserTab {
  number: string;
  title: string;
  url: string;
}

/** Разобранный ответ Agent F: шапка вкладки, эффекты, изменения и текст результата. */
export interface AgentResult {
  tab: BrowserTab | null;
  effects: string[];
  changes: string[];
  result: string;
}

export interface BrowserFind {
  /** Настоящее число совпадений, если оно названо в ответе; иначе число показанных строк. */
  total: number;
  shown: number;
  partial: boolean;
  items: string[];
}

export interface BrowserTabRow {
  number: string;
  title: string;
  url: string;
  domain: string;
  current: boolean;
}

export interface BrowserConsole {
  errors: number;
  warnings: number;
  messages: number;
  total: number;
}

export interface BrowserNetwork {
  total: number;
  success: number;
  redirects: number;
  clientErrors: number;
  serverErrors: number;
  failed: number;
}

export type BrowserWaitOutcome = 'met' | 'timeout' | 'unknown';

export interface BrowserData {
  op: string;
  /** Имя сервера Agent F: `agent-f-mini2`, чтобы два браузера различались. */
  server: string;
  tab: BrowserTab | null;
  action: string;
  /** Имя элемента или поля из строки результата; без неё — `selector`/`ref` из аргументов. */
  name: string;
  typed: string;
  keys: string;
  /** Выбранное значение или файлы — то, что действие называет своим словом. */
  value: string;
  files: string[];
  code: string;
  effects: string[];
  changes: string[];
  result: string;
  error: string;
  errorCode: string;
  hasImage: boolean;
  title: string;
  url: string;
  domain: string;
  find: BrowserFind | null;
  tabs: BrowserTabRow[] | null;
  consoleSummary: BrowserConsole | null;
  networkSummary: BrowserNetwork | null;
  waitCondition: string;
  waitTarget: string;
  waitOutcome: BrowserWaitOutcome;
  /** Обёртка ответа оборвана: показываем только инертный фрагмент, без выводов о результате. */
  partial: boolean;
}

/** Безопасная часть адреса для показа и ссылки: без логина, пароля, запроса и якоря. */
function safePageUrl(raw: string): string {
  const text = (raw ?? '').trim();
  if (!text) return '';
  try {
    const url = new URL(text);
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return '';
    return `${url.origin}${url.pathname}`;
  } catch {
    return '';
  }
}

/** Убирает чувствительные части из адресов внутри уже полученного текста, не трогая остальное. */
function sanitizeUrls(text: string): string {
  return text.replace(/https?:\/\/[^\s"'<>)]*/g, (match) => {
    const tail = /[.,;:]+$/.exec(match)?.[0] ?? '';
    const core = tail ? match.slice(0, -tail.length) : match;
    const safe = safePageUrl(core);
    return safe ? `${safe}${tail}` : match;
  });
}

/** Ответ иногда приходит обёрнутым в `{"result": "…"}`; берём текст из него даже при обрыве. */
function parseEnvelope(text: string): { parsed: AgentResult; partial: boolean; operationResult: string } {
  const raw = text.trim();
  let body = raw;
  let partial = false;
  if (raw.startsWith('{')) {
    const value = parseJson(raw);
    if (isObject(value.value) && typeof value.value.result === 'string') {
      body = value.value.result.trim();
      partial = value.partial;
    }
  }
  const lines = body.split('\n');
  let tab: BrowserTab | null = null;
  let rest = lines;
  const first = (lines[0] ?? '').trim();
  const stripped = first.replace(/^\[[^\]]*\]\s*/, '');
  const header = /^tab\s+(\d+)\s+"([^"]*)"\s+(\S+)/.exec(stripped);
  if (header) {
    tab = { number: header[1]!, title: header[2]!, url: header[3]! };
    rest = lines.slice(1);
  } else if (stripped !== first) {
    rest = [stripped, ...lines.slice(1)];
  }

  let section: 'result' | 'effects' | 'changes' = 'result';
  const effects: string[] = [];
  const changes: string[] = [];
  const result: string[] = [];
  const operation: string[] = [];
  let inPage = false;
  for (const rawLine of rest) {
    const line = rawLine.replace(/\s+$/, '');
    const head = line.trim();
    if (/^<<<page-content\s*$/.test(head)) {
      inPage = true;
      result.push(line);
      continue;
    }
    if (/^page-content>>>\s*$/.test(head)) {
      inPage = false;
      result.push(line);
      continue;
    }
    // Содержимое страницы — литерал: заголовки разделов внутри него не события конверта.
    if (inPage) {
      result.push(line);
      continue;
    }
    if (/^Effects:$/.test(head)) {
      section = 'effects';
      continue;
    }
    if (/^Changes since your last call:$/.test(head)) {
      section = 'changes';
      continue;
    }
    if (/^Result:$/.test(head)) {
      section = 'result';
      continue;
    }
    if (/^\[since=[^\]]*\]$/.test(head)) continue;
    if (section === 'effects') {
      // Оборванная обёртка показывает только безопасный фрагмент, без выдуманных эффектов.
      if (!partial && head) effects.push(stripBullet(line));
    } else if (section === 'changes') {
      if (!partial && head) changes.push(stripBullet(line));
    } else {
      result.push(line);
      operation.push(line);
    }
  }
  return { parsed: { tab, effects, changes, result: cleanResult(result) }, partial, operationResult: cleanResult(operation) };
}

function stripBullet(line: string): string {
  return line.replace(/^\s*[-*]\s*/, '').trim();
}

/** Строки без служебной разметки Agent F: подписи `Result:`, маркеров страницы и токена `[since=…]`. */
function cleanResult(lines: string[]): string {
  return lines
    .join('\n')
    .replace(/^\s*<<<page-content\s*$/gm, '')
    .replace(/^\s*page-content>>>\s*$/gm, '')
    .replace(/<<<page-content|page-content>>>/g, '')
    .replace(/\s*\[ref=e\d+\]/g, '')
    .trim();
}

/**
 * Разбор ответа Agent F. Первая строка несёт метку браузера и шапку вкладки
 * `tab N "title" url`; дальше идут блоки `Effects:`, `Changes since your last call:` и `Result:`.
 */
export function parseAgentResult(text: string): AgentResult {
  return parseEnvelope(text).parsed;
}

/** Ошибка Agent F: `Error (stale_ref): …` или просто `Error: …`. */
export function agentError(text: string): { code: string; message: string } | null {
  const line = text.split('\n').find((part) => part.trim())?.trim() ?? '';
  const match = /^Error(?:\s*\(([^)]+)\))?:\s*(.*)$/.exec(line);
  return match ? { code: match[1] ?? '', message: (match[2] ?? '').trim() } : null;
}

function firstActionLine(text: string): string {
  return text.split('\n').find((part) => part.trim())?.trim() ?? '';
}

/** Имя элемента из строки `Clicked <role> "<name>" [ref=…]`. */
export function clickedName(text: string): string {
  return /Clicked\s+[^"\n]*?"([^"]+)"/.exec(firstActionLine(text))?.[1]?.trim() ?? '';
}

/** Имя поля из строки `Typed into <role> "<name>"` или ошибки ввода в это поле. */
export function typedField(text: string): string {
  const line = firstActionLine(text).replace(/^Error(?:\s*\([^)]+\))?:\s*/i, '');
  const match = /^(?:Typed into|Cannot type into|Could not type into)\s+[A-Za-z][\w-]*\s+"([^"]+)"/i.exec(line);
  return match?.[1]?.trim() ?? '';
}

/** Имя перетаскиваемого элемента из строки `Dragged <role> "<name>"`. */
export function draggedName(text: string): string {
  return /Dragged\s+[^"\n]*?"([^"]+)"/.exec(firstActionLine(text))?.[1]?.trim() ?? '';
}

/**
 * Строка блока `Effects:` словами владельца: переход на домен, появившееся окно,
 * открывшаяся вкладка. Перемещение фокуса не показывает: это не событие для владельца.
 */
export function shortenEffect(line: string): string {
  const text = stripBullet(line).replace(/\s*\[ref=[^\]]*\]/g, '').trim();
  if (!text || /^focus\s+moved/i.test(text)) return '';
  if (/(?:dialog|alertdialog|window)\s+"([^"]+)"/i.test(text) && /appear|open/i.test(text)) {
    return `появилось окно «${/(?:dialog|alertdialog|window)\s+"([^"]+)"/i.exec(text)![1]!}»`;
  }
  const nav = /navigat\w*\s+(?:tab\s+\d+\s+)?to\s+(https?:\/\/\S+)/i.exec(text);
  if (nav) {
    const domain = domainOf(safePageUrl(nav[1]!));
    if (domain) return `перешла на ${domain}`;
  }
  const tab = /(?:new\s+tab|tab)\s+"([^"]+)"/i.exec(text);
  if (tab && /open|creat|appear/i.test(text)) return `открылась вкладка «${tab[1]}»`;
  if (/new tab|opened a tab/i.test(text)) return 'открылась вкладка';
  return clip(sanitizeUrls(text.replace(/\.$/, '')), 100);
}

function baseName(path: string): string {
  return path.split(/[\\/]/).pop() ?? path;
}

function fileNames(value: Json | undefined): string[] {
  // В строку идут только имена файлов: каталоги из пути целиком не показываем.
  const nameOf = (path: string): string[] => {
    const name = baseName(path.trim());
    return name ? [name] : [];
  };
  if (typeof value === 'string') return nameOf(value);
  return list(value).flatMap((item) => {
    if (typeof item === 'string') return nameOf(item);
    if (isObject(item)) {
      const path = str(item.path) || str(item.name);
      return path ? nameOf(path) : [];
    }
    return [];
  });
}

/** Выбор `select_option` из массива схемы: строки и числа как есть, объекты не читаем. */
function choiceNames(value: Json | undefined): string {
  const items = Array.isArray(value) ? value : typeof value === 'string' || typeof value === 'number' ? [value] : [];
  return items
    .flatMap((item) => {
      if (typeof item === 'string') return item.trim() ? [item.trim()] : [];
      if (typeof item === 'number' && Number.isFinite(item)) return [String(item)];
      return [];
    })
    .join(', ');
}

/** Вкладка из входа: схема отдаёт её числом, прежняя строковая форма ещё валидна в показе. */
function tabName(value: Json | undefined): string {
  if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  return str(value).trim();
}

/** Имена клавиш и модификаторов, которые строка `press_key` вправе назвать по имени. */
const KEY_NAMES = new Set([
  'control', 'ctrl', 'alt', 'shift', 'meta', 'cmd', 'command', 'option', 'super', 'win',
  'enter', 'escape', 'esc', 'tab', 'backspace', 'delete', 'del', 'insert', 'home', 'end',
  'pageup', 'pagedown', 'arrowup', 'arrowdown', 'arrowleft', 'arrowright', 'up', 'down', 'left', 'right',
  'space', 'spacebar'
]);

function keyPart(part: string): boolean {
  if (!part || part.length > 24 || /[\u0000-\u001f\u007f]/.test(part)) return false;
  if (part.length === 1) {
    const code = part.charCodeAt(0);
    return code >= 33 && code <= 126;
  }
  const lower = part.toLowerCase();
  if (KEY_NAMES.has(lower)) return true;
  const fn = /^f(\d{1,2})$/.exec(lower);
  return fn !== null && Number(fn[1]) >= 1 && Number(fn[1]) <= 24;
}

/** Одна клавиша или аккорд через `+`; пустая часть от ведущего/хвостового `+` не проходит. */
function keyToken(token: string): boolean {
  return token.length > 0 && token.length <= 40 && token.split('+').every(keyPart);
}

/**
 * Последовательность клавиш из строки схемы: аккорды через пробел.
 * Произвольный текст и управляющие символы сюда не проходят — строка останется общей.
 */
function keySequence(value: Json | undefined): string {
  if (typeof value !== 'string' || /[\u0000-\u001f\u007f]/.test(value)) return '';
  const clean = value.trim().replace(/ +/g, ' ');
  if (!clean || clean.length > 240) return '';
  const tokens = clean.split(' ');
  if (tokens.length > 32) return '';
  return tokens.every(keyToken) ? tokens.join(' ') : '';
}

/** Прежняя форма `press_key`: массив имён клавиш одного аккорда. */
function keyList(value: Json | undefined): string {
  return list(value)
    .flatMap((item) => {
      if (typeof item !== 'string') return [];
      const clean = item.trim();
      return keyToken(clean) ? [clean] : [];
    })
    .join(' + ');
}

/** Клавиши вызова: прежний `key`, затем строка `keys`, затем массив `keys`. */
function pressKeys(input: CardCall['input']): string {
  return keySequence(input.key) || keySequence(input.keys) || keyList(input.keys);
}

function query(input: CardCall['input']): string {
  return clip(str(input.query) || str(input.pattern) || str(input.text), 40);
}

/** Слово действия: идёт — своё, своя кончила — женское, делегат — безличное. */
function verb(call: CardCall, running: string, done: string, neutral: string): string {
  if (call.state === 'running') return running;
  // Ошибка и обрыв не состоялись: прошедшее время оставим только готовому вызову.
  if (call.state === 'error') return call.voice === 'she' ? `Не ${done.charAt(0).toLowerCase()}${done.slice(1)}` : neutral;
  if (call.state !== 'done') return neutral;
  return say(call.voice, done, neutral);
}

function pageWord(title: string, domain: string): string {
  return [title ? `«${clip(title, 70)}»` : '', domain].filter(Boolean).join(' · ');
}

function findResult(text: string): BrowserFind | null {
  const items: string[] = [];
  let total: number | null = null;
  let recognized = false;
  let partial = false;
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim();
    if (!line) continue;
    if (/^No matches?\b/i.test(line)) {
      total = 0;
      recognized = true;
      continue;
    }
    const found = /^Found\s+(\d+)\s+matches?\b/i.exec(line);
    if (found) {
      total = Number(found[1]);
      recognized = true;
      continue;
    }
    if (/^Found\s+matches?\b/i.test(line) || /^(?:Matches|Search results):/i.test(line)) {
      recognized = true;
      continue;
    }
    const showing = /(?:^Showing\s+|\(showing\s+)(\d+)(?:\s+of\s+(\d+))?/i.exec(line);
    if (showing) {
      recognized = true;
      if (showing[2] !== undefined) {
        total = Number(showing[2]);
        if (Number(showing[1]) < total) partial = true;
      } else {
        partial = true;
      }
      continue;
    }
    if (!/^[-*]/.test(rawLine) && /\b(?:showing|truncated|limited|not all|more matches)\b/i.test(line)) {
      recognized = true;
      partial = true;
      continue;
    }
    const bullet = /^(?:[-*]|\d+[.)])\s+(.+)$/.exec(rawLine);
    if (!bullet) continue;
    let item = bullet[1]!.trim();
    if ((item.startsWith('"') && item.endsWith('"')) || (item.startsWith("'") && item.endsWith("'"))) item = item.slice(1, -1).trim();
    if (item) {
      items.push(item);
      recognized = true;
    }
  }
  if (!recognized) return null;
  if (total === null) total = items.length;
  const shown = items.length;
  const isPartial = partial || total > shown || /\b(?:truncated|limited|more matches|not all)\b/i.test(text);
  return { total, shown, partial: isPartial, items };
}

function tabList(text: string): BrowserTabRow[] | null {
  const rows: BrowserTabRow[] = [];
  let recognized = false;
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim();
    if (!line) continue;
    if (/^No (?:open )?tabs\b/i.test(line)) return [];
    if (/^(?:Tabs|Open tabs|Вкладки)(?:\s*:)?$/i.test(line)) {
      recognized = true;
      continue;
    }
    const body = line.replace(/^(?:[-*]|\d+[.)])\s+/, '');
    const match = /^(?:tab\s+)?(?:\[?(\d+)\]?\s+)?(?:"([^"]+)"|'([^']+)'|(.+?))\s+(https?:\/\/\S+)(?:\s+\((current|active|текущая)\))?\s*$/i.exec(body);
    if (!match) continue;
    const url = safePageUrl(match[5]!);
    if (!url) continue;
    rows.push({
      number: match[1] ?? '',
      title: clip(match[2] ?? match[3] ?? match[4] ?? '', 100),
      url,
      domain: domainOf(url),
      current: Boolean(match[6])
    });
    recognized = true;
  }
  return recognized ? rows : null;
}

function consoleSummary(text: string): BrowserConsole | null {
  let errors = 0;
  let warnings = 0;
  let messages = 0;
  let recognized = false;
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim();
    const match = /^(?:[-*]\s*)?(?:\[)?(error|warn|warning|info|log|debug)(?:\])?\s*[:\-]?\s+\S/i.exec(line);
    if (!match) continue;
    recognized = true;
    const level = match[1]!.toLowerCase();
    if (level === 'error') errors += 1;
    else if (level === 'warn' || level === 'warning') warnings += 1;
    else messages += 1;
  }
  return recognized ? { errors, warnings, messages, total: errors + warnings + messages } : null;
}

function networkSummary(text: string): BrowserNetwork | null {
  let success = 0;
  let redirects = 0;
  let clientErrors = 0;
  let serverErrors = 0;
  let failed = 0;
  let recognized = false;
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim().replace(/^(?:[-*]|\d+[.)])\s+/, '');
    const first = /^(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+\S+\s+(\d{3}|failed|blocked|error|canceled|cancelled|timeout)\b/i.exec(line);
    const second = /^(\d{3}|failed|blocked|error|canceled|cancelled|timeout)\s+(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+\S+\b/i.exec(line);
    const status = (first?.[1] ?? second?.[1] ?? '').toLowerCase();
    if (!status) continue;
    recognized = true;
    if (/^\d{3}$/.test(status)) {
      const code = Number(status);
      if (code >= 200 && code < 300) success += 1;
      else if (code >= 400 && code < 500) clientErrors += 1;
      else if (code >= 500) serverErrors += 1;
      else redirects += 1;
    } else {
      failed += 1;
    }
  }
  if (!recognized) return null;
  return { total: success + redirects + clientErrors + serverErrors + failed, success, redirects, clientErrors, serverErrors, failed };
}

function waitConditionOf(input: CardCall['input']): { nom: string; gen: string } {
  const raw = str(input.condition).trim();
  if (raw) {
    const text = clip(raw, 80);
    return { nom: `условие «${text}»`, gen: `условия «${text}»` };
  }
  const text = (str(input.text) || str(input.query) || str(input.title)).trim();
  if (text) {
    const clean = clip(text, 60);
    return { nom: `текст «${clean}»`, gen: `текста «${clean}»` };
  }
  const selector = (str(input.selector) || str(input.role)).trim();
  if (selector) {
    const clean = clip(selector, 60);
    return { nom: `элемент «${clean}»`, gen: `элемента «${clean}»` };
  }
  const domain = domainOf(safePageUrl(str(input.url)));
  if (domain) return { nom: `адрес ${domain}`, gen: `адреса ${domain}` };
  return { nom: 'изменения страницы', gen: 'изменения страницы' };
}

function waitOutcomeOf(operationResult: string, error: { code: string; message: string } | null, partial: boolean): BrowserWaitOutcome {
  if (partial) return 'unknown';
  if (error && /^timeout$/i.test(error.code)) return 'timeout';
  const first = firstActionLine(operationResult);
  if (/^Condition met(?:\s*:|\s*$)/i.test(first)) return 'met';
  if (/^(?:Timed\s*out|Timeout)\s+waiting\s+for\b/i.test(first)) return 'timeout';
  return 'unknown';
}

function isBenignTypedValue(value: string, field: string, result: string): boolean {
  const line = firstActionLine(result);
  return (
    value.length > 0 &&
    /^\d{1,2}$/.test(value) &&
    Number(value) >= 1 &&
    Number(value) <= 31 &&
    /\bspinbutton\b/i.test(line) &&
    /(?:день\s+месяца|day\s+of\s+month)/i.test(field)
  );
}

function safeEncode(encode: (value: string) => string, value: string): string {
  try {
    return encode(value);
  } catch {
    return '';
  }
}

/** Варианты записи значения, которые сервер мог отразить в тексте или адресе. */
function typedVariants(secret: string): string[] {
  if (!secret) return [];
  const json = JSON.stringify(secret).slice(1, -1);
  const html = secret.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
  return [...new Set([secret, safeEncode(encodeURI, secret), safeEncode(encodeURIComponent, secret), json, html])].filter(Boolean).sort((a, b) => b.length - a.length);
}

/** Безопасное имя поля: знакомое слово сохраняется, значения селектора, цифры и эхо — нет. */
function scrubFieldName(name: string, secret: string): string {
  let out = name;
  for (const variant of typedVariants(secret)) out = out.split(variant).join(MASK);
  out = out.replace(/\[[^\]\s]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\]]+)\]/g, (match) => {
    const at = match.indexOf('=');
    return `${match.slice(0, at + 1)}${MASK}]`;
  });
  out = out.replace(/"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'/g, `"${MASK}"`);
  out = out.replace(/\d+/g, MASK);
  return out.trim();
}

const TYPE_ERROR_LABELS: Readonly<Record<string, string>> = Object.freeze({
  invalid: 'Недопустимое значение',
  timeout: 'Истекло время ожидания',
  stale_ref: 'Элемент устарел',
  bad_selector: 'Некорректный селектор',
  failed: 'Ошибка ввода',
  error: 'Ошибка ввода'
});

function knownTypeErrorCode(error: { code: string; message: string } | null): string {
  const raw = (error?.code ?? '').trim().toLowerCase();
  return Object.hasOwn(TYPE_ERROR_LABELS, raw) ? raw : '';
}

function safeTypeErrorCode(error: { code: string; message: string } | null): string {
  return knownTypeErrorCode(error);
}

/** Категория ошибки ввода без свободного текста, значения и длины. */
function maskedTypeError(error: { code: string; message: string } | null): string {
  if (!error) return '';
  const code = knownTypeErrorCode(error);
  if (code === 'invalid' && /\bnot allowed\b/i.test(error.message)) return 'Значение не разрешено (not allowed).';
  const label = code ? TYPE_ERROR_LABELS[code]! : 'Ошибка ввода';
  return code ? `${label} (${code}).` : `${label}: ${MASK}.`;
}

/** Полный результат ответа: без обрыва, пропусков, provisional и незавершённого состояния. */
function trustedResultEvidence(call: CardCall, incompleteEnvelope: boolean): boolean {
  if (incompleteEnvelope) return false;
  const result = call.result;
  return Boolean(result && result.state === 'final' && !result.truncated && !result.provisional && !result.sawGap && !result.revisionGap);
}

/** Полный результат и полный вызов: только они годятся для положительных выводов. */
function completeNativeEvidence(call: CardCall, incompleteEnvelope: boolean): boolean {
  if (!trustedResultEvidence(call, incompleteEnvelope)) return false;
  const callBlock = call.block;
  return (
    !call.partial &&
    callBlock.state === 'final' &&
    !callBlock.truncated &&
    !callBlock.provisional &&
    !callBlock.sawGap &&
    !callBlock.revisionGap
  );
}

/** Только простой безопасный селектор без значений/цифр или ref без цифр; иначе метка будет нейтральной. */
function safeTypeFallback(input: CardCall['input']): string {
  const selector = str(input.selector).trim();
  if (selector && /^[A-Za-z][A-Za-z-]*(?:#[A-Za-z_-]+)?$/.test(selector)) return selector;
  const ref = str(input.ref).trim();
  if (ref && /^[A-Za-z][A-Za-z_-]*$/.test(ref)) return ref;
  return '';
}

function trustedTypeInput(call: CardCall): boolean {
  const block = call.block;
  return (
    call.hasInput &&
    !call.partial &&
    block.state === 'final' &&
    !block.truncated &&
    !block.provisional &&
    !block.sawGap &&
    !block.revisionGap
  );
}

/** В неизвестном ответе консоли или сети оставляем только безопасные простые строки без заголовков, тел и разметки. */
function safeFallbackText(text: string): string {
  const kept: string[] = [];
  let suppressRest = false;
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim();
    if (!line) continue;
    if (suppressRest) continue;
    const indented = /^\s/.test(rawLine);
    const structured = /[:={}"'`\\]/.test(line) || /\b(?:cookie|set-cookie|authorization|proxy-authorization|bearer|payload|body|headers?|token|password|secret|session)\b/i.test(line);
    if (indented || structured) {
      suppressRest = true;
      continue;
    }
    if (!/^[\p{L}\p{N} ,.!?()«»-]+$/u.test(line)) continue;
    if (!/\p{L}/u.test(line)) continue;
    if (!/(?<![\p{L}\p{N}_])(?:unavailable|not\s+available|not\s+supported|disabled|empty|absent|failed|failure|error|invalid|blocked|denied|missing|down|could\s+not|cannot|can't|went\s+wrong|no\s+(?:data|capture|logs?|messages?|requests?|response)|недоступн\p{L}*|не\s+поддерживается|пуст\p{L}*|нет\s+данных|нет\s+записей|не\s+удалось|ошибк\p{L}*)(?![\p{L}\p{N}_])/iu.test(line)) continue;
    kept.push(line);
  }
  return kept.join('\n');
}

function waitElapsedMs(call: CardCall, now: number): number | null {
  if (call.block.approvedBy === 'cli_policy') return null;
  const timing = toolTiming(call.block, call.result, call.state === 'running');
  if (timing.finishedAt !== null) return Math.max(0, timing.finishedAt - timing.startedAt);
  if (call.state === 'running') return Math.max(0, now - timing.startedAt);
  return null;
}

function waitDuration(call: CardCall, now: number): string {
  const ms = waitElapsedMs(call, now);
  return ms === null ? '' : ` · ${fmt.duration(ms)}`;
}

function waitLine(call: CardCall, data: BrowserData, now: number): string {
  const condition = data.waitCondition || 'изменения страницы';
  if (call.state === 'running') return `Ждёт появления ${data.waitTarget || condition}${waitDuration(call, now)}`;
  if (call.state === 'interrupted') return `Ожидание прервано: ${condition}`;
  if (call.state === 'error') {
    if (data.waitOutcome === 'timeout') return `Таймаут ожидания: ${condition}${waitDuration(call, now)}`;
    return `Ошибка ожидания: ${condition}${waitDuration(call, now)}`;
  }
  if (data.waitOutcome === 'timeout') return `Таймаут ожидания: ${condition}${waitDuration(call, now)}`;
  if (data.waitOutcome === 'met') return `Условие выполнено: ${condition}${waitDuration(call, now)}`;
  return `Ожидание завершено: ${condition}${waitDuration(call, now)}`;
}

function browserWord(call: CardCall, data: BrowserData): StateWord | null {
  if (data.partial) return { word: 'оборвано', tone: 'warning' };
  if (data.op === 'wait_for') {
    if (call.state === 'running') return { word: 'идёт', tone: 'accent', live: true };
    if (call.state === 'interrupted') return { word: 'прервано', tone: 'warning' };
    if (call.state === 'error') {
      return data.waitOutcome === 'timeout'
        ? { word: 'таймаут', tone: 'danger' }
        : { word: 'ошибка', tone: 'danger' };
    }
    if (data.waitOutcome === 'timeout') return { word: 'таймаут', tone: 'warning' };
    if (data.waitOutcome === 'met') return { word: 'выполнено', tone: 'success' };
    return null;
  }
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

/** Строка чтения страницы: страница, поиск или служебный вызов браузера. */
function readLine(data: BrowserData): string {
  const where = pageWord(data.title, data.domain);
  const at = data.domain ? ` · ${data.domain}` : '';
  switch (data.op) {
    case 'read_page':
    case 'snapshot':
      return where ? `Страница ${where}` : 'Страница';
    case 'get_html':
      return where ? `HTML ${where}` : 'HTML страницы';
    case 'find':
    case 'find_in_page': {
      const base = `Поиск ${data.value ? `«${clip(data.value, 40)}»` : 'на странице'}${at}`;
      if (!data.find) return base;
      const count = `${data.find.total} ${fmt.plural(data.find.total, ['совпадение', 'совпадения', 'совпадений'])}`;
      const shown = data.find.shown < data.find.total ? `, показано ${data.find.shown}` : '';
      return `${base} · ${count}${shown}`;
    }
    case 'wait_for':
      return data.waitCondition ? `Ждёт появления ${data.waitTarget || data.waitCondition}` : 'Ждёт изменения страницы';
    case 'list_tabs': {
      if (!data.tabs) return 'Вкладки браузера';
      return `Вкладки браузера · ${data.tabs.length} ${fmt.plural(data.tabs.length, ['вкладка', 'вкладки', 'вкладок'])}`;
    }
    case 'list_browsers':
      return 'Браузеры';
    case 'list_containers':
      return 'Контейнеры браузера';
    case 'search_history':
      return `Поиск в истории${data.value ? ` «${data.value}»` : ''}`;
    case 'search_bookmarks':
      return `Поиск в закладках${data.value ? ` «${data.value}»` : ''}`;
    case 'list_downloads':
      return 'Загрузки';
    case 'recently_closed':
      return 'Закрытые вкладки';
    case 'get_console': {
      const base = `Консоль страницы${at}`;
      const summary = data.consoleSummary;
      if (!summary) return base;
      const parts: string[] = [];
      if (summary.errors > 0) parts.push(`${summary.errors} ${fmt.plural(summary.errors, ['ошибка', 'ошибки', 'ошибок'])}`);
      if (summary.warnings > 0) parts.push(`${summary.warnings} ${fmt.plural(summary.warnings, ['предупреждение', 'предупреждения', 'предупреждений'])}`);
      if (summary.messages > 0) parts.push(`${summary.messages} ${fmt.plural(summary.messages, ['сообщение', 'сообщения', 'сообщений'])}`);
      return parts.length > 0 ? `${base} · ${parts.join(', ')}` : base;
    }
    case 'get_network': {
      const base = `Сеть страницы${at}`;
      const summary = data.networkSummary;
      if (!summary) return base;
      return `${base} · ${summary.total} ${fmt.plural(summary.total, ['запрос', 'запроса', 'запросов'])}`;
    }
    case 'get_prefs':
      return 'Настройки браузера';
    case 'set_capture':
      return 'Захват сети';
    case 'set_dialog_policy':
      return 'Политика диалогов';
    case 'label_browser':
      return `Имя браузера${data.value ? ` «${clip(data.value, 40)}»` : ''}`;
    case 'reload_extension':
      return 'Перезагрузка расширения';
    default:
      return `Браузер · ${data.op.replace(/_/g, ' ')}`;
  }
}

export const browser: CardLogic<BrowserData> = {
  label: 'Браузер',
  // Снимок вкладки приходит медиа результата: карточка показывает его сама.
  resultMedia: true,
  link(_call, data) {
    const page = data.op === 'open_tab' || (data.op === 'navigate' && !data.action);
    if (!page || !/^https?:\/\//.test(data.url)) return null;
    return { text: data.title ? clip(data.title, 70) : data.domain, href: data.url, external: true };
  },
  parse(call) {
    const op = call.id.startsWith('browser.') ? call.id.slice('browser.'.length) : '';
    const envelope = parseEnvelope(call.output);
    const parsed = envelope.parsed;
    const incomplete = envelope.partial;
    const input = call.input;
    const rawUrl = parsed.tab?.url ?? str(input.url);
    const complete = completeNativeEvidence(call, incomplete);
    const resultTrusted = trustedResultEvidence(call, incomplete);
    const resultName =
      op === 'type'
        ? resultTrusted
          ? typedField(parsed.result)
          : ''
        : resultTrusted
          ? clickedName(parsed.result) || draggedName(parsed.result)
          : '';
    const fallbackName = op === 'type' ? safeTypeFallback(input) : str(input.selector) || str(input.ref);
    const rawName = resultName || fallbackName;
    const rawTyped = str(input.text);
    const safeInput = op === 'type' && trustedTypeInput(call) && typeof input.text === 'string' && input.text.length > 0;
    const benignTyped =
      op === 'type' &&
      safeInput &&
      complete &&
      call.state === 'done' &&
      resultName.length > 0 &&
      isBenignTypedValue(rawTyped, resultName, parsed.result);
    const maskedType = op === 'type' && !benignTyped;
    const name = maskedType ? scrubFieldName(rawName || 'скрытое поле', rawTyped) : rawName;
    const fieldLabel = name ? `«${clip(name, 60)}»` : '';
    const diagnostic = op === 'get_console' || op === 'get_network';
    const safeUrl = safePageUrl(rawUrl);
    const hasPage = Boolean(parsed.tab || rawUrl);
    const title = maskedType ? (hasPage ? `Страница ввода: ${MASK}` : '') : sanitizeUrls(parsed.tab?.title ?? '');
    const url = maskedType ? '' : safeUrl;
    const domain = maskedType ? '' : domainOf(safeUrl);
    // Схема `upload_file` называет поле `paths`; прежняя форма `files` остаётся запасной.
    const fromPaths = fileNames(input.paths);
    const files = fromPaths.length > 0 ? fromPaths : fileNames(input.files);
    const selectChoice = op === 'select_option' ? choiceNames(input.labels) || choiceNames(input.values) : '';
    const focusTab = op === 'focus_tab' ? tabName(input.tab) : '';
    const rawValue =
      selectChoice || focusTab || str(input.value) || str(input.label) || str(input.option) || files[0] || query(input) || str(input.title) || str(input.name);
    const value = maskedType ? '' : rawValue;
    const error = agentError(parsed.result);
    const errorMessage = error ? (maskedType ? maskedTypeError(error) : diagnostic ? safeFallbackText(error.message) : error.message) : '';
    const maskedEffect = name ? `Поле ${fieldLabel}: эффект ввода скрыт (${MASK}).` : `Эффект ввода скрыт (${MASK}).`;
    const maskedChange = name ? `Другое действие с полем ${fieldLabel} скрыто (${MASK}).` : `Другое действие скрыто (${MASK}).`;
    const effects =
      !complete || call.state !== 'done'
        ? []
        : maskedType
          ? parsed.effects.length > 0
            ? [maskedEffect]
            : []
          : diagnostic
            ? parsed.effects.map(shortenEffect).map(safeFallbackText).filter(Boolean)
            : parsed.effects.map(shortenEffect).filter(Boolean);
    const rawChanges = parsed.changes.map((change) => sanitizeUrls(change));
    const changes = !complete
      ? []
      : maskedType
        ? parsed.changes.length > 0
          ? [maskedChange]
          : []
        : diagnostic
          ? rawChanges.map(safeFallbackText).filter(Boolean)
          : rawChanges;
    const wait = op === 'wait_for' ? waitConditionOf(input) : { nom: '', gen: '' };
    const trustedCounts = complete && call.state === 'done';
    const find = trustedCounts && (op === 'find' || op === 'find_in_page') ? findResult(parsed.result) : null;
    const tabs = trustedCounts && op === 'list_tabs' ? tabList(parsed.result) : null;
    const consoleInfo = trustedCounts && op === 'get_console' ? consoleSummary(parsed.result) : null;
    const networkInfo = trustedCounts && op === 'get_network' ? networkSummary(parsed.result) : null;
    // Распознанная сводка уже показывает итог: сырой текст с заголовками и телами не дублируем.
    const specialized = Boolean(find || tabs || consoleInfo || networkInfo);
    let result = '';
    if (!complete) {
      result = '';
    } else if (maskedType) {
      const recognizedInput = call.state === 'done' && !error && /^Typed into\s+/i.test(firstActionLine(parsed.result));
      if (recognizedInput) result = `Ввод в поле${fieldLabel ? ` ${fieldLabel}` : ''}: ${MASK}`;
    } else if (specialized) {
      result = '';
    } else if (diagnostic) {
      result = safeFallbackText(parsed.result);
    } else {
      result = parsed.result;
    }
    return {
      op,
      server: agentFServer(call.name) ?? '',
      tab: parsed.tab ? { ...parsed.tab, title, url } : null,
      action: str(input.action),
      name,
      typed: benignTyped ? clip(rawTyped, 120) : '',
      keys: pressKeys(input),
      value,
      files,
      code: str(input.code),
      effects,
      changes,
      result,
      error: errorMessage,
      errorCode: maskedType ? safeTypeErrorCode(error) : error?.code ?? '',
      hasImage: (call.result?.media.length ?? 0) > 0,
      title,
      url,
      domain,
      find,
      tabs,
      consoleSummary: consoleInfo,
      networkSummary: networkInfo,
      waitCondition: wait.nom,
      waitTarget: wait.gen,
      waitOutcome: op === 'wait_for' ? (complete ? waitOutcomeOf(envelope.operationResult, error, incomplete) : 'unknown') : 'unknown',
      partial: incomplete
    };
  },
  summary(call, data, now) {
    const line = plainSummary(call, data, now);
    return labelled(data.server) ? `${data.server} · ${line}` : line;
  },
  word(call, data) {
    return browserWord(call, data);
  }
};

/** Второй и следующий браузеры Agent F различаются меткой сервера в строке. */
function labelled(server: string): boolean {
  return /^agent[-_]f[-_].+$/i.test(server);
}

function effectArrow(call: CardCall, data: BrowserData): string {
  return call.state === 'done' && data.effects.length > 0 ? ` → ${data.effects[0]}` : '';
}

function plainSummary(call: CardCall, data: BrowserData, now: number): string {
  if (data.partial) return 'Ответ браузера оборван';
  const opened = [data.title ? clip(data.title, 70) : '', data.domain].filter(Boolean).join(' · ');
  switch (data.op) {
    case 'open_tab':
    case 'open_window':
    case 'navigate': {
      if (data.op === 'navigate' && data.action) {
        const suffix = opened ? ` · ${opened}` : '';
        if (/back/i.test(data.action)) return `${call.state === 'running' ? 'Возвращается назад' : 'Назад'}${suffix}`;
        if (/forward/i.test(data.action)) return `${call.state === 'running' ? 'Идёт вперёд' : 'Вперёд'}${suffix}`;
        if (/reload/i.test(data.action)) return `${verb(call, 'Обновляет страницу', 'Обновила страницу', 'Обновление страницы')}${suffix}`;
      }
      if (data.op === 'open_window') return verb(call, 'Открывает окно', 'Открыла окно', 'Открытие окна');
      const word = verb(call, 'Открывает', 'Открыла', 'Открытие');
      return opened ? `${word}: ${opened}` : `${word} вкладку`;
    }
    case 'click':
      return `${verb(call, 'Нажимает', 'Нажала', 'Нажатие')}${data.name ? ` «${clip(data.name, 60)}»` : ' элемент'}${effectArrow(call, data)}`;
    case 'hover':
      return `${verb(call, 'Наводит', 'Навела', 'Наведение')}${data.name ? ` на «${clip(data.name, 60)}»` : ' курсор'}`;
    case 'scroll':
      return verb(call, 'Прокручивает страницу', 'Прокрутила страницу', 'Прокрутка страницы');
    case 'type': {
      // Набранный текст называет только готовый безопасный ввод: у сорванного, оборванного и скрытого он в строку не идёт.
      const typed = call.state === 'done' && data.typed ? `: ${data.typed}` : '';
      return data.name ? `${verb(call, 'Вводит', 'Ввела', 'Ввод')} в «${clip(data.name, 60)}»${typed}` : `${verb(call, 'Вводит', 'Ввела', 'Ввод')} текст${typed}`;
    }
    case 'press_key':
      return `Клавиши${data.keys ? ` ${clip(data.keys, 40)}` : ''}`;
    case 'select_option':
      return `${verb(call, 'Выбирает', 'Выбрала', 'Выбор')}${data.value ? ` «${clip(data.value, 40)}»` : ' вариант'}`;
    case 'upload_file':
      if (data.files.length > 1) return `${verb(call, 'Загружает файлы', 'Загрузила файлы', 'Загрузка файлов')}: ${data.files.map((name) => clip(name, 30)).join(', ')}`;
      return `${verb(call, 'Загружает файл', 'Загрузила файл', 'Загрузка файла')}${data.files[0] ? ` «${clip(data.files[0], 40)}»` : ''}`;
    case 'drag':
      return `${verb(call, 'Перетаскивает', 'Перетащила', 'Перетаскивание')}${data.name ? ` «${clip(data.name, 60)}»` : ' элемент'}`;
    case 'close_tab':
      return verb(call, 'Закрывает вкладку', 'Закрыла вкладку', 'Закрытие вкладки');
    case 'close_window':
      return verb(call, 'Закрывает окно', 'Закрыла окно', 'Закрытие окна');
    case 'add_bookmark':
      return `${verb(call, 'Добавляет закладку', 'Добавила закладку', 'Закладка')}${data.value ? ` «${clip(data.value, 40)}»` : ''}`;
    case 'set_prefs':
      return verb(call, 'Меняет настройки браузера', 'Изменила настройки браузера', 'Настройки браузера');
    case 'focus_tab':
      return `${verb(call, 'Переключается', 'Переключилась', 'Переключение')} на вкладку${data.value ? ` «${clip(data.value, 40)}»` : ''}`;
    case 'restore_closed':
      return verb(call, 'Восстанавливает вкладку', 'Восстановила закрытую вкладку', 'Восстановление вкладки');
    case 'unload_tab':
      return verb(call, 'Выгружает вкладку', 'Выгрузила вкладку из памяти', 'Выгрузка вкладки');
    case 'eval_page':
      return verb(call, 'Выполняет скрипт на странице', 'Выполнила скрипт на странице', 'Скрипт на странице');
    case 'eval_browser':
      return verb(call, 'Выполняет скрипт в браузере', 'Выполнила скрипт в браузере', 'Скрипт в браузере');
    case 'screenshot':
      return 'Снимок вкладки';
    case 'wait_for':
      return waitLine(call, data, now);
    default:
      return readLine(data);
  }
}

/** Чтения браузера: та же строка, но шум хода и своё семейство свёртки. */
export const browserRead: CardLogic<BrowserData> = { ...browser, noise: true, fold: BROWSER_FOLD };

/** Сколько страниц, поисков и прочих действий в свёрнутой строке браузера. */
export function browserCounts(blocks: { toolName: string | null }[]): { pages: number; searches: number; actions: number } {
  let pages = 0;
  let searches = 0;
  let actions = 0;
  for (const block of blocks) {
    const id = toolId(block.toolName);
    const op = id.startsWith('browser.') ? id.slice('browser.'.length) : '';
    if (SEARCH_OPS.has(op)) searches += 1;
    else if ((BROWSER_READS as readonly string[]).includes(op)) pages += 1;
    else actions += 1;
  }
  return { pages, searches, actions };
}

/** Счёт свёртки: «3 страницы, 2 поиска». */
export function browserTally(counts: { pages: number; searches: number; actions: number }): string {
  const parts: string[] = [];
  if (counts.pages > 0) parts.push(`${counts.pages} ${fmt.plural(counts.pages, ['страница', 'страницы', 'страниц'])}`);
  if (counts.searches > 0) parts.push(`${counts.searches} ${fmt.plural(counts.searches, ['поиск', 'поиска', 'поисков'])}`);
  if (counts.actions > 0) parts.push(`${counts.actions} ${fmt.plural(counts.actions, ['действие', 'действия', 'действий'])}`);
  return parts.join(', ');
}

/** Строка свёртки: короткое имя семейства; идёт ли вызов, показывает крутилка рядом. */
export function browserHead(): string {
  return 'Браузер';
}

/** Строка свёрнутой группы: «Браузер: 3 страницы, 2 поиска». */
export function browserLine(counts: { pages: number; searches: number; actions: number }): string {
  return `${browserHead()}: ${browserTally(counts)}`;
}
