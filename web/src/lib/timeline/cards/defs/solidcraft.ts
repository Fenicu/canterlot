// MCP SolidCraft: команды, пакетные операции, осмотр и измерения, топология,
// снимки и ожидающие операции. Сводка строится только по явным полям ответа.
import { clip } from '../copy';
import { bool, isObject, list, parseJson, str, type JsonObject } from '../json';
import type { CardCall, CardLogic } from '../types';
import { SOLIDCRAFT_LABELS, SOLIDCRAFT_READ, type SolidcraftOp } from './mcpOps';
import {
  answerEvidence,
  baseName,
  completeDimensions,
  errorText,
  failureStateWord,
  finiteNumber,
  fragmentIncomplete,
  numberText,
  paramsText,
  plural,
  unitText
} from './mcpText';

export type { SolidcraftOp } from './mcpOps';

export interface SolidcraftCommand {
  id: string;
  name: string;
  summary: string;
}

export interface SolidcraftStep {
  id: string;
  name: string;
  status: string;
  error: string;
  tone: 'success' | 'warning' | 'danger' | 'muted';
}

export interface SolidcraftBody {
  name: string;
  dimensions: string;
  volume: string;
}

export interface SolidcraftMeasurement {
  label: string;
  value: string;
}

export interface SolidcraftPendingRow {
  name: string;
  status: string;
}

export interface SolidcraftData {
  op: SolidcraftOp;
  label: string;
  query: string;
  commands: SolidcraftCommand[];
  count: number | null;
  commandId: string;
  commandName: string;
  params: string;
  document: string;
  view: string;
  skill: string;
  file: string;
  bodies: number | null;
  dimensions: string;
  bodyRows: SolidcraftBody[];
  volume: string;
  joints: number | null;
  measurements: SolidcraftMeasurement[];
  topo: { faces: string; edges: string; vertices: string };
  pending: SolidcraftPendingRow[];
  requested: number;
  dryRun: boolean;
  rollbackRequested: boolean | null;
  rolledBack: boolean | null;
  completed: number | null;
  failed: number | null;
  total: number | null;
  skipped: number;
  batchComplete: boolean;
  conflict: boolean;
  steps: SolidcraftStep[];
  operationName: string;
  operationBodies: number | null;
  completedOk: boolean;
  error: string;
  partial: boolean;
}

const MAX_LIST = 64;
const MAX_STEP_ROWS = 64;
const BATCH_OK = new Set(['ok', 'done', 'completed', 'success', 'succeeded']);
const BATCH_ERROR = new Set(['error', 'failed', 'failure']);
const BATCH_SKIPPED = new Set(['skipped', 'cancelled', 'canceled', 'not_run']);
const BATCH_OPEN = new Set(['pending', 'running', 'queued', 'waiting']);

function countValue(value: JsonObject[keyof JsonObject] | undefined): number | null {
  const n = finiteNumber(value);
  return n !== null && Number.isInteger(n) && n >= 0 ? n : null;
}

interface StepInspection {
  rows: SolidcraftStep[];
  ok: number;
  error: number;
  skipped: number;
  open: number;
  invalid: number;
  total: number;
  capped: boolean;
}

function parseCommands(answer: JsonObject): SolidcraftCommand[] {
  const raw = Array.isArray(answer.commands)
    ? answer.commands
    : Array.isArray(answer.results)
      ? answer.results
      : Array.isArray(answer.items)
        ? answer.items
        : null;
  if (!raw) return [];
  return raw.slice(0, MAX_LIST).flatMap((item, index) => {
    if (typeof item === 'string' && item.trim()) return [{ id: '', name: item.trim(), summary: '' }];
    if (!isObject(item)) return [];
    const id = clip(str(item.id).trim() || str(item.name).trim(), 80);
    const name = clip(str(item.name).trim() || str(item.title).trim() || id || `Команда ${index + 1}`, 160);
    return [{ id, name, summary: clip(str(item.summary || item.description).trim(), 200) }];
  });
}

function commandCount(answer: JsonObject): number | null {
  if (Array.isArray(answer.commands)) return answer.commands.length;
  if (Array.isArray(answer.results)) return answer.results.length;
  if (Array.isArray(answer.items)) return answer.items.length;
  return countValue(answer.total);
}

