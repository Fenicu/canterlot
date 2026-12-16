// Сводка результата исполнения для команд оболочки и задач Canterlot: один ограниченный
// разбор реального вывода и одна компактная подача фактов. Разбор только читает текст,
// не исполняет команды и не угадывает завершение по оборванному хвосту.
import { fmt } from '#lib/format/ru.js';
import { stripAnsi } from '#lib/render/ansi.js';
import { splitCommand } from './shell';

export type SummaryKind = 'tests' | 'diagnostics' | 'changes' | 'install' | 'docker' | 'stages';
export type SummaryVerdict = 'success' | 'failure' | 'neutral';
export type SummaryTone = 'success' | 'danger' | 'muted';
export type SummaryPartKey = 'passed' | 'failed' | 'skipped' | 'ignored' | 'errors' | 'insertions' | 'deletions';

type FormatKey = 'cargo' | 'pytest' | 'vitest' | 'diagnostics' | 'changes' | 'install' | 'docker';

export interface SummaryCount {
  key: string;
  label: string;
  value: number;
}

export interface SummarySegment {
  key: SummaryPartKey;
  label: string;
  value: number;
}

export interface SummaryStage {
  name: string;
  state: 'pending' | 'done' | 'failed';
  durationMs: number | null;
}

export interface ExecutionSummary {
  kind: SummaryKind;
  title: string;
  counts: SummaryCount[];
  segments: SummarySegment[];
  failures: string[];
  cause: string;
  timingMs: number | null;
  stages: SummaryStage[];
  incomplete: boolean;
  verdict: SummaryVerdict;
  tone: SummaryTone;
}

export interface ParseSummaryOptions {
  /** Команда терминала: по ней отбираются только форматы её настоящих инструментов. Без неё — журнал задачи. */
  command?: string;
  /** Внешний признак провала: ненулевой код, ошибка вызова или состояние задачи. */
  failed?: boolean;
  /** Внешний признак успеха: нулевой код или успешное состояние задачи. */
  succeeded?: boolean;
  /** Вывод — только хвост или фрагмент, а не полный результат. */
  incomplete?: boolean;
}

/** Минимальные признаки нативного блока, которые говорят, что его текст мог быть неполным. */
export interface NativeBlockEvidence {
  state?: string;
  partial?: boolean;
  truncated?: boolean;
  sawGap?: boolean;
  revisionGap?: boolean;
  provisional?: boolean;
  incompleteReason?: string | null;
  pending?: readonly unknown[];
}

export interface NativeCallEvidence {
  block?: NativeBlockEvidence | null;
  result?: NativeBlockEvidence | null;
  partial?: boolean;
  interrupted?: boolean;
}

function blockEvidenceIncomplete(block: NativeBlockEvidence | null | undefined): boolean {
  if (!block) return true;
  return (
    block.state !== 'final' ||
    block.partial === true ||
    block.truncated === true ||
    block.sawGap === true ||
    block.revisionGap === true ||
    block.provisional === true ||
    (block.pending?.length ?? 0) > 0 ||
    (block.incompleteReason !== null && block.incompleteReason !== undefined)
  );
}

/** Общая проверка обеих сторон вызова: неполный нативный ответ нельзя считать финальным успехом. */
export function nativeEvidenceIncomplete(evidence: NativeCallEvidence): boolean {
  return (
    evidence.partial === true ||
    evidence.interrupted === true ||
    blockEvidenceIncomplete(evidence.block) ||
    blockEvidenceIncomplete(evidence.result)
  );
}

interface RawSummary {
  kind: SummaryKind;
  format: FormatKey | 'stages';
  startLine: number;
  counts: SummaryCount[];
  segments: SummarySegment[];
  failures: string[];
  cause: string;
  timingMs: number | null;
  stages: SummaryStage[];
  internalFailure: boolean;
  /** Неоднозначный или оборванный формат: показывать как фрагмент, не красить в успех. */
  uncertain?: boolean;
  /** Внутренняя подпись для дедупликации без выхода исходных имён в сводку. */
  dedupeDetail?: string;
}

interface Words {
  raw: string;
  value: string;
}

const MAX_SCAN = 262_144;
const MAX_LINES = 4000;
const MAX_SUMMARIES = 6;
const MAX_FAILURES = 6;
const MAX_STAGES = 12;
const MAX_NAME = 80;
const MAX_CAUSE = 160;

const TITLES: Record<SummaryKind, string> = {
  tests: 'Тесты',
  diagnostics: 'Сборка',
  changes: 'Изменения',
  install: 'Установка',
  docker: 'Docker',
  stages: 'Этапы'
};

const PART_LABELS: Record<SummaryPartKey, string> = {
  passed: 'Пройдено',
  failed: 'Провалено',
  skipped: 'Пропущено',
  ignored: 'Игнорировано',
  errors: 'Ошибки',
  insertions: 'Добавлено',
  deletions: 'Удалено'
};

const PART_ORDER: SummaryPartKey[] = ['passed', 'failed', 'skipped', 'ignored', 'errors', 'insertions', 'deletions'];

const SHELLS = new Set(['sh', 'bash', 'zsh', 'dash', 'ash', 'ksh']);
const PREFIXES = new Set(['sudo', 'env', 'nohup', 'time', 'exec', 'command', 'nice', 'stdbuf', 'setsid']);
const PRINTERS = new Set([
  'echo',
  'printf',
  'cat',
  'tac',
  'sed',
  'awk',
  'grep',
  'egrep',
  'fgrep',
  'rg',
  'ag',
  'head',
  'tail',
  'less',
  'more',
  'tee',
  'strings',
  'xxd',
  'od',
  'base64',
  'sort',
  'uniq',
  'wc',
  'tr',
  'cut',
  'jq',
  'yq'
]);
const SSH_VALUE = new Set(['-b', '-c', '-D', '-E', '-e', '-F', '-I', '-i', '-J', '-L', '-l', '-m', '-O', '-o', '-p', '-Q', '-R', '-S', '-W', '-w']);

function base(value: string): string {
  return value.slice(value.lastIndexOf('/') + 1);
}

function addUnique(list: string[], value: string, max: number): void {
  if (!value || list.includes(value) || list.length >= max) return;
  list.push(value);
}

const SENSITIVE_KEY_SEGMENTS = new Set([
  'token',
  'tokens',
  'secret',
  'secrets',
  'password',
  'passwords',
  'passwd',
  'pass',
  'authorization',
  'cookie',
  'cookies',
  'session',
  'sessions',
  'sessionid',
  'credential',
  'credentials',
  'auth',
  'bearer',
  'key',
  'apikey',
  'privatekey',
  'accesskey',
  'secretkey',
  'clientsecret'
]);

