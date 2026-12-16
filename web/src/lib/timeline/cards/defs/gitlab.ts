// MCP-сервер GitLab: запуски и задания CI, ветки, теги, проекты, поиск и запросы на слияние.
import { fmt } from '#lib/format/ru.js';
import { bool, isObject, jsonItems, jsonObjectIn, jsonSequence, num, obj, str, type Json, type JsonObject } from '../json';
import { clip, hubError, type Tone } from '../copy';
import { CI_WORD, ciDuration, ciStatus, type CiStatus } from './forgejo';
import { declaredReceipt, hasDroppedItems, listReceipt, parsePipelineStages, PIPELINE_WORD, stageOutcome, type PipelineAdapter, type PipelineCategory, type PipelineJobCore, type PipelineStageView } from '../pipeline';
import { resultIncomplete } from '../receipt';
import { safeHttpUrl } from '../safeUrl';
import { cleanDetail, diffCounts, emptyChanges, parseChangesCount, type ChangesSummary } from '../changes';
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

export interface GitlabMergeDetail {
  source: string;
  target: string;
  stateWord: string;
  stateTone: Tone;
  draft: boolean;
  mergeStatus: string;
  mergeWord: string;
  mergeTone: Tone;
  changes: ChangesSummary;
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
  /** Стадии и задания одного запуска; у списка независимых запусков пусто. */
  stages: PipelineStageView[];
  /** Подробности одного запроса на слияние. */
  merge: GitlabMergeDetail | null;
  /** Список показан не целиком или общий счёт противоречив. */
  partial: boolean;
  shown: number;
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

const MERGE_STATUS: Record<string, { word: string; tone: Tone }> = {
  can_be_merged: { word: 'можно слить', tone: 'success' },
  mergeable: { word: 'можно слить', tone: 'success' },
  cannot_be_merged: { word: 'нельзя слить', tone: 'danger' },
  conflict: { word: 'нельзя слить', tone: 'danger' },
  need_rebase: { word: 'нельзя слить', tone: 'danger' },
  ci_must_pass: { word: 'ждёт CI', tone: 'warning' },
  ci_still_running: { word: 'CI идёт', tone: 'accent' },
  not_approved: { word: 'нет одобрения', tone: 'warning' },
  draft_status: { word: 'черновик', tone: 'muted' },
  not_open: { word: 'не открыт', tone: 'muted' },
  checking: { word: 'проверяется', tone: 'accent' },
  preparing: { word: 'готовится', tone: 'accent' },
  unchecked: { word: 'не проверено', tone: 'muted' }
};

const PIPELINE_CATEGORY: Record<string, PipelineCategory> = {
  success: 'success',
  succeeded: 'success',
  failed: 'failure',
  failure: 'failure',
  error: 'failure',
  running: 'running',
  in_progress: 'running',
  created: 'waiting',
  waiting_for_resource: 'waiting',
  preparing: 'waiting',
  pending: 'waiting',
  manual: 'waiting',
  scheduled: 'waiting',
  waiting: 'waiting',
  queued: 'waiting',
  canceled: 'cancelled',
  cancelled: 'cancelled',
  skipped: 'skipped'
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

function mergeWord(row: JsonObject): { word: string; tone: Tone } {
  const raw = str(row.state).trim().toLowerCase();
  const draft = bool(row.draft) === true || bool(row.work_in_progress) === true || raw === 'draft';
  if (draft && (raw === 'opened' || raw === 'open' || raw === '' || raw === 'draft')) return { word: 'черновик', tone: 'muted' };
  return mrWord(row.state);
}

function mergeStatusWord(raw: string): { word: string; tone: Tone } {
  const value = raw.trim().toLowerCase();
  if (!value) return { word: '', tone: 'muted' };
  if (Object.hasOwn(MERGE_STATUS, value)) return MERGE_STATUS[value]!;
  return { word: cleanDetail(raw, 40), tone: 'muted' };
}

function pipelineCategory(value: Json | undefined): PipelineCategory {
  const lower = str(value).trim().toLowerCase();
  return Object.hasOwn(PIPELINE_CATEGORY, lower) ? PIPELINE_CATEGORY[lower]! : 'unknown';
}

/** Адрес страницы GitLab: только безопасный http(s) без userinfo, query и fragment. */
function urlOf(row: JsonObject): string {
  return safeHttpUrl(str(row.web_url) || str(row.html_url) || str(row.url));
}

function cleanRef(value: Json | undefined): string {
  return cleanDetail(str(value).replace(/^refs\/(?:heads|tags)\//, ''), 80);
}

function pipelineJob(row: JsonObject): PipelineJobCore {
  const id = num(row.id);
  const status = pipelineCategory(row.status);
  const state = stateWord(row.status);
  const info = status === 'unknown' ? { word: rawSafe(row.status) ? state.word : '', tone: state.tone } : PIPELINE_WORD[status];
  return {
    id: id !== null ? String(id) : str(row.id),
    name: cleanDetail(str(row.name) || 'задание', 120),
    number: id !== null ? `#${id}` : '',
    status,
    raw: cleanDetail(str(row.status), 40),
    word: info.word,
    tone: info.tone,
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function rawSafe(value: Json | undefined): string {
  return str(value).trim();
}

function stageCategory(raw: string): PipelineCategory | null {
  const lower = raw.trim().toLowerCase();
  if (!lower) return null;
  return Object.hasOwn(PIPELINE_CATEGORY, lower) ? PIPELINE_CATEGORY[lower]! : null;
}

const PIPELINE_ADAPTER: PipelineAdapter = {
  stageOf: (row) => str(row.stage),
  job: (row) => pipelineJob(row),
  stageMeta: (row) => {
    const took = ciDuration(row);
    const url = urlOf(row);
    return took || url ? { ...(took ? { took } : {}), ...(url ? { url } : {}) } : {};
  },
  stageStatus: (row) => stageOutcome(str(row.status), str(row.conclusion), stageCategory)
};

function shouldGroupJobs(op: string, items: JsonObject[]): boolean {
  if (items.length === 0) return false;
  if (op === 'get_pipeline_jobs') return true;
  const ids = items.map((item) => {
    const pipeline = obj(item.pipeline);
    const id = num(pipeline.id) ?? num(item.pipeline_id);
    return id !== null ? String(id) : '';
  });
  return ids.every((id) => id !== '') && new Set(ids).size === 1;
}

function numberOrNull(value: Json | undefined): number | null {
  const valueNum = num(value);
  return valueNum !== null && valueNum >= 0 ? Math.trunc(valueNum) : null;
}

function parseMergeChanges(row: JsonObject, incomplete = false): ChangesSummary {
  const changes = Array.isArray(row.changes) ? row.changes.filter(isObject) : [];
  const count = parseChangesCount(row.changes_count ?? row.changed_files ?? row.files_changed);
  const stats = obj(row.stats ?? row.diff_stats);
  const explicitAdd = numberOrNull(row.additions) ?? numberOrNull(row.additions_count) ?? numberOrNull(stats.additions);
  const explicitDel = numberOrNull(row.deletions) ?? numberOrNull(row.deletions_count) ?? numberOrNull(stats.deletions);
  let additions = explicitAdd;
  let deletions = explicitDel;
  let statsPartial = false;
  let diffAdd = 0;
  let diffDel = 0;
  let withDiff = 0;
  for (const change of changes) {
    const diff = str(change.diff);
    if (!diff) continue;
    withDiff += 1;
    const counts = diffCounts(diff);
    diffAdd += counts.additions;
    diffDel += counts.deletions;
    if (counts.partial) statsPartial = true;
  }
  if (changes.length > 0 && (additions === null || deletions === null)) {
    if (withDiff === changes.length) {
      if (additions === null) additions = diffAdd;
      if (deletions === null) deletions = diffDel;
    } else if (withDiff > 0) {
      if (additions === null) additions = diffAdd;
      if (deletions === null) deletions = diffDel;
      statsPartial = true;
    } else {
      statsPartial = true;
    }
  }
  const files = count.files ?? (changes.length > 0 ? changes.length : null);
  const shown = changes.length > 0 ? changes.length : null;
  const partial = count.plus || (count.files !== null && shown !== null && count.files > shown);
  const notes: string[] = [];
  if (incomplete) notes.push('ответ пришёл не целиком: изменения могут быть неполными');
  return { ...emptyChanges(), additions, deletions, files, filesPlus: count.plus, shown, partial, statsPartial, notes };
}

function branchOf(main: JsonObject, side: 'source' | 'target'): string {
  const direct = side === 'source' ? main.source_branch : main.target_branch;
  const nested = obj(main[side]);
  return cleanRef(direct) || cleanRef(nested.branch) || cleanRef(nested.ref);
}

function mergeDetail(main: JsonObject, incomplete = false): GitlabMergeDetail {
  const state = mrWord(main.state);
  const rawState = str(main.state).trim().toLowerCase();
  const draft = bool(main.draft) === true || bool(main.work_in_progress) === true || rawState === 'draft';
  const mergeStatus = str(main.detailed_merge_status).trim() || str(main.merge_status).trim();
  const merge = mergeStatusWord(mergeStatus);
  return {
    source: branchOf(main, 'source'),
    target: branchOf(main, 'target'),
    stateWord: state.word,
    stateTone: state.tone,
    draft,
    mergeStatus: cleanDetail(mergeStatus, 40),
    mergeWord: merge.word,
    mergeTone: merge.tone,
    changes: parseMergeChanges(main, incomplete)
  };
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
    name: cleanDetail(str(row.title), 120) || 'запрос',
    number: iid !== null ? `!${iid}` : '',
    ...mergeWord(row),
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
      error: call.state === 'error' ? hubError(call.output) : '',
      stages: [],
      merge: null,
      partial: false,
      shown: 0
    };
    if (data.error) return data;
    if (call.state === 'running' || !call.output) return data;
    const incompleteResult = resultIncomplete(call);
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
      const keys = listKeys(kind);
      const droppedItems = hasDroppedItems(call.output, keys);
      const items = jsonItems(call.output, keys);
      data.rows = items.map(ROW[kind]);
      data.shown = data.rows.length;
      const total = listReceipt(answer, data.rows.length, incompleteResult || droppedItems);
      data.total = total.total;
      data.partial = total.partial;
      if (kind === 'jobs' && shouldGroupJobs(op, items)) {
        data.stages = parsePipelineStages(PIPELINE_ADAPTER, items, undefined, {
          incomplete: incompleteResult || total.partial || droppedItems,
          total: total.total,
          partial: total.partial || droppedItems
        });
        const shownJobs = data.stages.reduce((sum, stage) => sum + stage.jobs.length, 0);
        if (shownJobs < data.rows.length) data.partial = true;
      }
      return data;
    }
    const main = single(answer);
    if (!main) {
      // Ответ-массив у одиночного инструмента тоже читается: GitLab иногда отдаёт список из одной записи.
      const items = jsonItems(call.output, listKeys(kind));
      if (items.length === 0) return null;
      data.rows = items.slice(0, 5).map(ROW[kind]);
      data.total = data.rows.length;
      data.shown = data.rows.length;
      return data;
    }
    const row = ROW[kind](main);
    data.rows = [row];
    data.project = data.project || projectOf(input, main, op);
    data.path = data.path || str(main.file_path) || str(main.path);
    data.total = 1;
    data.shown = 1;
    if (kind === 'pipeline') {
      const ownJobsRaw = Array.isArray(main.jobs) ? main.jobs : [];
      const ownJobsInvalid = main.jobs !== undefined && main.jobs !== null && !Array.isArray(main.jobs);
      const answerDeclared = declaredReceipt(answer);
      const mainDeclared = declaredReceipt(main);
      const pipelinePartial = answerDeclared.partial || mainDeclared.partial;
      data.stages = parsePipelineStages(PIPELINE_ADAPTER, ownJobsRaw, main.stages, {
        incomplete: incompleteResult || pipelinePartial || ownJobsInvalid,
        total: mainDeclared.total ?? answerDeclared.total,
        partial: pipelinePartial
      });
    }
    if (kind === 'merge_request') data.merge = mergeDetail(main, incompleteResult);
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
      const shown = data.kind === 'jobs' && data.stages.length > 0 ? data.stages.reduce((sum, stage) => sum + stage.jobs.length, 0) : rows.length;
      if (data.partial) {
        const total = data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
        return `${total} · показаны ${fmt.number(shown)}`;
      }
      if (data.total === null) return shown > 0 ? `${head} · показаны ${fmt.number(shown)}` : head;
      const failed = rows.filter((row) => row.word === CI_WORD.failure.word).length;
      const running = rows.filter((row) => row.word === CI_WORD.running.word).length;
      const parts = [`${head}: ${fmt.number(data.total)}`];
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
      if (data.partial) return `${data.total !== null ? `${head}: ${data.total}` : head} · показаны ${rows.length}`;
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
