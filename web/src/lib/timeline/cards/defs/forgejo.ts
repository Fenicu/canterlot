// MCP-сервер forgejo: запуски и задания CI, запросы на слияние, файлы и разница; остальные — строкой семейства.
import { fmt } from '#lib/format/ru.js';
import { bool, isObject, jsonItems, jsonObjectIn, num, obj, str, type Json, type JsonObject } from '../json';
import { clip, hubError } from '../copy';
import type { Tone } from '../copy';
import { declaredReceipt, hasDroppedItems, listReceipt, parsePipelineStages, stageOutcome, type PipelineAdapter, type PipelineCategory, type PipelineJobCore, type PipelineStageView } from '../pipeline';
import { resultIncomplete } from '../receipt';
import { safeHttpUrl } from '../safeUrl';
import { changesText, cleanDetail, diffCounts, emptyChanges, type ChangesSummary } from '../changes';
import type { CardLogic } from '../types';

export type CiStatus = 'success' | 'failure' | 'running' | 'waiting' | 'cancelled' | 'skipped' | 'unknown';

export interface CiRow {
  name: string;
  /** Номер запуска в репозитории, с решёткой впереди. */
  number: string;
  status: CiStatus;
  /** Слово состояния, как его прислал Forgejo, если оно незнакомо. */
  raw: string;
  ref: string;
  /** Сколько шёл запуск или задание. */
  took: string;
  url: string;
  /** Готовое слово и тон для строки запроса на слияние; у CI их нет. */
  word?: string;
  tone?: Tone;
}

export type ForgejoKind = 'runs' | 'run' | 'jobs' | 'pulls' | 'pull' | 'pull_files' | 'diff' | 'other';

export interface ForgejoPullDetail {
  number: string;
  title: string;
  source: string;
  target: string;
  stateWord: string;
  stateTone: Tone;
  draft: boolean;
  mergeWord: string;
  mergeTone: Tone;
  changes: ChangesSummary;
  url: string;
}

export interface ForgejoData {
  kind: ForgejoKind;
  op: string;
  repo: string;
  runId: string;
  rows: CiRow[];
  /** Всего по ответу (`total_count`); без него — длина списка, если ответ читается целиком. */
  total: number | null;
  error: string;
  /** Стадии и задания одного запуска; у списка независимых запусков пусто. */
  stages: PipelineStageView[];
  /** Подробности запроса на слияние. */
  pull: ForgejoPullDetail | null;
  /** Изменения из списка файлов или разницы. */
  changes: ChangesSummary | null;
  /** Список показан не целиком или общий счёт противоречив. */
  partial: boolean;
  shown: number;
  pullIndex: string;
}

const STATUS: Record<string, CiStatus> = {
  success: 'success',
  succeeded: 'success',
  failure: 'failure',
  failed: 'failure',
  error: 'failure',
  running: 'running',
  in_progress: 'running',
  waiting: 'waiting',
  queued: 'waiting',
  pending: 'waiting',
  blocked: 'waiting',
  cancelled: 'cancelled',
  canceled: 'cancelled',
  skipped: 'skipped'
};

export const CI_WORD: Record<CiStatus, { word: string; tone: Tone }> = {
  success: { word: 'успех', tone: 'success' },
  failure: { word: 'сбой', tone: 'danger' },
  running: { word: 'идёт', tone: 'accent' },
  waiting: { word: 'ждёт', tone: 'warning' },
  cancelled: { word: 'отменён', tone: 'muted' },
  skipped: { word: 'пропущен', tone: 'muted' },
  unknown: { word: '', tone: 'muted' }
};

export function ciStatus(value: Json | undefined): CiStatus {
  const key = str(value).trim().toLowerCase();
  return Object.hasOwn(STATUS, key) ? STATUS[key]! : 'unknown';
}

/**
 * Длительность запуска. Forgejo отдаёт `duration` как time.Duration Go — наносекунды;
 * без неё считаем от `started` до `stopped`.
 */
export function ciDuration(row: JsonObject): string {
  const duration = num(row.duration);
  if (duration !== null && duration > 0) return fmt.durationCoarse(duration > 1e6 ? duration / 1e6 : duration * 1000);
  if (typeof row.duration === 'string' && row.duration.trim()) return row.duration.trim();
  const started = Date.parse(str(row.started) || str(row.started_at) || str(row.run_started_at));
  const stopped = Date.parse(str(row.stopped) || str(row.completed_at) || str(row.updated_at));
  if (Number.isFinite(started) && Number.isFinite(stopped) && stopped > started) return fmt.durationCoarse(stopped - started);
  return '';
}

