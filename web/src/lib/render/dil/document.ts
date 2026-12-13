import type { StateBlock } from 'markdown-it';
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
  readonly marker: string;
  readonly final: boolean;
  readonly source: string;
  readonly map: readonly number[];
  readonly cards: DilCardRegion[];
  readonly budget: DilBudget;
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
  const normalizedText = state.src.slice(normalizedStart, normalizedEnd);
  const source = current.source.slice(start, end);
  const budget = current.budget;
  budget.cards += 1;
  const result = parseDilCard(normalizedText, budget);

  const index = current.cards.length;
  current.cards.push({
    start,
    end,
    boundary,
    source,
    result
  });

  state.line = next;
  const token = state.push('dil_card', 'div', 0);
  token.map = [startLine, next];
  token.meta = { index };
  return true;
}

function createDilMarkdown() {
  const md = createMarkdownIt();
  md.block.ruler.before('paragraph', 'dil_card', dilBlockRule);
  md.renderer.rules.dil_card = (tokens, index, _options, env) => {
    const current = env as Partial<DilEnv>;
    const tokenIndex = tokens[index]?.meta?.index;
    const marker = current.marker;
    if (typeof marker !== 'string' || typeof tokenIndex !== 'number') return '';
    return `${marker}${tokenIndex}~\n`;
  };
  return md;
}

// Отдельный экземпляр: общий `sharedMarkdown` не получает правил DIL.
const dilMarkdown = createDilMarkdown();

function chooseMarker(source: string): string {
  let marker = 'DILPART_';
  while (source.includes(marker)) marker += '_';
  return marker;
}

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

function splitMarkdown(raw: string, env: DilEnv): string[] {
  const fragments: string[] = [];
  let rest = raw;
  for (let index = 0; index < env.cards.length; index += 1) {
    const marker = `${env.marker}${index}~`;
    const at = rest.indexOf(marker);
    if (at < 0) {
      fragments.push(rest);
      rest = '';
      continue;
    }
    fragments.push(rest.slice(0, at));
    rest = rest.slice(at + marker.length);
  }
  fragments.push(rest);
  return fragments;
}

function buildParts(source: string, raw: string, env: DilEnv): DilPart[] {
  const fragments = splitMarkdown(raw, env);
  const parts: DilPart[] = [];
  let cursor = 0;
  let fragment = 0;

  for (const region of env.cards) {
    if (region.start > cursor) {
      parts.push({
        kind: 'markdown',
        start: cursor,
        end: region.start,
        html: sanitizeRendered(fragments[fragment] ?? '', 'markdown')
      });
      fragment += 1;
    } else {
      // Перед маркером карточки не было Markdown-вывода.
      fragment += 1;
    }
    parts.push(cardPart(region, env.final));
    cursor = region.end;
  }

  if (cursor < source.length) {
    parts.push({
      kind: 'markdown',
      start: cursor,
      end: source.length,
      html: sanitizeRendered(fragments[fragment] ?? '', 'markdown')
    });
  }
  return parts;
}

function buildDocument(source: string, final: boolean): { document: DilDocument; hasDil: boolean } {
  if (!source) {
    return { document: markdownPart(source, final, ''), hasDil: false };
  }
  if (!hasDilCandidate(source) || utf8Bytes(source) > DIL_LIMITS.maxSourceBytes) {
    return { document: markdownPart(source, final, sharedMarkdown.render(source)), hasDil: false };
  }

  const env: DilEnv = {
    dil: true,
    marker: chooseMarker(source),
    final,
    source,
    map: buildOffsetMap(source),
    cards: [],
    budget: { cards: 0, nodes: 0, fields: 0, points: 0 }
  };
  const raw = dilMarkdown.render(source, env);
  if (env.cards.length === 0) {
    return {
      document: markdownPart(source, final, sanitizeRendered(raw, 'markdown')),
      hasDil: false
    };
  }
  return {
    document: { source, final, parts: buildParts(source, raw, env) },
    hasDil: true
  };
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
  if (!source || !hasDilCandidate(source)) return null;
  if (utf8Bytes(source) > DIL_LIMITS.maxSourceBytes) return null;
  const result = buildDocument(source, final);
  return result.hasDil ? result.document : null;
}
