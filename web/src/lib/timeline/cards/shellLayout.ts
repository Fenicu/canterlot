/**
 * Раскладка команды оболочки для карточки: цепочка по строкам, длинные аргументы с отступом,
 * обёртки (`bash -lc "…"`, `ssh host '…'`, `docker … sh -ec "…"`) раскрыты в заголовок и тело,
 * тела интерпретаторов (`python3 -c`, `node -e`, heredoc) помечены своим языком подсветки.
 * Это только показ: копируется исходная строка. Разбор намеренно свой, без библиотеки:
 * ему нужны лишь кавычки, `$(…)` и верхние операторы, а на оборванной команде он обязан работать.
 */
import { splitCommand, type ShellOp, type ShellPiece } from './shell';

export interface ShellRow {
  text: string;
  /** Язык подсветки строки: `bash`, `python`, `javascript`…; `plain` — без подсветки. */
  lang: string;
}

/** Ширина, когда карточка не смогла измерить себя: SSR, jsdom, скрытая лента. */
export const DEFAULT_COLUMNS = 40;
/** Уже этого строки не переносятся: на такой ширине перенос только мешает чтению. */
export const MIN_COLUMNS = 24;

/** Колонки моноширинного текста в блоке кода; без измерений — 40, уже 24 не бывает. */
export function columnsFor(contentWidth: number, charWidth: number): number {
  if (!(contentWidth > 0) || !(charWidth > 0) || !Number.isFinite(contentWidth) || !Number.isFinite(charWidth)) return DEFAULT_COLUMNS;
  return Math.max(MIN_COLUMNS, Math.floor(contentWidth / charWidth));
}

/** Сколько обёрток раскрывается друг в друге: ssh → docker → sh -c → скрипт. */
const MAX_DEPTH = 4;
const STEP = '  ';
const CONTINUATION = '  ';

interface Word {
  raw: string;
  /** Значение после снятия кавычек и экранирования: внутри обёртки это и есть вложенный скрипт. */
  value: string;
  quoted: boolean;
  start: number;
}

const SHELLS = new Set(['sh', 'bash', 'zsh', 'dash', 'ash', 'ksh']);
const PREFIXES = new Set(['sudo', 'env', 'nohup', 'time', 'exec', 'command', 'nice', 'stdbuf', 'setsid']);
/** Параметры ssh, которым нужно значение: без этого хост не найти. */
const SSH_VALUE = new Set(['-b', '-c', '-D', '-E', '-e', '-F', '-I', '-i', '-J', '-L', '-l', '-m', '-O', '-o', '-p', '-Q', '-R', '-S', '-W', '-w']);
/** Длинные флаги без значения: следующее слово — не их аргумент. */
const BOOLEAN_LONG = /^--(?:no-|rm$|all|release$|verbose$|quiet$|silent$|force$|dry-run$|workspace$|lib$|check$|help$|version$|frozen$|locked$|offline$|detach$|tty$|interactive$|privileged$|read-only$|stat$|oneline$)/;
const HEREDOC_LANG: Record<string, string> = { py: 'python', js: 'javascript', mjs: 'javascript', cjs: 'javascript', ts: 'typescript', json: 'json', yaml: 'yaml', yml: 'yaml', toml: 'toml', md: 'markdown', sh: 'bash', sql: 'sql', rs: 'rust', html: 'xml', xml: 'xml', css: 'css', go: 'go' };

const bash = (text: string): ShellRow => ({ text, lang: 'bash' });
const base = (word: string) => word.slice(word.lastIndexOf('/') + 1);

/** Конец `$(…)`: индекс за парной скобкой; `text.length`, если скобка не закрыта. */
function skipSubst(text: string, open: number): number {
  let depth = 0;
  let i = open;
  while (i < text.length) {
    const ch = text[i]!;
    if (ch === '\\') i += 2;
    else if (ch === "'") {
      const end = text.indexOf("'", i + 1);
      i = end < 0 ? text.length : end + 1;
    } else if (ch === '"') {
      i += 1;
      while (i < text.length && text[i] !== '"') i += text[i] === '\\' ? 2 : text[i] === '$' && text[i + 1] === '(' ? skipSubst(text, i + 1) - i : 1;
      i += 1;
    } else {
      if (ch === '(') depth += 1;
      else if (ch === ')' && --depth === 0) return i + 1;
      i += 1;
    }
  }
  return text.length;
}

