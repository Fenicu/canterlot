// Поиск по истории сессий: запрос, находки и переход в сессию. Ответ хаба: `session_tools/search.rs`.
import { fmt } from '#lib/format/ru.js';
import { bool, isObject, list, num, parseJson, str, type Json, type JsonObject } from '../json';
import { hubError, say } from '../copy';
import type { CardCall, CardLogic, StateWord } from '../types';

export interface HistoryHit {
  sessionId: string;
  title: string;
  createdAt: number | null;
  snippet: string;
  archived: boolean;
}

export interface HistoryData {
  query: string;
  hits: HistoryHit[];
  /** Сколько всего совпадений у хаба: находок в окне может быть меньше. */
  total: number | null;
  /** Совпадений больше, чем хаб перечислил в этой странице. */
  capped: boolean;
  error: string;
}

function moment(value: unknown): number | null {
  const ts = typeof value === 'string' ? Date.parse(value) : Number.NaN;
  return Number.isFinite(ts) ? ts : null;
}

function hitOf(value: unknown, call: CardCall): HistoryHit | null {
  if (!isObject(value as Json)) return null;
  const item = value as JsonObject;
  const sessionId = str(item.session_id);
  const title = str(item.session_title) || call.session(sessionId)?.title || (sessionId ? `сессия ${sessionId.slice(0, 8)}` : '');
  if (!title && !str(item.snippet)) return null;
  return {
    sessionId,
    title,
    createdAt: moment(item.created_at),
    snippet: str(item.snippet).replace(/\*\*/g, ''),
    archived: bool(item.archived) === true
  };
}

/** Конверт поиска: список находок и счётчики хаба; случайный JSON из текста им не притворится. */
function searchAnswer(value: Json | undefined): JsonObject | null {
  return isObject(value) && Array.isArray(value.hits) && 'total_capped' in value ? value : null;
}

/**
 * Ответ хаба: подсказка с совпадениями, пустая строка и компактный JSON последним. Границу задаёт
 * последняя пустая строка, поэтому скобки и поддельные находки из текста сессии не могут стать
 * ответом. Оборванный, неполный или чужой хвост — не ответ: ранние совпадения не восстанавливаем.
 * Целый JSON без подсказки — старая запись или другой харнесс: его читаем как прежде.
 */
function answerOf(call: CardCall): JsonObject | null {
  const raw = call.output.trim();
  if (!raw) return null;
  if (raw.startsWith('{')) return searchAnswer(call.answer);
  const boundary = raw.lastIndexOf('\n\n');
  if (boundary < 0) return null;
  const tail = raw.slice(boundary + 2).trim();
  if (!tail.startsWith('{')) return null;
  const parsed = parseJson(tail);
  if (parsed.partial || parsed.value === undefined) return null;
  return searchAnswer(parsed.value);
}

export const historySearch: CardLogic<HistoryData> = {
  label: 'История',
  parse(call) {
    const query = str(call.input.query).trim() || call.argument;
    if (call.state === 'error') return { query, hits: [], total: null, capped: false, error: hubError(call.output) || 'ошибка' };
    if (call.state === 'running' || !call.output) return { query, hits: [], total: null, capped: false, error: '' };
    const answer = answerOf(call);
    if (!answer) return null;
    const hits = list(answer.hits).map((item) => hitOf(item, call)).filter((hit): hit is HistoryHit => hit !== null);
    return {
      query,
      hits,
      total: num(answer.total) ?? hits.length,
      capped: answer.total_capped === true,
      error: ''
    };
  },
  summary(call, data) {
    if (data.error) return 'Поиск по истории не удался';
    const head = call.state === 'done' ? say(call.voice, 'Искала в истории', 'Поиск в истории') : 'Поиск в истории';
    return data.query ? `${head}: «${data.query}»` : head;
  },
  word: (call, data) => historyWord(call, data)
};

/** Итог справа: сколько нашлось. Пусто — «ничего», а не ноль. */
export function historyWord(call: CardCall, data: HistoryData): StateWord | null {
  if (call.state === 'error') return { word: 'ошибка', tone: 'danger' };
  if (call.state === 'running' || !call.output) return { word: 'идёт', tone: 'accent', live: true };
  const found = data.hits.length;
  const latest = data.total ?? found;
  if (data.capped && latest > found) return { word: `первые ${found} из ${latest}`, tone: 'muted' };
  return { word: found === 0 ? 'ничего' : `${found} ${fmt.plural(found, ['находка', 'находки', 'находок'])}`, tone: 'muted' };
}