function inspectSteps(answer: JsonObject): StepInspection {
  const raw = Array.isArray(answer.steps)
    ? answer.steps
    : Array.isArray(answer.results)
      ? answer.results
      : null;
  if (!raw) return { rows: [], ok: 0, error: 0, skipped: 0, open: 0, invalid: 0, total: 0, capped: false };
  const rows: SolidcraftStep[] = [];
  let ok = 0;
  let errorCount = 0;
  let skipped = 0;
  let open = 0;
  let invalid = 0;
  const capped = raw.length > MAX_STEP_ROWS;
  for (const [index, item] of raw.slice(0, MAX_STEP_ROWS).entries()) {
    if (!isObject(item)) {
      invalid += 1;
      continue;
    }
    const id = clip(str(item.id).trim(), 80);
    const name = clip(str(item.name).trim() || str(item.title).trim() || id || `Шаг ${index + 1}`, 160);
    const status = clip(str(item.status).trim().toLowerCase(), 32);
    const error = clip(str(item.error).trim() || str(item.message).trim(), 200);
    let tone: SolidcraftStep['tone'] = 'muted';
    if (BATCH_OK.has(status)) {
      ok += 1;
      tone = 'success';
    } else if (BATCH_ERROR.has(status)) {
      errorCount += 1;
      tone = 'danger';
    } else if (BATCH_SKIPPED.has(status)) {
      skipped += 1;
      tone = 'warning';
    } else if (BATCH_OPEN.has(status)) {
      open += 1;
      tone = 'warning';
    } else {
      invalid += 1;
      if (error) tone = 'danger';
    }
    if (error) tone = 'danger';
    rows.push({ id, name, status, error, tone });
  }
  return { rows, ok, error: errorCount, skipped, open, invalid, total: raw.length, capped };
}

function parseBodies(answer: JsonObject): { count: number | null; rows: SolidcraftBody[]; dimensions: string } {
  if (!Array.isArray(answer.bodies)) return { count: null, rows: [], dimensions: '' };
  const units = str(answer.units).trim();
  const unit = units ? clip(unitText(units), 16) : '';
  const rows: SolidcraftBody[] = [];
  let dimensions = '';
  for (const [index, raw] of answer.bodies.slice(0, MAX_LIST).entries()) {
    if (!isObject(raw)) continue;
    const name = clip(str(raw.name).trim() || str(raw.id).trim() || `Тело ${index + 1}`, 160);
    const bbox = isObject(raw.bbox) ? raw.bbox : {};
    const dims = completeDimensions(bbox);
    const size = dims
      ? `${numberText(dims.x)} × ${numberText(dims.y)} × ${numberText(dims.z)}${unit ? ` ${unit}` : ''}`
      : '';
    if (!dimensions && size) dimensions = size;
    const volume = finiteNumber(raw.volume_mm3);
    rows.push({ name, dimensions: size, volume: volume === null ? '' : `${numberText(volume)} мм³` });
  }
  return { count: answer.bodies.length, rows, dimensions };
}

function parseMeasurements(answer: JsonObject): SolidcraftMeasurement[] {
  const raw = Array.isArray(answer.items)
    ? answer.items
    : Array.isArray(answer.measurements)
      ? answer.measurements
      : null;
  if (!raw) return [];
  return raw.slice(0, MAX_LIST).flatMap((item, index) => {
    if (!isObject(item)) return [];
    const value = finiteNumber(item.value);
    if (value === null) return [];
    const label = clip(str(item.label).trim() || str(item.name).trim() || str(item.key).trim() || `Измерение ${index + 1}`, 160);
    const unit = str(item.unit).trim();
    return [{ label, value: clip(`${numberText(value)}${unit ? ` ${unitText(unit)}` : ''}`, 80) }];
  });
}

