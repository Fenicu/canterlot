// MCP-сервер GitLab: запуски и задания CI, ветки, теги, проекты, поиск и запросы на слияние.
import { fmt } from '#lib/format/ru.js';
import { isObject, jsonItems, jsonObjectIn, jsonSequence, num, obj, str, type Json, type JsonObject } from '../json';
import { clip, hubError, type Tone } from '../copy';
import { CI_WORD, ciDuration, ciStatus, type CiStatus } from './forgejo';
import type { CardLogic } from '../types';

export type GitlabKind = 'pipelines' | 'pipeline' | 'jobs' | 'job' | 'branches' | 'tags' | 'projects' | 'search' | 'merge_requests' | 'merge_request' | 'file' | 'version' | 'other';

export interface GitlabRow {
  name: string;
  /** Номер запуска или запроса с решёткой или восклицательным знаком. */
  number: string;
  /** Слово состояния: у запусков и заданий — CI, у запросов — своё. */
  word: string;
  tone: Tone;
  ref: string;
  stage: string;
  took: string;
  url: string;
}

export interface GitlabData {
  kind: GitlabKind;
  op: string;
  /** Проект из входа: путь `group/proj` или его числовой id. */
  project: string;
  query: string;
  path: string;
  version: string;
  rows: GitlabRow[];
  total: number | null;
  error: string;
}

/** GitLab зовёт отменённый запуск `canceled`, а задание в очереди — `created` или `manual`. */
const STATUS: Record<string, CiStatus> = {
  canceled: 'cancelled',
  created: 'waiting',
  manual: 'waiting',
  scheduled: 'waiting',
  preparing: 'waiting',
  waiting_for_resource: 'waiting'
};

const MR_STATE: Record<string, { word: string; tone: Tone }> = {
  opened: { word: 'открыт', tone: 'accent' },
  merged: { word: 'слит', tone: 'success' },
  closed: { word: 'закрыт', tone: 'muted' },
  locked: { word: 'заблокирован', tone: 'warning' },
  draft: { word: 'черновик', tone: 'muted' }
};

function stateWord(value: Json | undefined): { word: string; tone: Tone } {
  const raw = str(value).trim();
  const lower = raw.toLowerCase();
  // Только собственные ключи: статус от внешнего ответа не должен читать прототип.
  const mapped = Object.hasOwn(STATUS, lower) ? STATUS[lower] : raw;
  const status = ciStatus(mapped);
  const known = typeof status === 'string' && Object.hasOwn(CI_WORD, status) ? CI_WORD[status] : undefined;
  return { word: known?.word || raw, tone: known?.tone ?? 'muted' };
}

function mrWord(value: Json | undefined): { word: string; tone: Tone } {
  const raw = str(value).trim().toLowerCase();
  return (Object.hasOwn(MR_STATE, raw) ? MR_STATE[raw] : undefined) ?? { word: raw, tone: 'muted' };
}

/** Адрес страницы GitLab: только http(s), всё остальное остаётся текстом строки. */
function urlOf(row: JsonObject): string {
  const url = str(row.web_url) || str(row.html_url) || str(row.url);
  return /^https?:\/\//.test(url) ? url : '';
}