/** Слова простой команды. Незакрытая кавычка забирает весь остаток: команда может быть оборвана. */
function tokenize(text: string, semicolons = false): Word[] {
  const words: Word[] = [];
  let i = 0;
  while (i < text.length) {
    if (/\s/.test(text[i]!)) {
      i += 1;
      continue;
    }
    const start = i;
    let value = '';
    let quoted = false;
    if (semicolons && text[i] === ';') {
      words.push({ raw: ';', value: ';', quoted: false, start });
      i += 1;
      continue;
    }
    while (i < text.length && !/\s/.test(text[i]!) && !(semicolons && text[i] === ';')) {
      const ch = text[i]!;
      const next = text[i + 1] ?? '';
      if (ch === "'") {
        quoted = true;
        const end = text.indexOf("'", i + 1);
        value += text.slice(i + 1, end < 0 ? text.length : end);
        i = end < 0 ? text.length : end + 1;
      } else if (ch === '"') {
        quoted = true;
        i += 1;
        while (i < text.length && text[i] !== '"') {
          const inner = text[i]!;
          if (inner === '\\' && i + 1 < text.length) {
            const escaped = text[i + 1]!;
            if ('"\\$`'.includes(escaped)) value += escaped;
            else if (escaped !== '\n') value += inner + escaped;
            i += 2;
          } else if (inner === '$' && text[i + 1] === '(') {
            const end = skipSubst(text, i + 1);
            value += text.slice(i, end);
            i = end;
          } else {
            value += inner;
            i += 1;
          }
        }
        i += 1;
      } else if (ch === '\\') {
        if (next !== '\n') value += next;
        i += 2;
      } else if (ch === '$' && next === '(') {
        const end = skipSubst(text, i + 1);
        value += text.slice(i, end);
        i = end;
      } else {
        value += ch;
        i += 1;
      }
    }
    words.push({ raw: text.slice(start, Math.min(i, text.length)), value, quoted, start });
  }
  return words;
}

/** Перевод строки вне кавычек и скобок: автор сам разложил скрипт по строкам. */
function hasBareNewline(text: string): boolean {
  let i = 0;
  let parens = 0;
  while (i < text.length) {
    const ch = text[i]!;
    if (ch === '\\') i += 2;
    else if (ch === "'") {
      const end = text.indexOf("'", i + 1);
      if (end < 0) return false;
      i = end + 1;
    } else if (ch === '"') {
      i += 1;
      while (i < text.length && text[i] !== '"') i += text[i] === '\\' ? 2 : text[i] === '$' && text[i + 1] === '(' ? skipSubst(text, i + 1) - i : 1;
      i += 1;
    } else {
      if (ch === '(') parens += 1;
      else if (ch === ')') parens -= 1;
      else if (ch === '\n' && parens <= 0) return true;
      i += 1;
    }
  }
  return false;
}

/** Флаг и его значение держатся вместе: перенос между ними сломал бы чтение. */
function units(words: Word[]): string[] {
  const out: string[] = [];
  const command = commandIndex(words);
  for (let i = 0; i < words.length; i += 1) {
    const word = words[i]!;
    const next = words[i + 1];
    // Имя команды не отрывается от первого флага: «rg -n», а не «rg» на отдельной строке.
    if (i === command && next && !next.quoted && /^-[^\s-]|^--/.test(next.raw)) {
      out.push(`${word.raw} ${next.raw}`);
      i += 1;
      continue;
    }
    if (!word.quoted && next && /^(?:\d*[<>]{1,2}&?|&>>?)$/.test(word.raw)) {
      out.push(`${word.raw} ${next.raw}`);
      i += 1;
      continue;
    }
    const flag = !word.quoted && /^-[^\s-]$|^--[^\s=]+$/.test(word.raw);
    const long = word.raw.startsWith('--');
    if (flag && next && !(!next.quoted && next.raw.startsWith('-')) && !(long && BOOLEAN_LONG.test(word.raw))) {
      out.push(`${word.raw} ${next.raw}`);
      i += 1;
    } else out.push(word.raw);
  }
  return out;
}

