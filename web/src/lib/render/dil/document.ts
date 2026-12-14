import type { StateBlock, Token } from 'markdown-it';
import { createMarkdownIt, sharedMarkdown } from '../markdown';
import { sanitizeRendered } from '../sanitize';
import { hasDilCandidate, parseDilCard, type DilBudget, type DilCardParse } from './parser';
import { DIL_LIMITS, type DilDocument, type DilPart } from './types';

interface DilCardRegion {
  readonly start: number;
  readonly end: number;
  readonly boundary: boolean;
  readonly source: string;
  readonly result: DilCardParse;
}

interface DilEnv {
  readonly [key: string | symbol]: unknown;
  readonly dil: true;
  readonly final: boolean;
  readonly source: string;
  readonly map: readonly number[];
  readonly cards: DilCardRegion[];
  readonly budget: DilBudget;
  /** Начало первого кандидата сверх лимита: дальше один буквальный хвост. */
  overflowStart: number | null;
}

const encoder = new TextEncoder();

function utf8Bytes(text: string): number {
  return encoder.encode(text).length;
}

/** Одна и та же нормализация, что делает markdown-it перед разбором. */
function buildOffsetMap(source: string): number[] {
  const map: number[] = [];
  for (let index = 0; index < source.length; index += 1) {
    const code = source.charCodeAt(index);
    if (code === 13) {
      const original = index;
      if (source.charCodeAt(index + 1) === 10) index += 1;
      map.push(original);
    } else {
      map.push(index);
    }
  }
  map.push(source.length);
  return map;
}

function originalOffset(env: DilEnv, offset: number): number {
  return env.map[offset] ?? env.source.length;
}

function isDilStart(line: string): boolean {
  if (line.startsWith('{@body')) {
    const next = line[6];
    return line.length === 6 || next === ' ' || next === '\t';
  }
  for (const name of ['box', 'row', 'col', 'grid']) {
    const prefix = `<${name}`;
    if (line.startsWith(prefix)) {
      const next = line[prefix.length];
      return next === '>' || next === '/' || next === ' ' || next === '\t';
    }
  }
  return false;
}

function dilBlockRule(
  state: StateBlock,
  startLine: number,
  endLine: number,
  silent: boolean
): boolean {
  const env = state.env as Partial<DilEnv> | undefined;
  if (!env || env.dil !== true) return false;
  const current = env as DilEnv;
  // Карточка допустима только самостоятельным блоком верхнего уровня:
  // в цитатах, списках и вложенных контейнерах остаётся обычный Markdown.
  if (state.level !== 0 || state.parentType !== 'root') return false;
  if ((state.sCount[startLine] ?? 0) - state.blkIndent > 3) return false;

  const pos = (state.bMarks[startLine] ?? 0) + (state.tShift[startLine] ?? 0);
  const max = state.eMarks[startLine] ?? 0;
  if (!isDilStart(state.src.slice(pos, max))) return false;
  if (silent) return true;

  let next = startLine + 1;
  while (next < endLine && !state.isEmpty(next)) next += 1;
  const boundary = next < endLine;

  const normalizedStart = state.bMarks[startLine] ?? 0;
  const normalizedEnd = next < state.lineMax
    ? (state.bMarks[next] ?? state.src.length)
    : state.src.length;
  const start = originalOffset(current, normalizedStart);
  const end = originalOffset(current, normalizedEnd);

  if (current.cards.length >= DIL_LIMITS.maxCards) {
    current.overflowStart = start;
    state.line = endLine;
    return true;
  }

  const normalizedText = state.src.slice(normalizedStart, normalizedEnd);
  const source = current.source.slice(start, end);
  const budget = current.budget;
  budget.cards += 1;
  const result = parseDilCard(normalizedText, budget);
  const index = current.cards.length;
  current.cards.push({ start, end, boundary, source, result });

  state.line = next;
  const token = state.push('dil_card', 'div', 0);
  token.map = [startLine, next];
  token.meta = { index };
  return true;
}