function parsePending(answer: JsonObject): { count: number | null; rows: SolidcraftPendingRow[] } {
  const raw = Array.isArray(answer.pending)
    ? answer.pending
    : Array.isArray(answer.operations)
      ? answer.operations
      : null;
  if (!raw) return { count: null, rows: [] };
  const rows = raw.slice(0, MAX_LIST).flatMap((item, index) => {
    if (!isObject(item)) return [];
    const name = clip(str(item.name).trim() || str(item.id).trim() || `Операция ${index + 1}`, 160);
    return [{ name, status: clip(str(item.status).trim() || str(item.state).trim(), 32) }];
  });
  return { count: raw.length, rows };
}

function parseSolidcraft(op: SolidcraftOp, call: CardCall): SolidcraftData {
  const input = call.input;
  const evidence = answerEvidence(call);
  const answer = evidence.answer;
  const incomplete = fragmentIncomplete(call) || evidence.outerIncomplete;
  const error = errorText(call, evidence);
  const usable = call.state === 'done' && !incomplete && !error;
  const label = SOLIDCRAFT_LABELS[op];
  const base: SolidcraftData = {
    op,
    label,
    query: str(input.query).trim(),
    commands: [],
    count: null,
    commandId: '',
    commandName: '',
    params: '',
    document: '',
    view: '',
    skill: '',
    file: '',
    bodies: null,
    dimensions: '',
    bodyRows: [],
    volume: '',
    joints: null,
    measurements: [],
    topo: { faces: '', edges: '', vertices: '' },
    pending: [],
    requested: 0,
    dryRun: false,
    rollbackRequested: null,
    rolledBack: null,
    completed: null,
    failed: null,
    total: null,
    skipped: 0,
    batchComplete: false,
    conflict: false,
    steps: [],
    operationName: '',
    operationBodies: null,
    completedOk: false,
    error,
    partial: incomplete
  };

  switch (op) {
    case 'find_commands': {
      if (usable) {
        base.commands = parseCommands(answer);
        base.count = commandCount(answer);
      }
      return base;
    }
    case 'call_command': {
      base.commandId = clip((str(input.id) || str(input.command_id) || str(input.command)).trim(), 80);
      base.params = paramsText(input.params);
      if (usable) {
        base.operationName = clip(str(answer.name).trim() || str(answer.operation).trim() || str(answer.command_name).trim(), 160);
        if (Array.isArray(answer.bodies)) base.operationBodies = answer.bodies.length;
        else base.operationBodies = countValue(answer.bodies);
        base.completedOk = answer.ok === true;
      }
      return base;
    }
    case 'batch': {
      base.requested = list(input.commands).length;
      base.dryRun = bool(input.dry_run) === true;
      if (!usable) return base;
      const rawSteps = Array.isArray(answer.steps) ? answer.steps : Array.isArray(answer.results) ? answer.results : null;
      const hasSteps = rawSteps !== null;
      const stats = inspectSteps(answer);
      base.steps = stats.rows;
      base.completed = countValue(answer.completed);
      base.failed = countValue(answer.failed);
      const explicitTotal = countValue(answer.total);
      const hasCounts = ['completed', 'failed', 'total'].some((key) => Object.hasOwn(answer, key));
      let total: number | null = explicitTotal;
      if (total === null) {
        if (base.requested > 0) total = base.requested;
        else if (hasSteps) total = stats.total;
      }
      base.total = total;
      base.dryRun = base.dryRun || bool(answer.dry_run) === true;
      base.rollbackRequested = bool(answer.rollback_requested) ?? (bool(input.rollback) === true ? true : null);
      base.rolledBack = bool(answer.rolled_back);
      let conflict = false;
      let incompleteSteps = false;
      if (hasCounts && (base.completed === null || base.failed === null || total === null)) conflict = true;
      if (explicitTotal !== null && base.requested > 0 && explicitTotal !== base.requested) conflict = true;
      if (base.completed !== null && base.failed !== null && total !== null && base.completed + base.failed > total) conflict = true;
      if (hasSteps) {
        if (stats.capped) conflict = true;
        if (stats.total > (total ?? 0)) conflict = true;
        else if (stats.total < (total ?? 0)) incompleteSteps = true;
        if (stats.invalid > 0) conflict = true;
        if (base.completed !== null && stats.ok !== base.completed) conflict = true;
        if (base.failed !== null && stats.error !== base.failed) conflict = true;
        if (base.failed === 0 && stats.error > 0) conflict = true;
        if (stats.skipped > 0 || stats.open > 0) incompleteSteps = true;
      }
      base.skipped = stats.skipped;
      base.conflict = conflict;
      base.batchComplete =
        !base.dryRun &&
        !conflict &&
        !incompleteSteps &&
        base.rolledBack !== true &&
        base.rollbackRequested !== true &&
        base.completed !== null &&
        base.failed !== null &&
        total !== null &&
        base.failed === 0 &&
        base.completed === total &&
        (base.requested === 0 || total === base.requested) &&
        (!hasSteps ||
          (stats.ok === base.completed &&
            stats.error === 0 &&
            stats.skipped === 0 &&
            stats.open === 0 &&
            stats.invalid === 0 &&
            !stats.capped));
      return base;
    }
    case 'inspect_design': {
      base.document = clip(baseName(str(input.document) || (usable ? str(answer.document) : '')), 120);
      if (usable) {
        const bodies = parseBodies(answer);
        base.bodies = bodies.count;
        base.bodyRows = bodies.rows;
        base.dimensions = bodies.dimensions;
        const volume = finiteNumber(answer.volume_mm3);
        base.volume = volume === null ? '' : `${numberText(volume)} мм³`;
        base.joints = finiteNumber(answer.joints);
      }
      return base;
    }
    case 'measure': {
      if (usable) base.measurements = parseMeasurements(answer);
      return base;
    }
    case 'body_topology': {
      base.commandId = clip((str(input.body) || (usable ? str(answer.body) : '')).trim(), 80);
      if (usable) {
        const faces = finiteNumber(answer.faces);
        const edges = finiteNumber(answer.edges);
        const vertices = finiteNumber(answer.vertices);
        base.topo = {
          faces: faces === null ? '' : String(faces),
          edges: edges === null ? '' : String(edges),
          vertices: vertices === null ? '' : String(vertices)
        };
      }
      return base;
    }
    case 'screenshot': {
      let view = clip((str(input.view) || (usable ? str(answer.view) : '')).trim(), 80);
      // Пока вызов идёт, call.ts не разбирает текст блока как вход: у Pi там может
      // лежать уже пришедший JSON, у Claude Code — только сводка. Читаем JSON лишь
      // тогда, когда он целиком разобран, и не принимаем сводку за параметры.
      if (!view) {
        const streamed = parseJson(call.block.text);
        if (!streamed.partial && isObject(streamed.value)) view = clip(str(streamed.value.view).trim(), 80);
      }
      base.view = view;
      base.document = clip(baseName(str(input.document) || (usable ? str(answer.document) : '')), 120);
      return base;
    }
    case 'pending': {
      if (usable) {
        const pending = parsePending(answer);
        base.pending = pending.rows;
        base.count = pending.count;
      }
      return base;
    }
    case 'skill_reference': {
      base.skill = clip((str(input.skill) || (usable ? str(answer.skill) : '')).trim(), 80);
      base.file = clip(baseName(str(input.file) || (usable ? str(answer.file) : '')), 120);
      return base;
    }
  }
  return base;
}