/** Слова в строки по ширине; продолжение с отступом. Слово длиннее строки остаётся целым. */
function fill(words: Word[], width: number): string[] {
  const rows: string[] = [];
  for (const unit of units(words)) {
    const last = rows[rows.length - 1];
    if (last !== undefined && last.length + 1 + unit.length <= width) rows[rows.length - 1] = `${last} ${unit}`;
    else rows.push(rows.length === 0 ? unit : `${CONTINUATION}${unit}`);
  }
  return rows;
}

/** Заголовок: слова до тела обёртки, перенесённые по ширине. */
function header(words: Word[], width: number): ShellRow[] {
  return fill(words, width).map(bash);
}

function indented(rows: ShellRow[], pad = STEP): ShellRow[] {
  return rows.map((row) => ({ ...row, text: row.text ? `${pad}${row.text}` : row.text }));
}

/** Где команда после `sudo`, `env A=b`, `timeout 5`, `A=b`. */
function commandIndex(words: Word[]): number {
  let i = 0;
  while (i < words.length) {
    const word = words[i]!;
    const name = base(word.raw);
    if (!word.quoted && /^[A-Za-z_]\w*=/.test(word.raw)) i += 1;
    else if (PREFIXES.has(name)) {
      i += 1;
      while (i < words.length && /^-/.test(words[i]!.raw)) i += 1;
    } else if (name === 'timeout') {
      i += 1;
      while (i < words.length && /^-/.test(words[i]!.raw)) i += 1;
      i += 1;
    } else break;
  }
  return Math.min(i, words.length - 1);
}

interface Wrapper {
  /** Слова до тела (включительно с флагом). */
  head: Word[];
  /** Текст тела: скрипт без внешних кавычек. */
  body: string;
  tail: Word[];
  lang: 'bash' | 'python' | 'javascript';
}

function findWrapper(words: Word[], from: number): Wrapper | null {
  const name = base(words[from]?.value ?? '');
  const flagAt = (pattern: RegExp, firstOnly: boolean) => {
    for (let k = from + 1; k < words.length - 1; k += 1) {
      const word = words[k]!;
      if (!word.quoted && pattern.test(word.raw)) return k;
      if (firstOnly && !word.raw.startsWith('-')) return -1;
    }
    return -1;
  };
  if (/^python[\d.]*$/.test(name)) {
    const k = flagAt(/^-[A-Za-z]*c$/, true);
    if (k >= 0) return { head: words.slice(0, k + 1), body: words[k + 1]!.value, tail: words.slice(k + 2), lang: 'python' };
    return null;
  }
  if (name === 'node' || name === 'nodejs' || name === 'bun') {
    const k = flagAt(/^(?:-[ep]|--eval|--print)$/, true);
    if (k >= 0) return { head: words.slice(0, k + 1), body: words[k + 1]!.value, tail: words.slice(k + 2), lang: 'javascript' };
    return null;
  }
  // Оболочка с `-c` где угодно в команде: `bash -lc`, `docker … --entrypoint /bin/sh img -ec "…"`.
  for (let k = from; k < words.length - 1; k += 1) {
    const word = words[k]!;
    if (word.quoted || !/^-[A-Za-z]*c[A-Za-z]*$/.test(word.raw) || word.raw.startsWith('--')) continue;
    const shellAt = words.findIndex((other, at) => at >= Math.max(from, k - 3) && at < k && SHELLS.has(base(other.value)));
    if (shellAt >= 0) return { head: words.slice(0, k + 1), body: words[k + 1]!.value, tail: words.slice(k + 2), lang: 'bash' };
  }
  if (name === 'ssh') {
    let k = from + 1;
    while (k < words.length && words[k]!.raw.startsWith('-')) k += SSH_VALUE.has(words[k]!.raw) ? 2 : 1;
    // Хост найден, и за ним удалённая команда.
    const remote = words.slice(k + 1);
    if (k < words.length && remote.length > 0) {
      const body = remote.length === 1 ? remote[0]!.value : remote.map((word) => word.raw).join(' ');
      return { head: words.slice(0, k + 1), body, tail: [], lang: 'bash' };
    }
  }
  return null;
}