/** Ключ похож на секрет: учитываются кавычки, env-префиксы и camelCase-составные имена. */
function sensitiveKey(raw: string): boolean {
  const spaced = raw.replace(/^--?/, '').replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase();
  const parts = spaced.split(/[^a-z0-9]+/).filter(Boolean);
  if (parts.some((part) => SENSITIVE_KEY_SEGMENTS.has(part))) return true;
  return /(?:^|_)(?:api|private|access|secret|client|ssh|signing|encryption)_?key(?:$|_)/.test(spaced);
}

function isKeyChar(char: string | undefined): boolean {
  if (!char) return false;
  const code = char.charCodeAt(0);
  return (
    (code >= 48 && code <= 57) ||
    (code >= 65 && code <= 90) ||
    (code >= 97 && code <= 122) ||
    char === '_' ||
    char === '.' ||
    char === '-'
  );
}

function isKeyStart(char: string | undefined): boolean {
  if (!char) return false;
  const code = char.charCodeAt(0);
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || char === '_';
}

function skipSpaces(text: string, from: number): number {
  let at = from;
  while (at < text.length && /\s/.test(text[at]!)) at += 1;
  return at;
}

/**
 * Конец значения секретного ключа/флага. Кавычки и составные значения читаются целиком;
 * неоднозначный некавычечный остаток скрывается до сильного разделителя, чтобы не показать
 * часть значения. Возвращает индекс за скрытым фрагментом.
 */
function consumeSensitiveValue(text: string, start: number): number {
  let at = start;
  if (at >= text.length) return at;
  const first = text[at]!;
  if (first === '"' || first === "'") {
    const quote = first;
    at += 1;
    while (at < text.length) {
      const char = text[at]!;
      if (char === '\\' && at + 1 < text.length) {
        at += 2;
        continue;
      }
      if (char === quote) return at + 1;
      at += 1;
    }
    return text.length;
  }
  if (first === '{' || first === '[') {
    const open = first;
    const close = first === '{' ? '}' : ']';
    let depth = 0;
    let quote = '';
    let escaped = false;
    while (at < text.length) {
      const char = text[at]!;
      if (quote) {
        if (escaped) escaped = false;
        else if (char === '\\') escaped = true;
        else if (char === quote) quote = '';
        at += 1;
        continue;
      }
      if (char === '"' || char === "'") {
        quote = char;
      } else if (char === open) {
        depth += 1;
      } else if (char === close) {
        depth -= 1;
        if (depth === 0) return at + 1;
      }
      at += 1;
    }
    return text.length;
  }
  while (at < text.length && !',;)}]'.includes(text[at]!)) at += 1;
  return at;
}

/**
 * Сканирует ключи и присваивания независимо от их значений: несекретный ключ не съедает
 * вложенное присваивание, а секретный заменяет значение до обрезки.
 */
function maskSensitiveText(text: string): string {
  const parts: string[] = [];
  let copyFrom = 0;
  let at = 0;
  while (at < text.length) {
    const char = text[at]!;
    let hit: { start: number; end: number; replacement: string } | null = null;

    if (char === '-' && (at === 0 || !isKeyChar(text[at - 1]))) {
      let endName = at + 1;
      if (text[endName] === '-') endName += 1;
      const nameStart = endName;
      while (endName < text.length && /[A-Za-z0-9_-]/.test(text[endName]!)) endName += 1;
      if (endName > nameStart) {
        const flag = text.slice(at, endName);
        let valueStart = -1;
        let prefixEnd = endName;
        if (text[endName] === '=') {
          prefixEnd = endName + 1;
          valueStart = endName + 1;
        } else if (endName < text.length && /\s/.test(text[endName]!)) {
          const next = skipSpaces(text, endName);
          if (next > endName && next < text.length) {
            prefixEnd = next;
            valueStart = next;
          }
        }
        if (valueStart >= 0 && sensitiveKey(flag)) {
          const end = consumeSensitiveValue(text, valueStart);
          hit = { start: at, end, replacement: `${text.slice(at, prefixEnd)}***` };
        }
      }
    }

    if (!hit && (char === '"' || char === "'")) {
      let endKey = at + 1;
      const keyStart = endKey;
      while (endKey < text.length && isKeyChar(text[endKey])) endKey += 1;
      if (endKey > keyStart && text[endKey] === char) {
        const key = text.slice(keyStart, endKey);
        const sep = skipSpaces(text, endKey + 1);
        if (text[sep] === ':' || text[sep] === '=') {
          const valueStart = skipSpaces(text, sep + 1);
          if (sensitiveKey(key)) {
            const end = consumeSensitiveValue(text, valueStart);
            hit = { start: at, end, replacement: `${text.slice(at, valueStart)}***` };
          }
        }
      }
    }

    if (!hit && isKeyStart(char) && (at === 0 || !isKeyChar(text[at - 1]))) {
      let endKey = at + 1;
      while (endKey < text.length && isKeyChar(text[endKey])) endKey += 1;
      const key = text.slice(at, endKey);
      const sep = skipSpaces(text, endKey);
      if (text[sep] === ':' || text[sep] === '=') {
        const valueStart = skipSpaces(text, sep + 1);
        if (sensitiveKey(key)) {
          const end = consumeSensitiveValue(text, valueStart);
          hit = { start: at, end, replacement: `${text.slice(at, valueStart)}***` };
        }
      } else if (sep > endKey && (text[sep] === '"' || text[sep] === "'") && sensitiveKey(key)) {
        const end = consumeSensitiveValue(text, sep);
        hit = { start: at, end, replacement: `${text.slice(at, sep)}***` };
      }
    }

    if (hit) {
      parts.push(text.slice(copyFrom, hit.start), hit.replacement);
      copyFrom = hit.end;
      at = hit.end;
    } else {
      at += 1;
    }
  }
  parts.push(text.slice(copyFrom));
  return parts.join('');
}

