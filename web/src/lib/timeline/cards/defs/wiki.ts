// MCP-сервер wiki: поиск страниц, чтение и правка. Одна строка на вызов и ссылка на страницу.
import { isObject, jsonItems, jsonSequence, num, str, type Json, type JsonObject } from '../json';
import { clip, hubError } from '../copy';
import type { CardCall, CardLogic } from '../types';

export type WikiKind = 'search' | 'page' | 'update' | 'other';

export interface WikiRow {
  title: string;
  path: string;
  url: string;
}

export interface WikiData {
  kind: WikiKind;
  op: string;
  query: string;
  path: string;
  rows: WikiRow[];
  total: number | null;
  error: string;
}

function urlOf(row: JsonObject): string {
  const url = str(row.url) || str(row.web_url) || str(row.html_url) || str(row.link);
  return /^https?:\/\//.test(url) ? url : '';
}

function rowOf(row: JsonObject): WikiRow {
  const path = str(row.path) || str(row.slug) || str(row.page_path) || str(row.id);
  return {
    title: str(row.title) || str(row.name) || path || 'страница',
    path,
    url: urlOf(row)
  };
}

function kindOf(op: string): WikiKind {
  if (/search/.test(op)) return 'search';
  if (/update|edit|save/.test(op)) return 'update';
  if (/get|read|page/.test(op)) return 'page';
  return 'other';
}

function single(value: Json | undefined): JsonObject | null {
  if (!isObject(value)) return null;
  for (const key of ['page', 'result', 'data']) if (isObject(value[key])) return value[key];
  return value;
}

function pathOf(call: CardCall, row: JsonObject | null): string {
  return (
    str(call.input.path) ||
    str(call.input.page_path) ||
    str(call.input.slug) ||
    str(call.input.page) ||
    str(call.input.title) ||
    str(row?.path) ||
    str(row?.slug) ||
    str(row?.page_path)
  );
}

export const wiki: CardLogic<WikiData> = {
  label: 'Вики',
  parse(call) {
    const op = call.id.slice('wiki.'.length);
    const kind = kindOf(op);
    const data: WikiData = {
      kind,
      op,
      query: str(call.input.query) || str(call.input.q) || str(call.input.search),
      path: pathOf(call, null),
      rows: [],
      total: null,
      error: call.state === 'error' ? hubError(call.output) || 'ошибка' : ''
    };
    if (data.error) return data;
    if (call.state === 'running' || !call.output) return data;
    if (jsonSequence(call.output).length === 0) return null;
    const answer = call.answer;
    if (kind === 'search') {
      const items = jsonItems(call.output, ['results', 'pages', 'items', 'data']);
      data.rows = items.map(rowOf);
      data.total = num(answer?.total) ?? data.rows.length;
      return data;
    }
    const main = single(answer);
    if (!main) return null;
    const row = rowOf(main);
    data.path = data.path || row.path;
    data.rows = [row];
    data.total = 1;
    return data;
  },
  summary(_call, data) {
    if (data.error) return `Вики: ${clip(data.error, 80)}`;
    if (data.kind === 'search') {
      const head = data.query ? `Вики · поиск «${clip(data.query, 60)}»` : 'Вики · поиск';
      const first = data.rows.find((row) => row.url);
      const tail = first ? ` · ${clip(first.title || first.path, 40)}` : '';
      return `${data.total !== null ? `${head}: ${data.total}` : head}${tail}`;
    }
    if (data.kind === 'page') return `Вики · страница${data.path ? ` ${data.path}` : ''}`;
    if (data.kind === 'update') return `Вики · правка${data.path ? ` ${data.path}` : ''}`;
    return `Вики · ${data.op.replace(/_/g, ' ')}`;
  },
  link(_call, data) {
    const row = data.rows.find((item) => item.url);
    if (!row) return null;
    // В строке стоит путь у страницы и заголовок первой находки у поиска: ссылкой становится он.
    return { text: (data.kind === 'search' ? row.title : row.path) || row.title || row.path || 'страница', href: row.url, external: true };
  }
};