function createDilMarkdown() {
  const md = createMarkdownIt();
  md.block.ruler.before('paragraph', 'dil_card', dilBlockRule);
  // Карточки не попадают в Markdown-диапазоны; правило нужно только чтобы
  // случайный общий рендер не выдал их содержимое как HTML.
  md.renderer.rules.dil_card = () => '';
  return md;
}

// Отдельный экземпляр: общий `sharedMarkdown` не получает правил DIL.
const dilMarkdown = createDilMarkdown();

function markdownPart(source: string, final: boolean, html: string): DilDocument {
  return {
    source,
    final,
    parts: [{ kind: 'markdown', start: 0, end: source.length, html }]
  };
}

function escapeSource(text: string): string {
  return text.replace(/[&<>"']/g, character => {
    switch (character) {
      case '&':
        return '&amp;';
      case '<':
        return '&lt;';
      case '>':
        return '&gt;';
      case '"':
        return '&quot;';
      default:
        return '&#39;';
    }
  });
}

function cardPart(region: DilCardRegion, final: boolean): DilPart {
  if (region.result.status === 'card') {
    if (!final && !region.boundary) {
      return {
        kind: 'pending',
        start: region.start,
        end: region.end,
        html: escapeSource(region.source),
        reason: 'incomplete'
      };
    }
    return {
      kind: 'card',
      start: region.start,
      end: region.end,
      card: region.result.card
    };
  }
  if (!final && !region.boundary && region.result.truncated) {
    return {
      kind: 'pending',
      start: region.start,
      end: region.end,
      html: escapeSource(region.source),
      reason: 'incomplete'
    };
  }
  return {
    kind: 'literal',
    start: region.start,
    end: region.end,
    html: escapeSource(region.source),
    reason: region.result.reason
  };
}

function renderRange(tokens: Token[], start: number, end: number, env: DilEnv): string {
  if (start >= end) return '';
  const html = dilMarkdown.renderer.render(tokens.slice(start, end), dilMarkdown.options, env);
  return sanitizeRendered(html, 'markdown');
}

function buildParts(source: string, tokens: Token[], env: DilEnv): DilPart[] {
  const parts: DilPart[] = [];
  let cursor = 0;
  let tokenStart = 0;

  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index]!;
    if (token.type !== 'dil_card') continue;
    const cardIndex = token.meta?.index;
    const region = typeof cardIndex === 'number' ? env.cards[cardIndex] : undefined;
    if (!region) continue;

    if (region.start > cursor) {
      parts.push({
        kind: 'markdown',
        start: cursor,
        end: region.start,
        html: renderRange(tokens, tokenStart, index, env)
      });
    }
    parts.push(cardPart(region, env.final));
    cursor = region.end;
    tokenStart = index + 1;
  }

  if (env.overflowStart !== null) {
    if (env.overflowStart > cursor) {
      parts.push({
        kind: 'markdown',
        start: cursor,
        end: env.overflowStart,
        html: renderRange(tokens, tokenStart, tokens.length, env)
      });
    }
    parts.push({
      kind: 'literal',
      start: env.overflowStart,
      end: source.length,
      html: escapeSource(source.slice(env.overflowStart)),
      reason: 'too-many-cards'
    });
  } else if (cursor < source.length) {
    parts.push({
      kind: 'markdown',
      start: cursor,
      end: source.length,
      html: renderRange(tokens, tokenStart, tokens.length, env)
    });
  }

  return parts;
}