function trimBlankEdges(lines: string[]): string[] {
  let from = 0;
  let to = lines.length;
  while (from < to && !lines[from]!.trim()) from += 1;
  while (to > from && !lines[to - 1]!.trim()) to -= 1;
  return lines.slice(from, to);
}

/** Одна простая команда: обёртка раскрывается, остальное — в строки по ширине. */
function layoutSimple(text: string, width: number, depth: number): ShellRow[] {
  const whole = text.trim();
  const words = tokenize(whole);
  if (words.length === 0) return [];
  const wrapper = depth < MAX_DEPTH ? findWrapper(words, commandIndex(words)) : null;
  if (wrapper && (whole.length > width || wrapper.body.includes('\n'))) {
    const inner =
      wrapper.lang === 'bash'
        ? layoutScript(wrapper.body, width - STEP.length, depth + 1)
        : trimBlankEdges(wrapper.body.split('\n')).map((line) => ({ text: line, lang: wrapper.lang }));
    // Одна короткая строка тела не стоит отдельного блока: она остаётся в заголовке.
    if (inner.length > 1 || wrapper.lang !== 'bash') {
      const rows = header(wrapper.head, width);
      rows.push(...indented(inner));
      if (wrapper.tail.length > 0) rows.push(...header(wrapper.tail, width));
      return rows;
    }
  }
  if (!whole.includes('\n') && whole.length <= width) return [bash(whole)];
  const compound = depth < MAX_DEPTH ? layoutCompound(whole, width, depth) : null;
  if (compound) return compound;
  // Многострочное слово (сообщение коммита): разметка автора остаётся как есть.
  if (whole.includes('\n')) return whole.split('\n').map(bash);
  return header(words, width);
}

const OPENERS = new Set(['for', 'while', 'until', 'if', 'select']);
const CLOSERS: Record<string, string> = { for: 'done', while: 'done', until: 'done', select: 'done', if: 'fi' };

/**
 * `for … do … done`, `while`, `if … then … else … fi` целиком: заголовок, тело с отступом, закрывающее слово.
 * Вложенные составные команды остаются в теле строкой как есть. `null` — это не одна такая команда.
 */
function layoutCompound(text: string, width: number, depth: number): ShellRow[] | null {
  const words = tokenize(text, true);
  const first = words[0]?.raw ?? '';
  if (!OPENERS.has(first)) return null;
  const closer = CLOSERS[first]!;
  let level = 0;
  let atStart = true;
  const marks: { at: number; word: string }[] = [];
  let end = -1;
  for (let i = 0; i < words.length; i += 1) {
    const word = words[i]!;
    const plain = !word.quoted ? word.raw : '';
    if (atStart && OPENERS.has(plain)) level += 1;
    else if (atStart && (plain === 'done' || plain === 'fi')) {
      level -= 1;
      if (level === 0) {
        end = i;
        break;
      }
    } else if (level === 1 && atStart && ['do', 'then', 'else', 'elif'].includes(plain)) marks.push({ at: i, word: plain });
    atStart = plain === ';' || ['do', 'then', 'else', 'elif', '&&', '||', '|', '!'].includes(plain) || (atStart && OPENERS.has(plain));
  }
  if (end < 0 || words[end]!.raw !== closer || marks.length === 0) return null;
  const rows: ShellRow[] = [];
  const slice = (from: number, to: number) => text.slice(from, to).trim().replace(/;$/, '').trim();
  let from = words[0]!.start;
  for (let m = 0; m < marks.length; m += 1) {
    const mark = marks[m]!;
    const keywordEnd = words[mark.at]!.start + mark.word.length;
    const label = slice(from, keywordEnd);
    // `else` и `elif` начинают собственную строку; `do` и `then` остаются в заголовке.
    rows.push(...header(tokenize(label), width));
    const stop = m + 1 < marks.length ? words[marks[m + 1]!.at]!.start : words[end]!.start;
    const body = slice(keywordEnd, stop);
    if (body) rows.push(...indented(layoutScript(body, width - STEP.length, depth + 1)));
    from = stop;
  }
  rows.push(bash(text.slice(words[end]!.start).trim()));
  return rows;
}