function summaryHead(data: SolidcraftData): string {
  return data.label.endsWith('SolidCraft') ? data.label : `${data.label} SolidCraft`;
}

function summary(_call: CardCall, data: SolidcraftData): string {
  const parts: string[] = [];
  switch (data.op) {
    case 'find_commands': {
      parts.push(summaryHead(data));
      const query = clip(data.query, 40);
      if (query) parts.push(query);
      if (data.count !== null) parts.push(String(data.count));
      return parts.join(' · ');
    }
    case 'call_command': {
      parts.push(summaryHead(data));
      if (data.commandId) parts.push(clip(data.commandId, 48));
      if (data.completedOk) {
        parts.push('выполнено');
      } else {
        if (data.params) parts.push(data.params);
        if (data.error) parts.push('ошибка');
      }
      return parts.join(' · ');
    }
    case 'batch': {
      parts.push(summaryHead(data));
      const count = data.requested || data.steps.length;
      const rollback = data.rolledBack === true ? 'откат выполнен' : data.rollbackRequested === true ? 'откат запрошен' : '';
      if (data.dryRun) {
        if (count > 0) parts.push(`${count} ${plural(count, ['команда', 'команды', 'команд'])}`);
        parts.push('проверка без изменений');
        if (rollback) parts.push(rollback);
        if (data.error) parts.push('ошибка');
        return parts.join(' · ');
      }
      const hasCounts = data.completed !== null || data.failed !== null || data.total !== null;
      if (hasCounts && data.completed !== null && data.failed !== null && data.total !== null) {
        if (data.failed > 0) {
          parts.push(`${data.completed} из ${data.total}`, `ошибок ${data.failed}`);
          if (data.skipped > 0) parts.push(`пропущено ${data.skipped}`);
          if (data.conflict) parts.push('данные не сходятся');
          if (rollback) parts.push(rollback);
        } else if (data.batchComplete) {
          parts.push(`выполнено ${data.completed} из ${data.total}`);
        } else {
          parts.push(`${data.completed} из ${data.total}`);
          if (data.skipped > 0) parts.push(`пропущено ${data.skipped}`);
          if (data.conflict) parts.push('данные не сходятся');
          if (rollback) parts.push(rollback);
        }
        return parts.join(' · ');
      }
      if (hasCounts) {
        if (data.completed !== null && data.total !== null) parts.push(`${data.completed} из ${data.total}`);
        parts.push('данные не сходятся');
        if (rollback) parts.push(rollback);
        return parts.join(' · ');
      }
      if (count > 0) parts.push(`${count} ${plural(count, ['команда', 'команды', 'команд'])}`);
      if (rollback) parts.push(rollback);
      if (data.error) parts.push('ошибка');
      return parts.join(' · ');
    }
    case 'inspect_design': {
      parts.push(summaryHead(data));
      if (data.document) parts.push(clip(data.document, 48));
      if (data.bodies !== null) parts.push(`${data.bodies} ${plural(data.bodies, ['тело', 'тела', 'тел'])}`);
      if (data.dimensions) parts.push(data.dimensions);
      if (data.volume) parts.push(data.volume);
      return parts.join(' · ');
    }
    case 'measure': {
      parts.push(summaryHead(data));
      for (const item of data.measurements.slice(0, 3)) parts.push(`${item.label} ${item.value}`);
      if (data.measurements.length > 3) parts.push(`и ещё ${data.measurements.length - 3}`);
      if (data.error && data.measurements.length === 0) parts.push('ошибка');
      return parts.join(' · ');
    }
    case 'body_topology': {
      parts.push(summaryHead(data));
      if (data.commandId) parts.push(clip(data.commandId, 48));
      if (data.topo.faces) parts.push(`граней ${data.topo.faces}`);
      if (data.topo.edges) parts.push(`рёбер ${data.topo.edges}`);
      if (data.topo.vertices) parts.push(`вершин ${data.topo.vertices}`);
      return parts.join(' · ');
    }
    case 'screenshot': {
      parts.push(summaryHead(data));
      if (data.view) parts.push(clip(data.view, 24));
      return parts.join(' · ');
    }
    case 'pending': {
      parts.push(summaryHead(data));
      if (data.count !== null) parts.push(String(data.count));
      return parts.join(' · ');
    }
    case 'skill_reference': {
      parts.push(summaryHead(data));
      if (data.skill) parts.push(clip(data.skill, 48));
      return parts.join(' · ');
    }
  }
  return parts.join(' · ');
}

export function solidcraftLogic(op: SolidcraftOp): CardLogic<SolidcraftData> {
  const read = SOLIDCRAFT_READ.has(op);
  return {
    label: SOLIDCRAFT_LABELS[op],
    noise: read,
    fold: read ? 'solidcraft' : undefined,
    media: op === 'screenshot',
    resultMedia: op === 'screenshot',
    parse: (call) => parseSolidcraft(op, call),
    summary: (call, data) => summary(call, data),
    word: (call, data) => {
      const failed = Boolean(data.error) || data.conflict || (data.failed !== null && data.failed > 0);
      return failureStateWord(call, failed);
    }
  };
}