function cleanRef(value: Json | undefined): string {
  return str(value).replace(/^refs\/(?:heads|tags)\//, '');
}

function pipelineRow(row: JsonObject): GitlabRow {
  const id = num(row.id) ?? num(row.iid);
  const status = stateWord(row.status);
  return {
    name: str(row.name) || 'запуск',
    number: id !== null ? `#${id}` : '',
    ...status,
    ref: cleanRef(row.ref),
    stage: '',
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function jobRow(row: JsonObject): GitlabRow {
  const id = num(row.id);
  return {
    name: str(row.name) || 'задание',
    number: id !== null ? `#${id}` : '',
    ...stateWord(row.status),
    ref: '',
    stage: str(row.stage),
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function branchRow(row: JsonObject): GitlabRow {
  const commit = obj(row.commit);
  return {
    name: str(row.name) || str(row.default_branch),
    number: '',
    word: '',
    tone: 'muted',
    ref: str(commit.short_id) || str(commit.id).slice(0, 8),
    stage: '',
    took: '',
    url: urlOf(row)
  };
}

function projectRow(row: JsonObject): GitlabRow {
  const path = str(row.path_with_namespace) || str(row.path);
  const name = str(row.name) || path || str(row.path);
  return {
    name,
    number: '',
    word: '',
    tone: 'muted',
    ref: path && path !== name ? path : '',
    stage: '',
    took: '',
    url: urlOf(row)
  };
}

function searchRow(row: JsonObject): GitlabRow {
  const path = str(row.path) || str(row.filename);
  return {
    name: str(row.title) || str(row.name) || path || 'находка',
    number: '',
    word: '',
    tone: 'muted',
    ref: path,
    stage: '',
    took: '',
    url: urlOf(row)
  };
}

function fileRow(row: JsonObject): GitlabRow {
  const path = str(row.file_path) || str(row.path) || str(row.name);
  return {
    name: path || 'файл',
    number: '',
    word: '',
    tone: 'muted',
    ref: '',
    stage: '',
    took: '',
    url: urlOf(row)
  };
}

function mergeRow(row: JsonObject): GitlabRow {
  const iid = num(row.iid);
  const source = cleanRef(row.source_branch);
  const target = cleanRef(row.target_branch);
  return {
    name: str(row.title) || 'запрос',
    number: iid !== null ? `!${iid}` : '',
    ...mrWord(row.state),
    ref: source && target ? `${source} → ${target}` : source || target,
    stage: '',
    took: '',
    url: urlOf(row)
  };
}

function kindOf(op: string): GitlabKind {
  switch (op) {
    case 'list_pipelines':
      return 'pipelines';
    case 'get_pipeline':
    case 'save_pipeline':
      return 'pipeline';
    case 'list_jobs':
    case 'get_pipeline_jobs':
      return 'jobs';
    case 'get_job':
      return 'job';
    case 'list_branches':
      return 'branches';
    case 'list_tags':
      return 'tags';
    case 'list_projects':
      return 'projects';
    case 'search':
      return 'search';
    case 'list_merge_requests':
      return 'merge_requests';
    case 'get_merge_request':
      return 'merge_request';
    case 'get_repository_file':
      return 'file';
    case 'get_mcp_server_version':
      return 'version';
    default:
      return 'other';
  }
}

function listKeys(kind: GitlabKind): string[] {
  switch (kind) {
    case 'pipelines':
      return ['pipelines', 'data'];
    case 'jobs':
      return ['jobs', 'data'];
    case 'branches':
      return ['branches', 'data'];
    case 'tags':
      return ['tags', 'data'];
    case 'projects':
      return ['projects', 'data'];
    case 'merge_requests':
      return ['merge_requests', 'data'];
    case 'search':
      return ['results', 'items', 'data'];
    default:
      return ['data'];
  }
}

/** Объект одной записи: сам ответ или вложенный под своим именем. */
function single(value: Json | undefined): JsonObject | null {
  if (!isObject(value)) return null;
  for (const key of ['pipeline', 'job', 'branch', 'tag', 'project', 'merge_request', 'file', 'result', 'data']) {
    if (isObject(value[key])) return value[key];
  }
  return value;
}

const ROW: Record<GitlabKind, (row: JsonObject) => GitlabRow> = {
  pipelines: pipelineRow,
  pipeline: pipelineRow,
  jobs: jobRow,
  job: jobRow,
  branches: branchRow,
  tags: branchRow,
  projects: projectRow,
  search: searchRow,
  merge_requests: mergeRow,
  merge_request: mergeRow,
  file: fileRow,
  version: projectRow,
  other: projectRow
};

/**
 * Операции, где поле `id` — это проект. У `get_pipeline`/`get_job` по схеме `id` — строка
 * проекта, а рядом лежит числовой id сущности: пространства имён независимы, поэтому
 * совпадение значений — не повод отказываться от проекта. Без id сущности или при
 * числовом `id` у этих операций проект не угадываем; у остальных операций `id` —
 * пользователь или сама сущность.
 */
const PROJECT_ID_OPS = new Set(['list_pipelines', 'list_branches', 'list_pipeline_schedules', 'fork_repository']);

function hasEntityId(value: Json | undefined): boolean {
  return (typeof value === 'number' && Number.isFinite(value)) || (typeof value === 'string' && value.trim() !== '');
}

function projectOf(input: JsonObject, row: JsonObject | null, op: string): string {
  const named =
    scalar(input.project) ||
    scalar(input.project_path) ||
    scalar(input.projectPath) ||
    scalar(input.project_id) ||
    scalar(input.projectId) ||
    scalar(input.group);
  if (named) return named;
  const ownId = scalar(input.id);
  if (ownId && PROJECT_ID_OPS.has(op)) return ownId;
  const entity = op === 'get_pipeline' ? input.pipeline_id : op === 'get_job' ? input.job_id : undefined;
  if (entity !== undefined && hasEntityId(entity) && typeof input.id === 'string' && input.id.trim()) return input.id.trim();
  return str(row?.path_with_namespace) || scalar(row?.project_id);
}

/** Строка из поля JSON: GitLab принимает и путь проекта, и его числовой id. */
function scalar(value: Json | undefined): string {
  if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  return str(value);
}

export const gitlab: CardLogic<GitlabData> = {
  label: 'GitLab',
  parse(call) {
    const op = call.id.slice('gitlab.'.length);
    const kind = kindOf(op);
    const input = call.input;
    const data: GitlabData = {
      kind,
      op,
      project: projectOf(input, null, op),
      query: str(input.query) || str(input.search) || str(input.search_term),
      path: str(input.file_path) || str(input.path) || str(input.page_path),
      version: '',
      rows: [],
      total: null,
      error: call.state === 'error' ? hubError(call.output) : ''
    };
    if (data.error) return data;
    if (call.state === 'running' || !call.output) return data;
    if (kind === 'version') {
      const answer = call.answer ?? jsonObjectIn(call.output);
      const version = str(answer?.version) || str(answer?.current_version) || call.output.split('\n').find((line) => line.trim())?.trim() || '';
      if (!version) return null;
      data.version = version;
      return data;
    }
    const values = jsonSequence(call.output);
    if (values.length === 0) return null;
    const answer = call.answer ?? jsonObjectIn(call.output);
    if (kind === 'other') return data;
    if (kind === 'pipelines' || kind === 'jobs' || kind === 'branches' || kind === 'tags' || kind === 'projects' || kind === 'search' || kind === 'merge_requests') {
      const items = jsonItems(call.output, listKeys(kind));
      data.rows = items.map(ROW[kind]);
      data.total = num(answer?.total) ?? num(answer?.total_count) ?? data.rows.length;
      return data;
    }
    const main = single(answer);
    if (!main) {
      // Ответ-массив у одиночного инструмента тоже читается: GitLab иногда отдаёт список из одной записи.
      const items = jsonItems(call.output, listKeys(kind));
      if (items.length === 0) return null;
      data.rows = items.slice(0, 5).map(ROW[kind]);
      data.total = data.rows.length;
      return data;
    }
    const row = ROW[kind](main);
    data.rows = [row];
    data.project = data.project || projectOf(input, main, op);
    data.path = data.path || str(main.file_path) || str(main.path);
    data.total = 1;
    return data;
  },
  summary(_call, data) {
    if (data.kind === 'other') {
      const op = data.op.replace(/_/g, ' ');
      return `GitLab${data.project ? ` ${data.project}` : ''} · ${op}`;
    }
    if (data.kind === 'version') return data.version ? `GitLab · версия ${clip(data.version, 40)}` : 'GitLab · версия';
    const where = data.project ? ` ${data.project}` : '';
    const rows = data.rows;
    if (data.kind === 'pipelines' || data.kind === 'jobs') {
      const head = data.kind === 'pipelines' ? `GitLab${where} · запуски` : `GitLab${where} · задания`;
      if (data.total === null) return head;
      const failed = rows.filter((row) => row.word === CI_WORD.failure.word).length;
      const running = rows.filter((row) => row.word === CI_WORD.running.word).length;
      const parts = [`${head}: ${data.total}`];
      if (failed > 0) parts.push(`${failed} ${fmt.plural(failed, ['сбой', 'сбоя', 'сбоев'])}`);
      if (running > 0) parts.push(`${running} ${running === 1 ? 'идёт' : 'идут'}`);
      return parts.join(' · ');
    }
    if (data.kind === 'pipeline') {
      const row = rows[0];
      return `GitLab${where} · запуск${row?.number ? ` ${row.number}` : ''}${row?.word ? `: ${row.word}` : ''}`;
    }
    if (data.kind === 'job') {
      const row = rows[0];
      const stage = row?.stage ? `, стадия ${row.stage}` : '';
      return `GitLab${where} · задание ${row?.name ?? ''}${stage}${row?.word ? `: ${row.word}` : ''}`;
    }
    if (data.kind === 'merge_requests') {
      const head = `GitLab${where} · запросы на слияние`;
      return data.total !== null ? `${head}: ${data.total}` : head;
    }
    if (data.kind === 'merge_request') {
      const row = rows[0];
      return `GitLab${where} · запрос${row?.number ? ` ${row.number}` : ''}${row?.word ? `: ${row.word}` : ''}`;
    }
    if (data.kind === 'branches' || data.kind === 'tags') {
      const head = data.kind === 'branches' ? `GitLab${where} · ветки` : `GitLab${where} · теги`;
      return data.total !== null ? `${head}: ${data.total}` : head;
    }
    if (data.kind === 'projects') {
      return data.total !== null ? `GitLab · проекты: ${data.total}` : 'GitLab · проекты';
    }
    if (data.kind === 'search') {
      const head = data.query ? `GitLab${where} · поиск «${clip(data.query, 60)}»` : `GitLab${where} · поиск`;
      return data.total !== null ? `${head}: ${data.total}` : head;
    }
    return `GitLab${where} · файл${data.path ? ` ${data.path}` : ''}`;
  }
};