/** Цепочка команд на верхнем уровне: по строке на команду, оператор в начале строки. */
function layoutList(text: string, width: number, depth: number): ShellRow[] {
  const whole = text.trim();
  if (whole.length <= width && !whole.includes('\n')) return layoutSimple(whole, width, depth);
  const pieces = splitCommand(whole, true);
  if (!pieces || pieces.length < 2) return layoutSimple(whole, width, depth);

  const items: { op: ShellOp; stages: ShellPiece[] }[] = [];
  for (const piece of pieces) {
    const isList = piece.op === '' || piece.op === '&&' || piece.op === '||' || piece.op === ';' || piece.op === '&';
    if (isList || items.length === 0) items.push({ op: piece.op, stages: [piece] });
    else items[items.length - 1]!.stages.push(piece);
  }

  const rows: ShellRow[] = [];
  for (const item of items) {
    let lead = '';
    if (item.op === ';' || item.op === '&') {
      if (rows.length > 0) rows[rows.length - 1]!.text += item.op === ';' ? ';' : ' &';
    } else if (item.op === '&&' || item.op === '||') lead = `${item.op} `;
    item.stages.forEach((stage, index) => {
      if (!stage.text) return;
      const prefix = index === 0 ? lead : `${STEP}${stage.op} `;
      const own = layoutSimple(stage.text, width - prefix.length, depth);
      own.forEach((row, at) => rows.push({ ...row, text: `${at === 0 ? prefix : ' '.repeat(prefix.length)}${row.text}` }));
    });
  }
  return rows;
}

/** Язык тела heredoc: по интерпретатору в команде или по расширению файла, в который пишут. */
function heredocLang(head: string): string {
  const words = tokenize(head);
  const at = words.length > 0 ? commandIndex(words) : 0;
  const name = base(words[at]?.value ?? '');
  if (/^python[\d.]*$/.test(name)) return 'python';
  if (name === 'node' || name === 'nodejs') return 'javascript';
  if (SHELLS.has(name)) return 'bash';
  for (const word of words) {
    const ext = word.value.slice(word.value.lastIndexOf('.') + 1).toLowerCase();
    if (word.value.includes('.') && HEREDOC_LANG[ext]) return HEREDOC_LANG[ext]!;
  }
  return 'plain';
}

/** Строка с `<<'EOF'` вне кавычек: слово-ограничитель и признак `<<-`. */
function heredocStart(line: string): { delimiter: string; tabs: boolean } | null {
  const match = /<<(-?)\s*(["']?)([A-Za-z_][\w-]*)\2/.exec(line);
  if (!match || line[match.index - 1] === '<' || line[match.index + 2] === '<') return null;
  const before = line.slice(0, match.index).replace(/\\./g, '');
  if ((before.match(/'/g)?.length ?? 0) % 2 === 1 || (before.match(/"/g)?.length ?? 0) % 2 === 1) return null;
  return { delimiter: match[3]!, tabs: match[1] === '-' };
}

/** Скрипт: цепочка, heredoc или готовая многострочная разметка автора. */
export function layoutScript(script: string, width: number, depth: number): ShellRow[] {
  const text = script.replace(/\s+$/, '');
  if (!hasBareNewline(text)) return layoutList(text, width, depth);
  const lines = text.split('\n');
  const rows: ShellRow[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i]!;
    i += 1;
    const start = heredocStart(line);
    if (!start) {
      rows.push(bash(line));
      continue;
    }
    rows.push(bash(line));
    const lang = heredocLang(line);
    while (i < lines.length) {
      const body = lines[i]!;
      i += 1;
      const closes = (start.tabs ? body.replace(/^\t+/, '') : body) === start.delimiter;
      rows.push(closes ? bash(body) : { text: body, lang });
      if (closes) break;
    }
  }
  return rows;
}

/**
 * Строки команды для показа. `null` — раскладка ничего не улучшила или не удалась:
 * карточка рисует прежний вид.
 */
export function layoutCommand(command: string, columns = DEFAULT_COLUMNS): ShellRow[] | null {
  try {
    const width = Number.isFinite(columns) ? Math.max(MIN_COLUMNS, Math.floor(columns)) : DEFAULT_COLUMNS;
    const rows = layoutScript(command.trim(), width, 0);
    return rows.length > 0 ? rows : null;
  } catch {
    return null;
  }
}