function buildDocument(source: string, final: boolean): { document: DilDocument; hasDil: boolean } {
  if (!source) {
    return { document: markdownPart(source, final, ''), hasDil: false };
  }
  // Длина в UTF-16 не больше длины UTF-8, поэтому огромный хвост отсекается
  // до распределения буфера кодировщика и до поиска кандидатов.
  if (source.length > DIL_LIMITS.maxSourceBytes) {
    return { document: markdownPart(source, final, sharedMarkdown.render(source)), hasDil: false };
  }
  if (!hasDilCandidate(source)) {
    return { document: markdownPart(source, final, sharedMarkdown.render(source)), hasDil: false };
  }
  if (utf8Bytes(source) > DIL_LIMITS.maxSourceBytes) {
    return { document: markdownPart(source, final, sharedMarkdown.render(source)), hasDil: false };
  }

  const env: DilEnv = {
    dil: true,
    final,
    source,
    map: buildOffsetMap(source),
    cards: [],
    budget: { cards: 0, nodes: 0, fields: 0, points: 0 },
    overflowStart: null
  };
  const tokens = dilMarkdown.parse(source, env);
  if (env.cards.length === 0 && env.overflowStart === null) {
    return {
      document: markdownPart(
        source,
        final,
        sanitizeRendered(dilMarkdown.renderer.render(tokens, dilMarkdown.options, env), 'markdown')
      ),
      hasDil: false
    };
  }
  return {
    document: { source, final, parts: buildParts(source, tokens, env) },
    hasDil: true
  };
}

// Отдельный экземпляр для проверки абзаца: общий `sharedMarkdown` умеет только рендер.
const paragraphMarkdown = createMarkdownIt();

/**
 * Строка `line` (с нуля) — отдельный абзац верхнего уровня, а не цитата, список,
 * код и не содержимое карточки DIL. Проверка нужна подсказке следующего сообщения:
 * служебная строка не должна прятаться в разметке, которую лента толкует иначе.
 */
export function standaloneTopLevelParagraph(source: string, line: number): boolean {
  if (!Number.isInteger(line) || line < 0) return false;
  let start = 0;
  for (let index = 0; index < line; index += 1) {
    const next = source.indexOf('\n', start);
    if (next < 0) return false;
    start = next + 1;
  }
  const breakAt = source.indexOf('\n', start);
  const end = breakAt < 0 ? source.length : breakAt;
  // Карточка DIL забирает строки до пустой: маркер внутри неё — не обычный абзац.
  if (hasDilCandidate(source)) {
    const { document, hasDil } = buildDocument(source, true);
    if (hasDil) {
      const part = document.parts.find((item) => start >= item.start && end <= item.end);
      if (!part || part.kind !== 'markdown') return false;
    }
  }
  // Настоящий разбор Markdown: абзац ровно на этой строке и последним блоком.
  const tokens = paragraphMarkdown.parse(source, {});
  const open = tokens.findIndex(
    (token) => token.type === 'paragraph_open' && token.level === 0 && token.map?.[0] === line && token.map?.[1] === line + 1
  );
  if (open < 0) return false;
  const inline = tokens[open + 1];
  const close = tokens[open + 2];
  if (inline?.type !== 'inline' || close?.type !== 'paragraph_close') return false;
  if (inline.content !== source.slice(start, end)) return false;
  // После закрытия абзаца не остаётся ни одного блочного токена.
  return !tokens.slice(open + 3).some((token) => !['inline', 'text'].includes(token.type));
}

/**
 * Разбирает ответ в устойчивые участки. Обычный Markdown без DIL получает
 * ровно один участок, а `tryDilDocument` на нём возвращает null.
 */
export function parseDilDocument(source: string, final: boolean): DilDocument {
  return buildDocument(source, final).document;
}

/** Быстрый путь для ленты: null без разбора, если в тексте нет даже намёка на DIL. */
export function tryDilDocument(source: string, final: boolean): DilDocument | null {
  if (!source) return null;
  if (source.length > DIL_LIMITS.maxSourceBytes) return null;
  if (!hasDilCandidate(source)) return null;
  if (utf8Bytes(source) > DIL_LIMITS.maxSourceBytes) return null;
  const result = buildDocument(source, final);
  return result.hasDil ? result.document : null;
}