/** Линейная очистка текста сводки: пути, ссылки и значения секретов вычищаются до обрезки. */
function safeText(raw: string, max: number): string {
  let text = raw.replace(/\s+/g, ' ').trim();
  text = text.replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, '');
  text = text.replace(/\b([a-z][a-z0-9+.-]*):\/\/[^\s)>\]]+/gi, (_url, scheme: string) =>
    scheme.toLowerCase() === 'file' ? '[путь]' : '[ссылка]'
  );
  text = text.replace(/(['"])(?:\/|~\/|[A-Za-z]:\\)[^'"\n]*\1/g, '[путь]');
  text = text.replace(/\b[A-Za-z]:\\[^\s,;)]*/g, '[путь]');
  text = text.replace(/(^|[\s("'`:=])((?:\/(?!\/)[^\s,;"'`()]+|~\/[^\s,;"'`()]*))/g, '$1[путь]');
  text = text.replace(/\b(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+/gi, '***');
  text = maskSensitiveText(text);
  text = text.replace(/\bsha(?:1|256|512):[0-9a-f]{6,}\b/gi, '***');
  text = text.replace(/\b[0-9a-f]{32,}\b/gi, '***');
  if (text.length > max) text = `${text.slice(0, max - 1).trimEnd()}…`;
  return text;
}

function shortFailureName(raw: string, max = MAX_NAME): string {
  let text = raw.replace(/\s+/g, ' ').trim();
  text = text.replace(/^(?:FAILED|ERROR)\s+/i, '');
  const dash = text.indexOf(' - ');
  if (dash > 0) text = text.slice(0, dash);
  if (text.includes(' > ')) {
    const parts = text.split(' > ');
    text = parts[parts.length - 1]!.trim();
  } else if (text.includes('::')) {
    const at = text.indexOf('::');
    const path = text.slice(0, at).trim();
    const rest = text.slice(at + 2).trim();
    const file = path.slice(path.lastIndexOf('/') + 1);
    text = file ? `${file}::${rest}` : rest;
  }
  text = text.replace(/^\.\//, '');
  return safeText(text, max);
}

function count(key: string, label: string, value: number): SummaryCount {
  return { key, label, value };
}

function segmentsFor(values: Partial<Record<SummaryPartKey, number>>, total: number | null): SummarySegment[] {
  const parts = PART_ORDER.filter((key) => (values[key] ?? 0) > 0).map((key) => ({
    key,
    label: PART_LABELS[key],
    value: values[key] ?? 0
  }));
  const sum = parts.reduce((acc, part) => acc + part.value, 0);
  // Доли имеют смысл только при нескольких категориях и честном знаменателе.
  if (parts.length < 2 || sum <= 0 || (total !== null && total !== sum)) return [];
  return parts;
}

function normalize(raw: string): { text: string; clipped: boolean } {
  let text = stripAnsi(raw).replace(/\r\n?/g, '\n');
  let clipped = false;
  if (text.length > MAX_SCAN) {
    clipped = true;
    const start = text.length - MAX_SCAN;
    const cut = text.indexOf('\n', start);
    text = cut >= 0 && cut + 1 < text.length ? text.slice(cut + 1) : text.slice(start);
  }
  // Итог харнесса Claude Code идёт отдельной строкой перед настоящим выводом команды.
  return { text: text.replace(/^\s*Exit code -?\d+\s*\n/, ''), clipped };
}

/* ------------------------------------------------------------------ команда */

function splitWords(text: string): Words[] {
  const words: Words[] = [];
  let i = 0;
  while (i < text.length && words.length < 256) {
    while (i < text.length && /\s/.test(text[i]!)) i += 1;
    if (i >= text.length) break;
    const start = i;
    let value = '';
    while (i < text.length && !/\s/.test(text[i]!)) {
      const ch = text[i]!;
      if (ch === "'") {
        i += 1;
        while (i < text.length && text[i] !== "'") {
          value += text[i]!;
          i += 1;
        }
        i += 1;
      } else if (ch === '"') {
        i += 1;
        while (i < text.length && text[i] !== '"') {
          if (text[i] === '\\' && i + 1 < text.length) {
            value += text[i + 1]!;
            i += 2;
          } else {
            value += text[i]!;
            i += 1;
          }
        }
        i += 1;
      } else if (ch === '\\' && i + 1 < text.length) {
        value += text[i + 1]!;
        i += 2;
      } else {
        value += ch;
        i += 1;
      }
    }
    words.push({ raw: text.slice(start, i), value });
  }
  return words;
}

function addFormatsForWords(words: Words[], depth: number, formats: Set<FormatKey>): void {
  if (depth > 4 || words.length === 0) return;
  let at = 0;
  while (at < words.length) {
    const word = words[at]!;
    const name = base(word.value);
    if (/^[A-Za-z_]\w*=/.test(word.value)) {
      at += 1;
      continue;
    }
    if (name === 'timeout') {
      at += 1;
      while (at < words.length && words[at]!.value.startsWith('-')) at += 1;
      at += 1;
      continue;
    }
    if (PREFIXES.has(name)) {
      at += 1;
      while (at < words.length && words[at]!.value.startsWith('-')) at += 1;
      continue;
    }
    break;
  }
  if (at >= words.length) return;
  const headWord = words[at]!;
  const head = base(headWord.value);
  if (PRINTERS.has(head)) return;
  const rest = words.slice(at + 1);

  if (SHELLS.has(head)) {
    for (let i = 0; i < rest.length - 1; i += 1) {
      if (/^-[A-Za-z]*c[A-Za-z]*$/.test(rest[i]!.raw)) {
        scanCommandText(rest[i + 1]!.value, depth + 1, formats);
        return;
      }
    }
    return;
  }

  if (head === 'ssh') {
    let i = 0;
    while (i < rest.length && rest[i]!.value.startsWith('-')) {
      i += SSH_VALUE.has(rest[i]!.value) ? 2 : 1;
    }
    if (i >= rest.length - 1) return;
    const remote = rest.slice(i + 1).map((word) => word.value).join(' ');
    scanCommandText(remote, depth + 1, formats);
    return;
  }

  if (head === 'uv' || head === 'poetry' || head === 'pipenv') {
    const runAt = rest.findIndex((word) => word.value === 'run');
    if (runAt >= 0) addFormatsForWords(rest.slice(runAt + 1), depth + 1, formats);
    return;
  }

  if (head === 'npx' || head === 'bunx') {
    const next = base(rest[0]?.value ?? '');
    if (next === 'vitest') formats.add('vitest');
    else if (next === 'tsc' || next === 'svelte-check') formats.add('diagnostics');
    return;
  }

  if (head === 'npm' || head === 'pnpm' || head === 'yarn' || head === 'bun') {
    const sub = rest[0]?.value ?? '';
    if (['install', 'i', 'ci', 'add'].includes(sub)) {
      formats.add('install');
      return;
    }
    if (sub === 'test' || sub === 'vitest') {
      formats.add('vitest');
      return;
    }
    if (sub === 'run' || sub === 'exec' || sub === 'x') {
      const next = rest[1]?.value ?? '';
      if (next === 'vitest' || next.startsWith('test')) formats.add('vitest');
      else if (next === 'build' || next === 'check' || next === 'typecheck' || next === 'tsc') formats.add('diagnostics');
      else if (next.startsWith('install') || next === 'ci') formats.add('install');
      return;
    }
    if (head === 'yarn' && sub === 'build') formats.add('diagnostics');
    return;
  }

  if (head === 'python' || /^python[\d.]+$/.test(head)) {
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i]!.value === '-c') return;
      if (rest[i]!.value === '-m' && i + 1 < rest.length) {
        const moduleName = rest[i + 1]!.value;
        if (moduleName === 'pytest') formats.add('pytest');
        else if (moduleName === 'pip' && rest.slice(i + 2).some((word) => word.value === 'install')) formats.add('install');
        return;
      }
    }
    return;
  }

  if (head === 'pytest' || head === 'py.test') {
    formats.add('pytest');
    return;
  }

  if (head === 'cargo') {
    const sub = rest.find((word) => !word.value.startsWith('-') && !word.value.startsWith('+'))?.value ?? '';
    if (sub === 'nextest' || sub === 'test') formats.add('cargo');
    else if (sub === 'build' || sub === 'check' || sub === 'clippy' || sub === 'rustc') formats.add('diagnostics');
    return;
  }

  if (head === 'git') {
    let i = 0;
    while (i < rest.length) {
      const value = rest[i]!.value;
      if (value === '-C' || value === '-c' || value === '--git-dir' || value === '--work-tree') {
        i += 2;
        continue;
      }
      if (value.startsWith('-')) {
        i += 1;
        continue;
      }
      break;
    }
    const sub = rest[i]?.value ?? '';
    if (['diff', 'status', 'commit', 'show'].includes(sub)) formats.add('changes');
    return;
  }

  if (head === 'pip' || /^pip[\d.]+$/.test(head)) {
    const sub = rest.find((word) => !word.value.startsWith('-'))?.value ?? '';
    if (sub === 'install') formats.add('install');
    return;
  }

  if (head === 'docker' || head === 'podman' || head === 'docker-compose') {
    if (head === 'docker-compose') formats.add('docker');
    else {
      const sub = rest.find((word) => !word.value.startsWith('-'))?.value ?? '';
      if (sub === 'build' || sub === 'compose') formats.add('docker');
    }
    // Внутренняя команда контейнера в sh -c: её инструмент даёт свой формат.
    for (let i = 0; i < rest.length - 1; i += 1) {
      if (SHELLS.has(base(rest[i]!.value)) && /^-[A-Za-z]*c[A-Za-z]*$/.test(rest[i + 1]!.raw) && i + 2 < rest.length) {
        scanCommandText(rest[i + 2]!.value, depth + 1, formats);
      }
    }
    return;
  }

  if (head === 'vitest') {
    formats.add('vitest');
    return;
  }

  if (head === 'tsc' || head === 'svelte-check' || head === 'make' || head === 'gcc' || head === 'g++' || head === 'clang' || head === 'clang++' || head === 'rustc' || head === 'gradle' || head === 'mvn') {
    formats.add('diagnostics');
    return;
  }

  if (head === 'cmake' && (rest.length === 0 || rest.some((word) => word.value === '--build'))) {
    formats.add('diagnostics');
    return;
  }

  if (head === 'go' && ['build', 'test', 'vet'].includes(rest[0]?.value ?? '')) {
    if (rest[0]?.value === 'test') formats.add('cargo');
    else formats.add('diagnostics');
  }
}

function scanCommandText(text: string, depth: number, formats: Set<FormatKey>): void {
  if (depth > 4) return;
  const pieces = splitCommand(text);
  if (!pieces) return;
  for (const piece of pieces) {
    const words = splitWords(piece.text.trim());
    if (words.length > 0) addFormatsForWords(words, depth, formats);
  }
}

function formatsFor(command: string): Set<FormatKey> {
  const formats = new Set<FormatKey>();
  if (command.length <= 16_384) scanCommandText(command, 0, formats);
  return formats;
}

/* ------------------------------------------------------------------ разбор форматов */

function parseCargo(lines: string[]): RawSummary[] {
  const out: RawSummary[] = [];
  const resultRe = /^test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored(?:;\s+(\d+)\s+measured)?(?:;\s+(\d+)\s+filtered out)?(?:;\s+finished in ([\d.]+)s)?/;
  const found: { index: number; passed: number; failed: number; ignored: number; timingMs: number | null; marker: string }[] = [];
  let marker = '';
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const running = /^\s*Running\s+(.+?)\s*$/.exec(line);
    if (running) marker = `Running ${running[1]!.trim()}`;
    const doctest = /^\s*Doc-tests\s+(.+?)\s*$/.exec(line);
    if (doctest) marker = `Doc-tests ${doctest[1]!.trim()}`;
    const match = resultRe.exec(line);
    if (!match) continue;
    const seconds = match[6] !== undefined ? Number.parseFloat(match[6]) : Number.NaN;
    found.push({
      index: i,
      passed: Number.parseInt(match[1]!, 10),
      failed: Number.parseInt(match[2]!, 10),
      ignored: Number.parseInt(match[3]!, 10),
      timingMs: Number.isFinite(seconds) ? Math.round(seconds * 1000) : null,
      marker
    });
  }
  let previous = -1;
  for (const item of found) {
    const failures: string[] = [];
    let cause = '';
    for (let i = previous + 1; i <= item.index; i += 1) {
      const line = lines[i]!;
      const failedTest = /^test\s+(.+?)\s+\.\.\.\s+FAILED\s*$/.exec(line);
      if (failedTest) addUnique(failures, shortFailureName(failedTest[1]!), MAX_FAILURES);
      const stdoutHeader = /^----\s+(.+?)\s+stdout\s+----\s*$/.exec(line);
      if (stdoutHeader) addUnique(failures, shortFailureName(stdoutHeader[1]!), MAX_FAILURES);
      if (/panicked at\b/.test(line) && !cause) {
        for (let k = i + 1; k < item.index; k += 1) {
          const next = lines[k]!.trim();
          if (next && !next.startsWith('----') && !/^(?:left|right)\s*:/.test(next)) {
            cause = safeText(next, MAX_CAUSE);
            break;
          }
        }
      }
    }
    const total = item.passed + item.failed + item.ignored;
    const counts: SummaryCount[] = [];
    if (total > 0) counts.push(count('tests', 'Тесты', total));
    if (item.passed > 0) counts.push(count('passed', 'Пройдено', item.passed));
    if (item.failed > 0) counts.push(count('failed', 'Провалено', item.failed));
    if (item.ignored > 0) counts.push(count('ignored', 'Игнорировано', item.ignored));
    out.push({
      kind: 'tests',
      format: 'cargo',
      startLine: item.index,
      counts,
      segments: segmentsFor({ passed: item.passed, failed: item.failed, ignored: item.ignored }, total),
      failures,
      cause,
      timingMs: item.timingMs,
      stages: [],
      internalFailure: item.failed > 0 || failures.length > 0,
      dedupeDetail: item.marker || undefined
    });
    previous = item.index;
  }
  return out;
}

function pytestSummary(line: string): { counts: Partial<Record<SummaryPartKey, number>>; timingMs: number } | null {
  const stripped = line.trim().replace(/^=+\s*/, '').replace(/\s*=+$/, '');
  const match = /^((?:\d+\s+(?:passed|failed|skipped|errors?|xfailed|xpassed|deselected|warnings?)(?:,\s*)?)+)\s+in\s+([\d.]+)s$/.exec(stripped);
  if (!match) return null;
  const counts: Partial<Record<SummaryPartKey, number>> = {};
  let any = false;
  for (const token of match[1]!.matchAll(/(\d+)\s+(passed|failed|skipped|errors?|xfailed|xpassed|deselected|warnings?)/g)) {
    const value = Number.parseInt(token[1]!, 10);
    const word = token[2]!;
    let key: SummaryPartKey | null = null;
    if (word === 'passed' || word === 'xpassed') key = 'passed';
    else if (word === 'failed') key = 'failed';
    else if (word === 'skipped' || word === 'xfailed') key = 'skipped';
    else if (word === 'error' || word === 'errors') key = 'errors';
    if (key) {
      counts[key] = (counts[key] ?? 0) + value;
      any = true;
    }
  }
  if (!any) return null;
  const seconds = Number.parseFloat(match[2]!);
  return { counts, timingMs: Number.isFinite(seconds) ? Math.round(seconds * 1000) : 0 };
}

function parsePytest(lines: string[]): RawSummary[] {
  const out: RawSummary[] = [];
  const found: { index: number; counts: Partial<Record<SummaryPartKey, number>>; timingMs: number }[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const parsed = pytestSummary(lines[i]!);
    if (parsed) found.push({ index: i, ...parsed });
  }
  let previous = -1;
  for (const item of found) {
    const failures: string[] = [];
    let cause = '';
    for (let i = previous + 1; i <= item.index; i += 1) {
      const line = lines[i]!;
      const failed = /^(FAILED|ERROR)\s+(.+)$/.exec(line.trim());
      if (!failed) continue;
      const body = failed[2]!;
      const dash = body.indexOf(' - ');
      const name = shortFailureName(dash >= 0 ? body.slice(0, dash) : body);
      addUnique(failures, name, MAX_FAILURES);
      if (dash >= 0 && !cause) cause = safeText(body.slice(dash + 3), MAX_CAUSE);
    }
    const values = item.counts;
    const total = Object.values(values).reduce((acc, value) => acc + (value ?? 0), 0);
    const counts: SummaryCount[] = [];
    if (total > 0) counts.push(count('tests', 'Тесты', total));
    if ((values.passed ?? 0) > 0) counts.push(count('passed', 'Пройдено', values.passed!));
    if ((values.failed ?? 0) > 0) counts.push(count('failed', 'Провалено', values.failed!));
    if ((values.skipped ?? 0) > 0) counts.push(count('skipped', 'Пропущено', values.skipped!));
    if ((values.errors ?? 0) > 0) counts.push(count('errors', 'Ошибки', values.errors!));
    out.push({
      kind: 'tests',
      format: 'pytest',
      startLine: item.index,
      counts,
      segments: segmentsFor(values, total),
      failures,
      cause,
      timingMs: item.timingMs,
      stages: [],
      internalFailure: (values.failed ?? 0) > 0 || (values.errors ?? 0) > 0 || failures.length > 0
    });
    previous = item.index;
  }
  return out;
}

interface Breakdown {
  values: Partial<Record<'passed' | 'failed' | 'skipped', number>>;
  total: number | null;
  valid: boolean;
}

function parseBreakdown(text: string): Breakdown | null {
  const totalMatch = /\((\d+)\)\s*$/.exec(text);
  const declared = totalMatch ? Number.parseInt(totalMatch[1]!, 10) : null;
  const body = totalMatch ? text.slice(0, totalMatch.index) : text;
  const values: Partial<Record<'passed' | 'failed' | 'skipped', number>> = {};
  let parsed = false;
  for (const segment of body.split('|')) {
    const match = /^\s*(\d+)\s+(passed|failed|skipped|todo)\s*$/.exec(segment);
    if (!match) continue;
    const word = match[2]!;
    const key = word === 'todo' ? 'skipped' : (word as 'passed' | 'failed' | 'skipped');
    values[key] = (values[key] ?? 0) + Number.parseInt(match[1]!, 10);
    parsed = true;
  }
  if (!parsed) return null;
  const sum = Object.values(values).reduce((acc, value) => acc + (value ?? 0), 0);
  return { values, total: declared ?? sum, valid: declared === null || declared === sum };
}

function vitestDuration(line: string): number | null {
  const match = /^\s*Duration\s+([\d.]+)\s*(ms|s)\s*$/.exec(line);
  if (!match) return null;
  const value = Number.parseFloat(match[1]!);
  if (!Number.isFinite(value)) return null;
  return Math.round(match[2] === 's' ? value * 1000 : value);
}

function parseVitest(lines: string[]): RawSummary[] {
  const out: RawSummary[] = [];
  const testsLineRe = /^\s*Tests\s+(.+)$/;
  const filesLineRe = /^\s*Test Files\s+(.+)$/;
  const usedFiles = new Set<number>();
  const usedDurations = new Set<number>();
  const found: { index: number; breakdown: Breakdown; timingMs: number | null }[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const match = testsLineRe.exec(lines[i]!);
    if (!match) continue;
    const breakdown = parseBreakdown(match[1]!);
    if (!breakdown) continue;
    let timingMs: number | null = null;
    for (let k = i + 1; k < Math.min(lines.length, i + 5); k += 1) {
      if (usedDurations.has(k)) continue;
      const parsed = vitestDuration(lines[k]!);
      if (parsed !== null) {
        timingMs = parsed;
        usedDurations.add(k);
        break;
      }
    }
    found.push({ index: i, breakdown, timingMs });
  }
  let previous = -1;
  for (const item of found) {
    let files: Breakdown | null = null;
    for (let k = item.index - 1; k >= Math.max(0, item.index - 4); k -= 1) {
      if (usedFiles.has(k) || !filesLineRe.test(lines[k]!)) continue;
      const parsed = parseBreakdown(filesLineRe.exec(lines[k]!)![1]!);
      if (parsed) {
        files = parsed;
        usedFiles.add(k);
        break;
      }
    }
    const failures: string[] = [];
    for (let i = previous + 1; i <= item.index; i += 1) {
      const match = /^\s*FAIL\s+(?!\[)(.+)$/.exec(lines[i]!);
      if (!match) continue;
      const name = shortFailureName(match[1]!);
      addUnique(failures, name, MAX_FAILURES);
    }
    const values = item.breakdown.values;
    const total = item.breakdown.total;
    const counts: SummaryCount[] = [];
    if (files && files.valid && (files.total ?? 0) > 0) counts.push(count('files', 'Файлы тестов', files.total!));
    if (item.breakdown.valid && (total ?? 0) > 0) counts.push(count('tests', 'Тесты', total!));
    if ((values.passed ?? 0) > 0) counts.push(count('passed', 'Пройдено', values.passed!));
    if ((values.failed ?? 0) > 0) counts.push(count('failed', 'Провалено', values.failed!));
    if ((values.skipped ?? 0) > 0) counts.push(count('skipped', 'Пропущено', values.skipped!));
    out.push({
      kind: 'tests',
      format: 'vitest',
      startLine: item.index,
      counts,
      segments: item.breakdown.valid ? segmentsFor(values, total) : [],
      failures,
      cause: '',
      timingMs: item.timingMs,
      stages: [],
      internalFailure: (values.failed ?? 0) > 0 || failures.length > 0,
      uncertain: !item.breakdown.valid || (files !== null && !files.valid)
    });
    previous = item.index;
  }
  return out;
}

function parseNextest(lines: string[]): RawSummary[] {
  const out: RawSummary[] = [];
  const summaryRe = /^\s*Summary\s+\[[ \t]*([\d.]+)s\]\s+(\d+)\s+tests?\s+run:\s*(.+)$/;
  const failuresFromRange = (from: number, to: number): string[] => {
    const failures: string[] = [];
    for (let i = from; i <= to; i += 1) {
      const match = /^\s*FAIL\s+\[[^\]]*\]\s+\(\d+\/\d+\)\s+(.+?)\s*$/.exec(lines[i]!);
      if (!match) continue;
      const tail = match[1]!.trim().split(/\s+/);
      const name = tail[tail.length - 1] ?? '';
      addUnique(failures, shortFailureName(name), MAX_FAILURES);
    }
    return failures;
  };
  const found: { index: number; total: number; values: Partial<Record<SummaryPartKey, number>>; timingMs: number | null; failures: string[]; cause: string }[] = [];
  let previous = -1;
  for (let i = 0; i < lines.length; i += 1) {
    const match = summaryRe.exec(lines[i]!);
    if (!match) continue;
    const values: Partial<Record<SummaryPartKey, number>> = {};
    for (const token of match[3]!.matchAll(/(\d+)\s+(passed|failed|skipped|ignored)/g)) {
      const key = token[2] as SummaryPartKey;
      values[key] = (values[key] ?? 0) + Number.parseInt(token[1]!, 10);
    }
    const failures = failuresFromRange(previous + 1, i);
    let cause = '';
    for (let k = previous + 1; k <= i && !cause; k += 1) {
      if (!/panicked at\b/.test(lines[k]!)) continue;
      for (let j = k + 1; j <= i; j += 1) {
        const next = lines[j]!.trim();
        if (next && !next.startsWith('----') && !/^(?:left|right)\s*:/.test(next)) {
          cause = safeText(next, MAX_CAUSE);
          break;
        }
      }
    }
    const seconds = Number.parseFloat(match[1]!);
    found.push({
      index: i,
      total: Number.parseInt(match[2]!, 10),
      values,
      timingMs: Number.isFinite(seconds) ? Math.round(seconds * 1000) : null,
      failures,
      cause
    });
    previous = i;
  }
  // Повторённый хвост может содержать тот же FAIL ещё раз; имена уже сведены без дублей.
  for (const item of found) {
    const counts: SummaryCount[] = [];
    const passed = item.values.passed ?? 0;
    const failed = item.values.failed ?? 0;
    const skipped = item.values.skipped ?? 0;
    const ignored = item.values.ignored ?? 0;
    // В nextest явный итог tests run считает выполненные тесты и не включает skipped/ignored.
    const executed = passed + failed;
    const validTotal = executed === item.total;
    if (validTotal && item.total > 0) counts.push(count('tests', 'Тесты', item.total));
    if (passed > 0) counts.push(count('passed', 'Пройдено', passed));
    if (failed > 0) counts.push(count('failed', 'Провалено', failed));
    if (skipped > 0) counts.push(count('skipped', 'Пропущено', skipped));
    if (ignored > 0) counts.push(count('ignored', 'Игнорировано', ignored));
    out.push({
      kind: 'tests',
      format: 'cargo',
      startLine: item.index,
      counts,
      segments: validTotal ? segmentsFor({ passed, failed }, item.total) : [],
      failures: item.failures,
      cause: item.cause,
      timingMs: item.timingMs,
      stages: [],
      internalFailure: failed > 0 || item.failures.length > 0,
      uncertain: !validTotal
    });
  }
  return out;
}

function parseDiagnostics(lines: string[]): RawSummary[] {
  let errors = 0;
  let warnings = 0;
  let startLine: number | null = null;
  let errorCause = '';
  let warningCause = '';
  const tsRe = /^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s*(.+)$/;
  const tsAltRe = /^(.+?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s*(.+)$/;
  const gccRe = /^(.+?):(\d+):(\d+):\s+(error|warning):\s+(.+)$/;
  const rustRe = /^(error|warning)(?:\[([A-Z]\d+)\])?:\s*(.+)$/;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const ts = tsRe.exec(line) ?? tsAltRe.exec(line);
    if (ts) {
      if (startLine === null) startLine = i;
      const severity = ts[4]!;
      if (severity === 'error') {
        errors += 1;
        errorCause = safeText(`${ts[5]!}: ${ts[6]!}`, MAX_CAUSE);
      } else {
        warnings += 1;
        warningCause = safeText(`${ts[5]!}: ${ts[6]!}`, MAX_CAUSE);
      }
      continue;
    }
    const gcc = gccRe.exec(line);
    if (gcc) {
      if (startLine === null) startLine = i;
      if (gcc[4] === 'error') {
        errors += 1;
        errorCause = safeText(gcc[5]!, MAX_CAUSE);
      } else {
        warnings += 1;
        warningCause = safeText(gcc[5]!, MAX_CAUSE);
      }
      continue;
    }
    const rust = rustRe.exec(line);
    if (!rust) continue;
    const next = (lines[i + 1] ?? '').trim();
    if (!rust[2] && !next.startsWith('-->')) continue;
    if (startLine === null) startLine = i;
    if (rust[1] === 'error') {
      errors += 1;
      errorCause = safeText(rust[3]!, MAX_CAUSE);
    } else {
      warnings += 1;
      warningCause = safeText(rust[3]!, MAX_CAUSE);
    }
  }
  if (startLine === null || (errors === 0 && warnings === 0)) return [];
  const counts: SummaryCount[] = [];
  if (errors > 0) counts.push(count('errors', 'Ошибок', errors));
  if (warnings > 0) counts.push(count('warnings', 'Предупреждений', warnings));
  return [
    {
      kind: 'diagnostics',
      format: 'diagnostics',
      startLine,
      counts,
      segments: [],
      failures: [],
      cause: errorCause || warningCause,
      timingMs: null,
      stages: [],
      internalFailure: errors > 0
    }
  ];
}

function parseChanges(lines: string[]): RawSummary[] {
  const statRe = /^\s*(\d+)\s+files?\s+changed(?:,\s*(\d+)\s+insertions?\(\+\))?(?:,\s*(\d+)\s+deletions?\(-\))?\s*$/;
  let stat: { index: number; files: number; insertions: number | null; deletions: number | null } | null = null;
  for (let i = 0; i < lines.length; i += 1) {
    const match = statRe.exec(lines[i]!);
    if (!match) continue;
    stat = {
      index: i,
      files: Number.parseInt(match[1]!, 10),
      insertions: match[2] !== undefined ? Number.parseInt(match[2], 10) : null,
      deletions: match[3] !== undefined ? Number.parseInt(match[3], 10) : null
    };
  }
  if (stat) {
    const counts: SummaryCount[] = [count('files', 'Файлов', stat.files)];
    if (stat.insertions !== null) counts.push(count('insertions', 'Добавлено', stat.insertions));
    if (stat.deletions !== null) counts.push(count('deletions', 'Удалено', stat.deletions));
    const segments =
      stat.insertions !== null && stat.deletions !== null
        ? segmentsFor({ insertions: stat.insertions, deletions: stat.deletions }, stat.insertions + stat.deletions)
        : [];
    return [
      {
        kind: 'changes',
        format: 'changes',
        startLine: stat.index,
        counts,
        segments,
        failures: [],
        cause: '',
        timingMs: null,
        stages: [],
        internalFailure: false
      }
    ];
  }
  let first = -1;
  let modified = 0;
  let untracked = 0;
  let conflicts = 0;
  const statusRe = /^([ MADRCU?!]{2})\s+(.+)$/;
  for (let i = 0; i < lines.length; i += 1) {
    const match = statusRe.exec(lines[i]!);
    if (!match) continue;
    const code = match[1]!;
    if (code === '  ') continue;
    if (code === '??') untracked += 1;
    else if (code === '!!') continue;
    else if (code.includes('U') || code === 'AA' || code === 'DD') conflicts += 1;
    else modified += 1;
    if (first < 0) first = i;
  }
  if (first < 0 || modified + untracked + conflicts === 0) return [];
  const counts: SummaryCount[] = [];
  if (modified > 0) counts.push(count('modified', 'Изменено', modified));
  if (untracked > 0) counts.push(count('untracked', 'Без отслеживания', untracked));
  if (conflicts > 0) counts.push(count('conflicts', 'Конфликты', conflicts));
  return [
    {
      kind: 'changes',
      format: 'changes',
      startLine: first,
      counts,
      segments: [],
      failures: [],
      cause: '',
      timingMs: null,
      stages: [],
      internalFailure: false
    }
  ];
}

function parseInstall(lines: string[]): RawSummary[] {
  const out: RawSummary[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    if (/\badded\s+\d+\s+packages?\b/i.test(line)) {
      const counts: SummaryCount[] = [];
      const added = /\badded\s+(\d+)\s+packages?\b/i.exec(line);
      const removed = /\bremoved\s+(\d+)\s+packages?\b/i.exec(line);
      const changed = /\bchanged\s+(\d+)\s+packages?\b/i.exec(line);
      if (added) counts.push(count('added', 'Добавлено', Number.parseInt(added[1]!, 10)));
      if (removed) counts.push(count('removed', 'Удалено', Number.parseInt(removed[1]!, 10)));
      if (changed) counts.push(count('changed', 'Изменено', Number.parseInt(changed[1]!, 10)));
      for (const other of lines) {
        const vulnerabilities = /\bfound\s+(\d+)\s+vulnerabilit(?:y|ies)\b/i.exec(other);
        if (vulnerabilities) {
          counts.push(count('vulnerabilities', 'Уязвимостей', Number.parseInt(vulnerabilities[1]!, 10)));
          break;
        }
      }
      if (counts.length > 0) {
        out.push({
          kind: 'install',
          format: 'install',
          startLine: i,
          counts,
          segments: [],
          failures: [],
          cause: '',
          timingMs: null,
          stages: [],
          internalFailure: false
        });
      }
      continue;
    }
    const pip = /^Successfully installed\s+(.+)$/.exec(line);
    if (pip) {
      const packages = pip[1]!.trim().split(/\s+/).filter(Boolean).length;
      if (packages > 0) {
        out.push({
          kind: 'install',
          format: 'install',
          startLine: i,
          counts: [count('installed', 'Установлено', packages)],
          segments: [],
          failures: [],
          cause: '',
          timingMs: null,
          stages: [],
          internalFailure: false
        });
      }
    }
  }
  return out;
}

function parseDocker(lines: string[]): RawSummary[] {
  const buildIds = new Set<string>();
  let firstBuild = -1;
  let firstCompose = -1;
  const actions: Record<string, number> = {};
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const done = /^#(\d+)\s+DONE\b/.exec(line.trimStart());
    if (done) {
      buildIds.add(done[1]!);
      if (firstBuild < 0) firstBuild = i;
      continue;
    }
    const trimmed = line.trimStart();
    if (trimmed.length === 0) continue;
    const code = trimmed.charCodeAt(0);
    if (code !== 0x2714 && code !== 0x2713) continue;
    const rest = trimmed.slice(1).trimStart();
    const compose = /^(?:Network|Container)\s+.*\s+(Created|Started|Recreated|Stopped|Removed)\s*$/.exec(rest);
    if (compose) {
      const action = compose[1]!;
      actions[action] = (actions[action] ?? 0) + 1;
      if (firstCompose < 0) firstCompose = i;
    }
  }
  const counts: SummaryCount[] = [];
  if (buildIds.size > 0) counts.push(count('steps', 'Шагов', buildIds.size));
  const labels: [string, string][] = [
    ['Created', 'Создано'],
    ['Started', 'Запущено'],
    ['Recreated', 'Пересоздано'],
    ['Stopped', 'Остановлено'],
    ['Removed', 'Удалено']
  ];
  for (const [action, label] of labels) {
    if ((actions[action] ?? 0) > 0) counts.push(count(action.toLowerCase(), label, actions[action]!));
  }
  if (counts.length === 0) return [];
  const start = firstBuild >= 0 && (firstCompose < 0 || firstBuild < firstCompose) ? firstBuild : firstCompose;
  return [
    {
      kind: 'docker',
      format: 'docker',
      startLine: start < 0 ? 0 : start,
      counts,
      segments: [],
      failures: [],
      cause: '',
      timingMs: null,
      stages: [],
      internalFailure: false
    }
  ];
}

interface CauseCandidate {
  text: string;
  index: number;
}

function anchoredCause(lines: string[]): CauseCandidate | null {
  let last: CauseCandidate | null = null;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const error = /^(?:BLOCKED|FATAL|[Ee]rror):\s*(.+?)\s*$/.exec(line);
    if (error) {
      const text = safeText(error[1]!, MAX_CAUSE);
      if (text) last = { text, index: i };
      continue;
    }
    const failedStage = /^---\s+(.+?)\s+упал\s+---\s*$/.exec(line);
    if (failedStage) {
      const text = safeText(`${failedStage[1]!} упал`, MAX_CAUSE);
      if (text) last = { text, index: i };
    }
  }
  return last;
}

interface RawStage extends SummaryStage {
  /** Исходное имя этапа до очистки и обрезки: по нему ищется строка длительности. */
  rawName: string;
}

function stageMatches(stage: RawStage, durationName: string): boolean {
  if (stage.rawName === durationName) return true;
  // check.sh печатает заголовок параллельного этапа с уточнением, а длительность — без него.
  return durationName === 'линт и тесты' && stage.rawName === 'линт и тесты (параллельно)';
}

function parseStages(lines: string[]): RawSummary[] {
  const stages: RawStage[] = [];
  let current: RawStage | null = null;
  let firstLine = -1;
  let truncated = false;
  const headerRe = /^\s*==>\s+(.+?)\s*$/;
  const durationRe = /^\s{2,}(.+?):\s+(\d+)s\s*$/;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const header = headerRe.exec(line);
    if (header) {
      const rawName = header[1]!.trim();
      const name = safeText(rawName, MAX_NAME);
      if (!name) continue;
      if (stages.length >= MAX_STAGES) {
        truncated = true;
        current = null;
        continue;
      }
      current = { rawName, name, state: 'pending', durationMs: null };
      stages.push(current);
      if (firstLine < 0) firstLine = i;
      continue;
    }
    if (!current) continue;
    const duration = durationRe.exec(line);
    if (duration) {
      const rawName = duration[1]!.trim();
      let target: RawStage | null = null;
      for (let k = stages.length - 1; k >= 0; k -= 1) {
        const stage = stages[k]!;
        if (stage.durationMs !== null || !stageMatches(stage, rawName)) continue;
        target = stage;
        break;
      }
      if (target) {
        target.durationMs = Number.parseInt(duration[2]!, 10) * 1000;
        if (target.state !== 'failed') target.state = 'done';
      }
      continue;
    }
    if (/^\s*---\s+.+?\s+упал\s+---\s*$/.test(line) || /^(?:BLOCKED|FATAL|[Ee]rror):\s*/.test(line)) {
      current.state = 'failed';
    }
  }
  if (stages.length === 0) return [];
  return [
    {
      kind: 'stages',
      format: 'stages',
      startLine: firstLine < 0 ? 0 : firstLine,
      counts: [],
      segments: [],
      failures: [],
      cause: '',
      timingMs: null,
      stages: stages.map(({ name, state, durationMs }) => ({ name, state, durationMs })),
      internalFailure: stages.some((stage) => stage.state === 'failed'),
      uncertain: truncated,
      dedupeDetail: stages.map((stage) => stage.rawName).join('\u0000')
    }
  ];
}

function signatureOf(raw: RawSummary): string {
  return [
    raw.kind,
    raw.format,
    raw.counts.map((item) => `${item.key}:${item.value}`).join(','),
    raw.timingMs ?? '',
    raw.failures.join('\u0000'),
    raw.cause,
    raw.stages.map((stage) => `${stage.name}:${stage.state}:${stage.durationMs ?? ''}`).join(','),
    raw.dedupeDetail ?? '',
    raw.uncertain === true ? 'uncertain' : '',
    raw.internalFailure ? 'failure' : ''
  ].join('|');
}

function toSummary(raw: RawSummary, options: ParseSummaryOptions, externalCause: CauseCandidate | null, clipped: boolean): ExecutionSummary {
  const incomplete = options.incomplete === true || clipped || raw.uncertain === true;
  const failed = options.failed === true || raw.internalFailure;
  let verdict: SummaryVerdict;
  if (failed) verdict = 'failure';
  else if (incomplete) verdict = 'neutral';
  else if (options.succeeded === true) verdict = 'success';
  else verdict = 'neutral';
  let cause = raw.cause;
  if (!cause && verdict === 'failure' && externalCause && externalCause.index > raw.startLine) cause = externalCause.text;
  return {
    kind: raw.kind,
    title: TITLES[raw.kind],
    counts: raw.counts,
    segments: incomplete ? [] : raw.segments,
    failures: raw.failures,
    cause,
    timingMs: raw.timingMs,
    stages: raw.stages.map((stage) => ({ name: stage.name, state: stage.state, durationMs: stage.durationMs })),
    incomplete,
    verdict,
    tone: verdict === 'failure' ? 'danger' : verdict === 'success' ? 'success' : 'muted'
  };
}

/** Сводки из реального вывода: тесты, сборка, изменения Git, установка, Docker и этапы задач. */
export function parseExecutionSummaries(rawOutput: string, options: ParseSummaryOptions = {}): ExecutionSummary[] {
  if (!rawOutput) return [];
  const normalized = normalize(rawOutput);
  const allLines = normalized.text.split('\n');
  let clipped = normalized.clipped;
  let lines = allLines;
  if (allLines.length > MAX_LINES) {
    clipped = true;
    lines = allLines.slice(-MAX_LINES);
  }
  const allowed = options.command === undefined ? null : formatsFor(options.command);
  if (allowed && allowed.size === 0) return [];

  const raws: RawSummary[] = [];
  if (!allowed || allowed.has('cargo')) raws.push(...parseCargo(lines), ...parseNextest(lines));
  if (!allowed || allowed.has('pytest')) raws.push(...parsePytest(lines));
  if (!allowed || allowed.has('vitest')) raws.push(...parseVitest(lines));
  if (!allowed || allowed.has('diagnostics')) raws.push(...parseDiagnostics(lines));
  if (!allowed || allowed.has('changes')) raws.push(...parseChanges(lines));
  if (!allowed || allowed.has('install')) raws.push(...parseInstall(lines));
  if (!allowed || allowed.has('docker')) raws.push(...parseDocker(lines));
  if (!allowed) raws.push(...parseStages(lines));

  const ordered = raws.sort((a, b) => a.startLine - b.startLine || a.format.localeCompare(b.format));
  const unique: RawSummary[] = [];
  let previousSignature = '';
  for (const item of ordered) {
    const signature = signatureOf(item);
    // Повторённый подряд хвост того же набора не удваивает сводку; разные равные наборы остаются.
    if (unique.length > 0 && signature === previousSignature) continue;
    unique.push(item);
    previousSignature = signature;
  }
  const bounded = unique.length > MAX_SUMMARIES ? unique.slice(-MAX_SUMMARIES) : unique;
  if (unique.length > MAX_SUMMARIES) clipped = true;
  const externalCause = anchoredCause(lines);
  return bounded.map((item) => toSummary(item, options, externalCause, clipped));
}

/** Формат длительности задачи и доли для подписи сегментов без запроса к DOM. */
export function segmentLabel(parts: readonly SummarySegment[]): string {
  const total = parts.reduce((acc, part) => acc + part.value, 0);
  return `${parts.map((part) => `${part.label} ${fmt.number(part.value)}`).join(', ')} из ${fmt.number(total)}`;
}
