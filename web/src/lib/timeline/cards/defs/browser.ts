// MCP-сервер Agent F: он водит Firefox владельца. Значимые действия стоят своей строкой,
// чтения и служебные вызовы сворачиваются семейством «Смотрит в браузере».
import { fmt } from '#lib/format/ru.js';
import { BROWSER_READS } from '../browserTools';
import { isObject, list, str, type Json } from '../json';
import { clip, say } from '../copy';
import { agentFServer, toolId } from '../toolId';
import { domainOf } from './web';
import type { CardCall, CardLogic } from '../types';

export { BROWSER_ACTIONS, BROWSER_READS } from '../browserTools';

/** Подряд идущие чтения и служебные вызовы браузера собираются в одну строку. */
export const BROWSER_FOLD = 'browser';

const SEARCH_OPS = new Set(['find', 'find_in_page', 'search_history', 'search_bookmarks']);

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
}

/** Ответ иногда приходит обёрнутым в `{"result": "…"}`; текст берём из него. */
function unwrap(text: string): string {
  const raw = text.trim();
  if (!raw.startsWith('{')) return raw;
  try {
    const value = JSON.parse(raw) as Json;
    if (isObject(value) && typeof value.result === 'string') return value.result.trim();
  } catch {
    // Не JSON: ниже прочитаем как обычный текст.
  }
  return raw;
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
  const lines = unwrap(text).split('\n');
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
  for (const rawLine of rest) {
    const line = rawLine.replace(/\s+$/, '');
    const head = line.trim();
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
      if (head) effects.push(stripBullet(line));
    } else if (section === 'changes') {
      if (head) changes.push(stripBullet(line));
    } else {
      result.push(line);
    }
  }
  return { tab, effects, changes, result: cleanResult(result) };
}

/** Ошибка Agent F: `Error (stale_ref): …` или просто `Error: …`. */
export function agentError(text: string): { code: string; message: string } | null {
  const line = text.split('\n').find((part) => part.trim())?.trim() ?? '';
  const match = /^Error(?:\s*\(([^)]+)\))?:\s*(.*)$/.exec(line);
  return match ? { code: match[1] ?? '', message: (match[2] ?? '').trim() } : null;
}

/** Имя элемента из строки `Clicked <role> "<name>" [ref=…]`. */
export function clickedName(text: string): string {
  return /Clicked\s+[^"\n]*?"([^"]+)"/.exec(text)?.[1]?.trim() ?? '';
}

/** Имя поля из строки `Typed into <role> "<name>"`. */
export function typedField(text: string): string {
  return /Typed into\s+[^"\n]*?"([^"]+)"/.exec(text)?.[1]?.trim() ?? '';
}

/** Имя перетаскиваемого элемента из строки `Dragged <role> "<name>"`. */
export function draggedName(text: string): string {
  return /Dragged\s+[^"\n]*?"([^"]+)"/.exec(text)?.[1]?.trim() ?? '';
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
    const domain = domainOf(nav[1]!);
    if (domain) return `перешла на ${domain}`;
  }
  const tab = /(?:new\s+tab|tab)\s+"([^"]+)"/i.exec(text);
  if (tab && /open|creat|appear/i.test(text)) return `открылась вкладка «${tab[1]}»`;
  if (/new tab|opened a tab/i.test(text)) return 'открылась вкладка';
  return clip(text.replace(/\.$/, ''), 100);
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
    case 'find_in_page':
      return `Поиск ${data.value ? `«${data.value}»` : 'на странице'}${at}`;
    case 'wait_for':
      return `Ждёт изменения страницы${at}`;
    case 'list_tabs':
      return 'Вкладки браузера';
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
    case 'get_console':
      return `Консоль страницы${at}`;
    case 'get_network':
      return `Сеть страницы${at}`;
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
    const parsed = parseAgentResult(call.output);
    const input = call.input;
    const url = parsed.tab?.url ?? str(input.url);
    const domain = domainOf(url);
    const title = parsed.tab?.title ?? '';
    const fallbackName = str(input.selector) || str(input.ref);
    // Схема `upload_file` называет поле `paths`; прежняя форма `files` остаётся запасной.
    const fromPaths = fileNames(input.paths);
    const files = fromPaths.length > 0 ? fromPaths : fileNames(input.files);
    const selectChoice = op === 'select_option' ? choiceNames(input.labels) || choiceNames(input.values) : '';
    const focusTab = op === 'focus_tab' ? tabName(input.tab) : '';
    const error = agentError(parsed.result);
    return {
      op,
      server: agentFServer(call.name) ?? '',
      tab: parsed.tab,
      action: str(input.action),
      name: clickedName(parsed.result) || draggedName(parsed.result) || typedField(parsed.result) || fallbackName,
      typed: clip(str(input.text), 120),
      keys: pressKeys(input),
      value: selectChoice || focusTab || str(input.value) || str(input.label) || str(input.option) || files[0] || query(input) || str(input.title) || str(input.name),
      files,
      code: str(input.code),
      effects: parsed.effects.map(shortenEffect).filter(Boolean),
      changes: parsed.changes,
      result: parsed.result,
      error: error?.message ?? '',
      errorCode: error?.code ?? '',
      hasImage: (call.result?.media.length ?? 0) > 0,
      title,
      url,
      domain
    };
  },
  summary(call, data) {
    const line = plainSummary(call, data);
    return labelled(data.server) ? `${data.server} · ${line}` : line;
  }
};

/** Второй и следующий браузеры Agent F различаются меткой сервера в строке. */
function labelled(server: string): boolean {
  return /^agent[-_]f[-_].+$/i.test(server);
}

function plainSummary(call: CardCall, data: BrowserData): string {
  const opened = [data.title ? clip(data.title, 70) : '', data.domain].filter(Boolean).join(' · ');
  switch (data.op) {
    case 'open_tab':
    case 'open_window':
    case 'navigate': {
      if (data.op === 'navigate' && data.action) {
        if (/back/i.test(data.action)) return call.state === 'running' ? 'Возвращается назад' : 'Назад';
        if (/forward/i.test(data.action)) return call.state === 'running' ? 'Идёт вперёд' : 'Вперёд';
        if (/reload/i.test(data.action)) return verb(call, 'Обновляет страницу', 'Обновила страницу', 'Обновление страницы');
      }
      if (data.op === 'open_window') return verb(call, 'Открывает окно', 'Открыла окно', 'Открытие окна');
      const word = verb(call, 'Открывает', 'Открыла', 'Открытие');
      return opened ? `${word}: ${opened}` : `${word} вкладку`;
    }
    case 'click':
      return `${verb(call, 'Нажимает', 'Нажала', 'Нажатие')}${data.name ? ` «${clip(data.name, 60)}»` : ' элемент'}`;
    case 'hover':
      return `${verb(call, 'Наводит', 'Навела', 'Наведение')}${data.name ? ` на «${clip(data.name, 60)}»` : ' курсор'}`;
    case 'scroll':
      return verb(call, 'Прокручивает страницу', 'Прокрутила страницу', 'Прокрутка страницы');
    case 'type': {
      // Набранный текст называет только готовый ввод: у сорванного и оборванного он в строку не идёт.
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
    default:
      return readLine(data);
  }
}

/** Чтения браузера: та же строка, но шум хода и своё семейство свёртки. */
export const browserRead: CardLogic<BrowserData> = { ...browser, noise: true, fold: BROWSER_FOLD };

/** Сколько страниц, поисков и прочих действий в свёрнутой строке браузера. */export function browserCounts(blocks: { toolName: string | null }[]): { pages: number; searches: number; actions: number } {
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