function workflowName(row: JsonObject): string {
  const workflow = (str(row.workflow_id) || str(row.workflow) || str(row.path)).replace(/^.*\//, '').replace(/\.ya?ml$/, '');
  return workflow || str(row.name) || clip(str(row.title) || str(row.display_title), 60);
}

function urlOf(row: JsonObject): string {
  return safeHttpUrl(str(row.html_url) || str(row.web_url) || str(row.url));
}

function runRow(row: JsonObject): CiRow {
  const number = num(row.index_in_repo) ?? num(row.run_number) ?? num(row.index);
  return {
    name: workflowName(row),
    number: number !== null ? `#${number}` : '',
    status: ciStatus(row.conclusion ?? row.status),
    raw: str(row.conclusion) || str(row.status),
    ref: (str(row.prettyref) || str(row.head_branch) || str(row.ref)).replace(/^refs\/(?:heads|tags)\//, ''),
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function jobRow(row: JsonObject): CiRow {
  return {
    name: str(row.name) || str(row.job_name) || (num(row.id) !== null ? `задание ${num(row.id)}` : 'задание'),
    number: '',
    status: ciStatus(row.conclusion ?? row.status),
    raw: str(row.conclusion) || str(row.status),
    ref: strings(row.runs_on).join(', '),
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function strings(value: Json | undefined): string[] {
  if (typeof value === 'string') return [value];
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : [];
}

function stageOf(row: JsonObject): string {
  return str(row.stage) || str(row.group) || str(row.phase) || '';
}

function pipelineJob(row: JsonObject): PipelineJobCore {
  const status = ciStatus(row.conclusion ?? row.status);
  const raw = str(row.conclusion) || str(row.status);
  const word = CI_WORD[status];
  const id = num(row.id);
  return {
    id: id !== null ? String(id) : str(row.id),
    name: cleanDetail(str(row.name) || str(row.job_name) || (id !== null ? `задание ${id}` : 'задание'), 120),
    number: id !== null ? `#${id}` : '',
    status: status as PipelineCategory,
    raw: cleanDetail(raw, 40),
    word: word.word,
    tone: word.tone,
    took: ciDuration(row),
    url: urlOf(row)
  };
}

function stageCategory(raw: string): PipelineCategory | null {
  const lower = raw.trim().toLowerCase();
  if (!lower) return null;
  const status = ciStatus(lower);
  return status === 'unknown' ? null : status;
}

const PIPELINE_ADAPTER: PipelineAdapter = {
  stageOf: (row) => stageOf(row),
  job: (row) => pipelineJob(row),
  stageMeta: (row) => {
    const took = ciDuration(row);
    const url = urlOf(row);
    return took || url ? { ...(took ? { took } : {}), ...(url ? { url } : {}) } : {};
  },
  stageStatus: (row) => stageOutcome(str(row.status), str(row.conclusion), stageCategory, (raw) => raw === 'completed')
};

function pullIndexOf(input: JsonObject): string {
  const value = num(input.index) ?? num(input.pull_index) ?? num(input.pull_number) ?? num(input.number) ?? num(input.id);
  if (value !== null && Number.isFinite(value)) return String(Math.trunc(value));
  const text = str(input.index) || str(input.pull_index) || str(input.pull_number) || str(input.number);
  return text.trim();
}

function pullNumber(row: JsonObject): number | null {
  return num(row.index) ?? num(row.number) ?? num(row.iid) ?? num(row.id);
}

function pullBranches(row: JsonObject): { source: string; target: string } {
  const head = obj(row.head);
  const base = obj(row.base);
  const source = cleanDetail(str(head.ref) || str(head.label) || str(row.head_branch) || str(row.source_branch), 80);
  const target = cleanDetail(str(base.ref) || str(base.label) || str(row.base_branch) || str(row.target_branch), 80);
  return { source: source.replace(/^refs\/(?:heads|tags)\//, ''), target: target.replace(/^refs\/(?:heads|tags)\//, '') };
}

function isMergedPull(row: JsonObject, rawState: string): boolean {
  return bool(row.merged) === true || rawState === 'merged' || (typeof row.merged_at === 'string' && row.merged_at.trim() !== '');
}

function isDraftPull(row: JsonObject, rawState: string): boolean {
  return bool(row.draft) === true || bool(row.is_draft) === true || rawState === 'draft';
}

function pullStateLabel(row: JsonObject): { word: string; tone: Tone } {
  const raw = str(row.state).trim().toLowerCase();
  if (isMergedPull(row, raw)) return { word: 'слит', tone: 'success' };
  if (isDraftPull(row, raw) && (raw === '' || raw === 'open' || raw === 'opened' || raw === 'draft')) return { word: 'черновик', tone: 'muted' };
  if (raw === 'open' || raw === 'opened') return { word: 'открыт', tone: 'accent' };
  if (raw === 'closed') return { word: 'закрыт', tone: 'muted' };
  if (raw === 'draft') return { word: 'черновик', tone: 'muted' };
  return { word: raw, tone: 'muted' };
}


function pullStateField(row: JsonObject): { word: string; tone: Tone } {
  const raw = str(row.state).trim().toLowerCase();
  if (raw === 'open' || raw === 'opened') return { word: 'открыт', tone: 'accent' };
  if (raw === 'closed') return { word: 'закрыт', tone: 'muted' };
  if (raw === 'merged') return { word: 'слит', tone: 'success' };
  if (raw === 'draft') return { word: 'черновик', tone: 'muted' };
  return { word: raw, tone: 'muted' };
}

function pullRow(row: JsonObject): CiRow {
  const state = pullStateLabel(row);
  const branches = pullBranches(row);
  const number = pullNumber(row);
  return {
    name: cleanDetail(str(row.title) || str(row.subject), 120) || 'запрос',
    number: number !== null ? `#${number}` : '',
    status: 'unknown',
    raw: state.word,
    word: state.word,
    tone: state.tone,
    ref: branches.source && branches.target ? `${branches.source} → ${branches.target}` : branches.source || branches.target,
    took: '',
    url: urlOf(row)
  };
}

function numberOrNull(value: Json | undefined): number | null {
  const valueNum = num(value);
  return valueNum !== null && valueNum >= 0 ? Math.trunc(valueNum) : null;
}

function pullChanges(row: JsonObject, incomplete = false): ChangesSummary {
  const changes = emptyChanges();
  const additions = numberOrNull(row.additions);
  const deletions = numberOrNull(row.deletions);
  const files = numberOrNull(row.changed_files) ?? numberOrNull(row.files_changed) ?? numberOrNull(row.changes_count);
  changes.additions = additions;
  changes.deletions = deletions;
  changes.files = files;
  if ((additions === null) !== (deletions === null)) changes.statsPartial = true;
  if (incomplete) changes.notes.push('ответ пришёл не целиком: изменения могут быть неполными');
  return changes;
}

function pullDetail(row: JsonObject, pullIndex: string, incomplete = false): ForgejoPullDetail {
  const state = pullStateField(row);
  const rawState = str(row.state).trim().toLowerCase();
  const draft = isDraftPull(row, rawState);
  const merged = isMergedPull(row, rawState);
  const mergeable = row.mergeable;
  let mergeWord = '';
  let mergeTone: Tone = 'muted';
  if (merged) {
    mergeWord = 'слит';
    mergeTone = 'success';
  } else if (mergeable === true) {
    mergeWord = 'можно слить';
    mergeTone = 'success';
  } else if (mergeable === false) {
    mergeWord = 'нельзя слить';
    mergeTone = 'danger';
  }
  const branches = pullBranches(row);
  const number = pullNumber(row);
  return {
    number: number !== null ? `#${number}` : pullIndex ? `#${pullIndex}` : '',
    title: cleanDetail(str(row.title) || str(row.subject), 120),
    source: branches.source,
    target: branches.target,
    stateWord: state.word,
    stateTone: state.tone,
    draft,
    mergeWord,
    mergeTone,
    changes: pullChanges(row, incomplete),
    url: urlOf(row)
  };
}

function singleRun(value: Json | undefined): JsonObject | null {
  if (!isObject(value)) return null;
  for (const key of ['workflow_run', 'run', 'action_run', 'result', 'data']) if (isObject(value[key])) return value[key];
  if (Array.isArray(value.workflow_runs) && isObject(value.workflow_runs[0])) return value.workflow_runs[0];
  return value;
}

function singlePull(value: Json | undefined): JsonObject | null {
  if (!isObject(value)) return null;
  for (const key of ['pull_request', 'pull', 'pr', 'result', 'data']) if (isObject(value[key])) return value[key];
  if (Array.isArray(value.pulls) && isObject(value.pulls[0])) return value.pulls[0];
  return value;
}

function fileListChanges(items: JsonObject[], total: { total: number | null; partial: boolean }, incomplete = false): ChangesSummary {
  const changes = emptyChanges();
  let additions: number | null = null;
  let deletions: number | null = null;
  let statsPartial = false;
  for (const item of items) {
    const add = numberOrNull(item.additions);
    const del = numberOrNull(item.deletions);
    if (add === null || del === null) statsPartial = true;
    if (add !== null) additions = (additions ?? 0) + add;
    if (del !== null) deletions = (deletions ?? 0) + del;
  }
  changes.additions = additions;
  changes.deletions = deletions;
  changes.files = total.total ?? (items.length > 0 ? items.length : null);
  changes.shown = items.length > 0 ? items.length : null;
  changes.partial = total.partial;
  changes.statsPartial = statsPartial && items.length > 0;
  if (incomplete) changes.notes.push('ответ пришёл не целиком: изменения могут быть неполными');
  return changes;
}

function kindOf(op: string): ForgejoKind {
  const normalized = op.replace(/-/g, '_').toLowerCase();
  if (normalized === 'get_pull_request_by_index' || normalized === 'get_pull_request' || normalized === 'get_repo_pull_request') return 'pull';
  if (normalized === 'list_repo_pull_requests' || normalized === 'list_pull_requests' || normalized === 'list_repo_pulls') return 'pulls';
  if (normalized === 'list_pull_request_files' || normalized === 'get_pull_request_files') return 'pull_files';
  if (normalized === 'get_pull_request_diff' || normalized === 'get_pull_request_patch') return 'diff';
  if (normalized === 'get_workflow_run' || normalized === 'get_action_run' || normalized === 'get_run') return 'run';
  if (/workflow_runs|action_runs|list_runs/.test(normalized)) return 'runs';
  if (/jobs/.test(normalized)) return 'jobs';
  return 'other';
}

export const forgejo: CardLogic<ForgejoData> = {
  label: 'Forgejo',
  parse(call) {
    const op = call.id.slice('forgejo.'.length);
    const input = call.input;
    const repo = [str(input.owner), str(input.repo)].filter(Boolean).join('/');
    const kind = kindOf(op);
    const runId = num(input.run_id) !== null ? String(num(input.run_id)) : str(input.run_id);
    const pullIndex = pullIndexOf(input);
    const data: ForgejoData = {
      kind,
      op,
      repo,
      runId,
      rows: [],
      total: null,
      error: call.state === 'error' ? hubError(call.output) : '',
      stages: [],
      pull: null,
      changes: null,
      partial: false,
      shown: 0,
      pullIndex
    };
    if (kind === 'other' || data.error) return data;
    const incompleteResult = resultIncomplete(call);
    if (kind === 'diff') {
      if (!call.output || call.state === 'running') return data;
      const counts = diffCounts(call.output);
      if (counts.files > 0 || counts.additions > 0 || counts.deletions > 0 || incompleteResult) {
        const changes = emptyChanges();
        changes.files = counts.files > 0 ? counts.files : null;
        changes.additions = counts.additions;
        changes.deletions = counts.deletions;
        changes.partial = counts.partial || incompleteResult;
        if (counts.partial) changes.notes.push('разница показана не целиком');
        if (incompleteResult) changes.notes.push('ответ пришёл не целиком: разница может быть неполной');
        data.changes = changes;
      }
      return data;
    }
    if (!call.output || call.state === 'running') return data;
    const answer = call.answer ?? jsonObjectIn(call.output);
    if (kind === 'run') {
      const main = singleRun(answer) ?? jsonItems(call.output, ['workflow_runs', 'runs', 'action_runs'])[0] ?? null;
      if (main) {
        const row = runRow(main);
        data.rows = [row];
        data.total = 1;
        data.shown = 1;
        const jobsRaw = Array.isArray(main.jobs) ? main.jobs : [];
        const jobsInvalid = main.jobs !== undefined && main.jobs !== null && !Array.isArray(main.jobs);
        const mainDeclared = declaredReceipt(main);
        const answerDeclared = declaredReceipt(answer);
        const pipelinePartial = answerDeclared.partial || mainDeclared.partial;
        data.stages = parsePipelineStages(PIPELINE_ADAPTER, jobsRaw, main.stages, {
          incomplete: incompleteResult || pipelinePartial || jobsInvalid,
          total: mainDeclared.total ?? answerDeclared.total,
          partial: pipelinePartial
        });
      }
      return data;
    }
    if (kind === 'pull') {
      const main = singlePull(answer) ?? jsonItems(call.output, ['pulls', 'pull_requests'])[0] ?? null;
      if (main) {
        const row = pullRow(main);
        data.rows = [row];
        data.total = 1;
        data.shown = 1;
        data.pull = pullDetail(main, pullIndex, incompleteResult);
      }
      return data;
    }
    if (kind === 'pulls') {
      const keys = ['pulls', 'pull_requests', 'pull_request', 'data'];
      const droppedItems = hasDroppedItems(call.output, keys);
      const items = jsonItems(call.output, keys);
      data.rows = items.map(pullRow);
      data.shown = data.rows.length;
      const total = listReceipt(answer, data.rows.length, incompleteResult || droppedItems);
      data.total = total.total;
      data.partial = total.partial;
      return data;
    }
    if (kind === 'pull_files') {
      const keys = ['files', 'pull_files', 'data'];
      const droppedItems = hasDroppedItems(call.output, keys);
      const items = jsonItems(call.output, keys);
      data.shown = items.length;
      const total = listReceipt(answer, items.length, incompleteResult || droppedItems);
      data.total = total.total;
      data.partial = total.partial;
      data.changes = fileListChanges(items, total, incompleteResult || droppedItems);
      return data;
    }
    const keys = kind === 'runs' ? ['workflow_runs', 'runs', 'action_runs'] : ['jobs'];
    const droppedItems = hasDroppedItems(call.output, keys);
    const items = jsonItems(call.output, keys);
    data.rows = items.map(kind === 'runs' ? runRow : jobRow);
    data.shown = data.rows.length;
    const total = listReceipt(answer, data.rows.length, incompleteResult || droppedItems);
    data.total = total.total;
    data.partial = total.partial;
    if (kind === 'jobs' && items.some((item) => stageOf(item) !== '')) {
      data.stages = parsePipelineStages(PIPELINE_ADAPTER, items, undefined, {
        incomplete: incompleteResult || total.partial || droppedItems,
        total: total.total,
        partial: total.partial || droppedItems
      });
      const shownJobs = data.stages.reduce((sum, stage) => sum + stage.jobs.length, 0);
      if (shownJobs < data.rows.length) data.partial = true;
    }
    return data;
  },
  summary(_call, data) {
    const where = data.repo ? ` ${data.repo}` : '';
    if (data.kind === 'other') return `Forgejo · ${data.op.replace(/_/g, ' ')}${where}`;
    if (data.kind === 'run') {
      const row = data.rows[0];
      const word = row ? row.word || CI_WORD[row.status].word || row.raw || '' : '';
      return `CI${where} · запуск${row?.number ? ` ${row.number}` : ''}${word ? `: ${word}` : ''}`;
    }
    if (data.kind === 'runs' || data.kind === 'jobs') {
      const head = data.kind === 'runs' ? `CI${where} · запуски` : `CI${where} · задания${data.runId ? ` запуска ${data.runId}` : ''}`;
      const shown = data.kind === 'jobs' && data.stages.length > 0 ? data.stages.reduce((sum, stage) => sum + stage.jobs.length, 0) : data.rows.length;
      if (data.partial) {
        const total = data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
        return `${total} · показаны ${fmt.number(shown)}`;
      }
      if (data.total === null) return shown > 0 ? `${head} · показаны ${fmt.number(shown)}` : head;
      const failed = data.rows.filter((row) => row.status === 'failure').length;
      const running = data.rows.filter((row) => row.status === 'running').length;
      const parts = [`${head}: ${fmt.number(data.total)}`];
      if (failed > 0) parts.push(`${failed} ${fmt.plural(failed, ['сбой', 'сбоя', 'сбоев'])}`);
      if (running > 0) parts.push(`${running} ${running === 1 ? 'идёт' : 'идут'}`);
      return parts.join(' · ');
    }
    if (data.kind === 'pulls') {
      const head = `Forgejo${where} · запросы`;
      if (data.partial) {
        const total = data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
        return `${total} · показаны ${fmt.number(data.rows.length)}`;
      }
      return data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
    }
    if (data.kind === 'pull') {
      const row = data.rows[0];
      const number = row?.number || (data.pullIndex ? `#${data.pullIndex}` : '');
      return `Forgejo${where} · запрос${number ? ` ${number}` : ''}${row?.word ? `: ${row.word}` : ''}`;
    }
    if (data.kind === 'pull_files') {
      const head = `Forgejo${where} · файлы запроса${data.pullIndex ? ` #${data.pullIndex}` : ''}`;
      if (data.partial) {
        const total = data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
        return `${total} · показаны ${fmt.number(data.shown)}`;
      }
      return data.total !== null ? `${head}: ${fmt.number(data.total)}` : head;
    }
    if (data.kind === 'diff') {
      const head = `Forgejo${where} · изменения запроса${data.pullIndex ? ` #${data.pullIndex}` : ''}`;
      return data.changes ? `${head}: ${changesText(data.changes)}` : head;
    }
    return `Forgejo · ${data.op.replace(/_/g, ' ')}${where}`;
  }
};
