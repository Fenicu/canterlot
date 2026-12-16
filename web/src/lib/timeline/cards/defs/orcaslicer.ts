// MCP OrcaSlicer: конфигурация, проекты, пресеты, столы, слайсинг и принтер.
// Одна логика и одна карточка на семейство; сводка и детали не обещают того,
// чего нет в явных полях вызова и ответа.
import { clip } from '../copy';
import { bool, isObject, list, str, type Json, type JsonObject } from '../json';
import type { CardCall, CardLogic } from '../types';
import { ORCASLICER_LABELS, ORCASLICER_READ, type OrcaslicerOp } from './mcpOps';
import {
  answerEvidence,
  baseName,
  changesCount,
  deltaDuration,
  deltaNumber,
  durationSeconds,
  errorText,
  failureStateWord,
  finiteNumber,
  formatWeight,
  fragmentIncomplete,
  numberText,
  plural,
  stringList
} from './mcpText';

export type { OrcaslicerOp } from './mcpOps';

export interface OrcaBreakdownRow {
  label: string;
  weight: string;
  time: string;
}

export interface OrcaVariant {
  name: string;
  baseline: boolean;
  time: string;
  weight: string;
  layer: string;
  timeDelta: string;
  weightDelta: string;
  layerDelta: string;
}

export interface OrcaComparison {
  baseline: string;
  baselineFound: boolean;
  variants: OrcaVariant[];
  hasDeltas: boolean;
  problem: '' | 'baseline' | 'invalid';
}

export interface OrcaData {
  op: OrcaslicerOp;
  label: string;
  error: string;
  partial: boolean;
  status: string;
  ok: boolean | null;
  ready: boolean | null;
  jobId: string;
  progress: number | null;
  estimateSec: number | null;
  actualSec: number | null;
  weightG: number | null;
  layerHeightMm: number | null;
  profile: string;
  warnings: string[];
  hasWarningsField: boolean;
  warningExplicitEmpty: boolean;
  warningUnknown: number;
  warningMore: number;
  breakdown: OrcaBreakdownRow[];
  breakdownCount: number | null;
  breakdownWeightG: number | null;
  comparison: OrcaComparison | null;
  gcodeLines: number | null;
  gcodeFilename: string;
  printer: string;
  savedPath: string;
  saved: boolean;
}

const COMPLETED = new Set(['completed', 'complete', 'done', 'finished', 'success', 'succeeded']);
const RUNNING = new Set(['running', 'slicing', 'in_progress', 'processing']);
const CANCELLING = new Set(['cancelling', 'canceling']);
const CANCELLED = new Set(['cancelled', 'canceled']);
const SAVED_PENDING = new Set([
  'pending',
  'queued',
  'waiting',
  'running',
  'slicing',
  'in_progress',
  'processing',
  'cancelling',
  'canceling',
  'cancelled',
  'canceled',
  'timeout',
  'accepted',
  'requested',
  'submitted'
]);

function statusBucket(value: string): string {
  if (COMPLETED.has(value)) return 'completed';
  if (RUNNING.has(value)) return 'running';
  if (CANCELLING.has(value)) return 'cancelling';
  if (CANCELLED.has(value)) return 'cancelled';
  return value;
}

const PRINTER_WORDS: Record<string, string> = {
  printing: 'печатает',
  idle: 'свободен',
  ready: 'готов',
  paused: 'на паузе',
  error: 'ошибка',
  failed: 'ошибка',
  offline: 'не в сети',
  heating: 'нагревается',
  busy: 'занят'
};

const MAX_WARNINGS = 64;
const MAX_BREAKDOWN_ROWS = 64;
const MAX_COMPARE_VARIANTS = 16;

function nonNegativeNumber(value: Json | undefined): number | null {
  const n = finiteNumber(value);
  return n !== null && n >= 0 ? n : null;
}

function invalidComparison(baseline: string, problem: 'baseline' | 'invalid', variants: OrcaVariant[] = []): OrcaComparison {
  return { baseline, baselineFound: false, variants, hasDeltas: false, problem };
}

interface ParsedVariant {
  name: string;
  baseline: boolean;
  timeSec: number | null;
  weightG: number | null;
  layer: number | null;
  time: string;
  weight: string;
  layerText: string;
}

function variantRows(items: ParsedVariant[], base: ParsedVariant | null): OrcaVariant[] {
  return items.map((variant) => ({
    name: variant.name,
    baseline: variant.baseline,
    time: variant.time,
    weight: variant.weight,
    layer: variant.layerText,
    timeDelta:
      base && !variant.baseline && base.timeSec !== null && variant.timeSec !== null
        ? deltaDuration(variant.timeSec - base.timeSec)
        : '',
    weightDelta:
      base && !variant.baseline && base.weightG !== null && variant.weightG !== null
        ? deltaNumber(variant.weightG - base.weightG, 'г')
        : '',
    layerDelta:
      base && !variant.baseline && base.layer !== null && variant.layer !== null
        ? deltaNumber(variant.layer - base.layer, 'мм')
        : ''
  }));
}

function parseComparison(answer: JsonObject, incomplete: boolean): OrcaComparison | null {
  const rawVariants = Array.isArray(answer.variants) ? answer.variants : null;
  if (rawVariants === null) return null;
  const resultBaseline = str(answer.baseline).trim();
  if (incomplete) return invalidComparison(resultBaseline, 'invalid');
  if (!resultBaseline) return invalidComparison('', 'invalid');
  if (rawVariants.length > MAX_COMPARE_VARIANTS) return invalidComparison(resultBaseline, 'invalid');
  const named: { name: string; item: JsonObject }[] = [];
  const seen = new Set<string>();
  for (const item of rawVariants) {
    if (!isObject(item)) return invalidComparison(resultBaseline, 'invalid');
    const name = str(item.name).trim() || str(item.label).trim();
    if (!name) return invalidComparison(resultBaseline, 'invalid');
    if (seen.has(name)) return invalidComparison(resultBaseline, 'invalid');
    seen.add(name);
    named.push({ name, item });
  }
  const variants: ParsedVariant[] = named.map(({ name, item }) => {
    const timeSec = nonNegativeNumber(item.time_s) ?? nonNegativeNumber(item.time_seconds) ?? nonNegativeNumber(item.seconds);
    const weightG = nonNegativeNumber(item.weight_g);
    const layer = nonNegativeNumber(item.layer_height_mm);
    return {
      name: clip(name, 120),
      baseline: name === resultBaseline,
      timeSec,
      weightG,
      layer,
      time: timeSec === null ? '' : durationSeconds(timeSec),
      weight: weightG === null ? '' : formatWeight(weightG),
      layerText: layer === null ? '' : `${numberText(layer)} мм`
    };
  });
  const baselineMatches = named.filter((entry) => entry.name === resultBaseline).length;
  if (baselineMatches === 0) return invalidComparison(resultBaseline, 'baseline', variantRows(variants, null));
  if (baselineMatches > 1) return invalidComparison(resultBaseline, 'invalid');
  const base = variants.find((item) => item.baseline);
  if (!base) return invalidComparison(resultBaseline, 'baseline', variantRows(variants, null));
  return { baseline: resultBaseline, baselineFound: true, variants: variantRows(variants, base), hasDeltas: true, problem: '' };
}

interface WarningParse {
  field: boolean;
  explicitEmpty: boolean;
  items: string[];
  unknown: number;
  more: number;
}

function parseWarnings(answer: JsonObject): WarningParse {
  const raw = Array.isArray(answer.warnings) ? answer.warnings : null;
  if (raw === null) return { field: false, explicitEmpty: false, items: [], unknown: 0, more: 0 };
  if (raw.length === 0) return { field: true, explicitEmpty: true, items: [], unknown: 0, more: 0 };
  const items: string[] = [];
  let unknown = 0;
  const inspected = raw.slice(0, MAX_WARNINGS);
  for (const item of inspected) {
    let message = '';
    if (typeof item === 'string') message = item.trim();
    else if (isObject(item)) message = str(item.message).trim() || str(item.text).trim() || str(item.title).trim();
    if (message) items.push(clip(message, 160));
    else unknown += 1;
  }
  return { field: true, explicitEmpty: false, items, unknown, more: raw.length - inspected.length };
}

function parseBreakdown(answer: JsonObject): { rows: OrcaBreakdownRow[]; count: number | null; weight: number | null } {
  const raw = Array.isArray(answer.items) ? answer.items : Array.isArray(answer.breakdown) ? answer.breakdown : null;
  if (!raw) return { rows: [], count: null, weight: null };
  const rows: OrcaBreakdownRow[] = [];
  let knownWeight = 0;
  let completeWeights = raw.length > 0 && raw.length <= MAX_BREAKDOWN_ROWS;
  for (const item of raw.slice(0, MAX_BREAKDOWN_ROWS)) {
    if (!isObject(item)) {
      completeWeights = false;
      continue;
    }
    const label = clip(str(item.label).trim() || str(item.name).trim() || str(item.part).trim(), 160);
    if (!label) {
      completeWeights = false;
      continue;
    }
    const weightG = nonNegativeNumber(item.weight_g);
    if (weightG === null) {
      completeWeights = false;
    } else {
      knownWeight += weightG;
    }
    const timeSec = nonNegativeNumber(item.time_s) ?? nonNegativeNumber(item.time_seconds) ?? nonNegativeNumber(item.seconds);
    rows.push({
      label,
      weight: weightG === null ? '' : formatWeight(weightG),
      time: timeSec === null ? '' : durationSeconds(timeSec)
    });
  }
  if (raw.length > MAX_BREAKDOWN_ROWS) completeWeights = false;
  return { rows, count: raw.length, weight: completeWeights ? knownWeight : null };
}

function parseOrca(op: OrcaslicerOp, call: CardCall): OrcaData {
  const evidence = answerEvidence(call);
  const answer = evidence.answer;
  const incomplete = fragmentIncomplete(call) || evidence.outerIncomplete;
  const rawState = str(answer.state).trim().toLowerCase();
  const rawStatus = str(answer.status).trim().toLowerCase();
  const statusConflict = rawState !== '' && rawStatus !== '' && statusBucket(rawState) !== statusBucket(rawStatus);
  const error = errorText(call, evidence, { statusResult: true }) || (statusConflict ? 'Ответ инструмента противоречит успеху' : '');
  const usable = call.state === 'done' && !incomplete && !error;
  const status = usable ? (rawState || rawStatus) : '';
  const progressRaw = usable ? finiteNumber(answer.progress) : null;
  const progress = progressRaw !== null && progressRaw >= 0 && progressRaw <= 1 ? progressRaw : null;
  const warnings = usable ? parseWarnings(answer) : { field: false, explicitEmpty: false, items: [], unknown: 0, more: 0 };
  const breakdown = usable ? parseBreakdown(answer) : { rows: [], count: null, weight: null };
  const comparison = usable && op === 'compare_slices' ? parseComparison(answer, incomplete) : null;
  const savedPath = usable ? str(answer.path).trim() : '';
  const savedFlag = bool(answer.saved);
  const savedPending = [rawState, rawStatus].some((value) => value !== '' && SAVED_PENDING.has(value));
  const saved =
    usable &&
    savedFlag !== false &&
    !savedPending &&
    (savedFlag === true ||
      bool(answer.ok) === true ||
      bool(answer.success) === true ||
      COMPLETED.has(status) ||
      status === 'saved');
  return {
    op,
    label: ORCASLICER_LABELS[op],
    error,
    partial: incomplete,
    status,
    ok: usable ? bool(answer.ok) : null,
    ready: usable ? bool(answer.ready) : null,
    jobId: usable ? clip(str(answer.job_id).trim(), 120) : '',
    progress,
    estimateSec: usable ? nonNegativeNumber(answer.estimate_seconds) ?? nonNegativeNumber(answer.estimated_seconds) : null,
    actualSec: usable ? nonNegativeNumber(answer.actual_seconds) ?? nonNegativeNumber(answer.actual_time_seconds) : null,
    weightG: usable
      ? nonNegativeNumber(answer.filament_weight_g) ??
        nonNegativeNumber(answer.weight_g) ??
        nonNegativeNumber(answer.material_weight_g)
      : null,
    layerHeightMm: usable ? nonNegativeNumber(answer.layer_height_mm) : null,
    profile: usable ? clip(str(answer.profile).trim(), 120) : '',
    warnings: warnings.items,
    hasWarningsField: warnings.field,
    warningExplicitEmpty: warnings.explicitEmpty,
    warningUnknown: warnings.unknown,
    warningMore: warnings.more,
    breakdown: breakdown.rows,
    breakdownCount: breakdown.count,
    breakdownWeightG: breakdown.weight,
    comparison,
    gcodeLines: usable ? nonNegativeNumber(answer.lines) ?? nonNegativeNumber(answer.line_count) : null,
    gcodeFilename: usable ? clip(baseName(str(answer.filename) || str(answer.path)), 120) : '',
    printer: usable ? clip(str(answer.printer).trim(), 80) : '',
    savedPath,
    saved
  };
}

function pluralPart(count: number, forms: [string, string, string]): string {
  return `${count} ${plural(count, forms)}`;
}

function summary(call: CardCall, data: OrcaData): string {
  const input = call.input;
  const parts: string[] = [data.label];
  const add = (value: string): void => {
    if (value) parts.push(value);
  };
  switch (data.op) {
    case 'get_status': {
      if (data.ready !== null || data.status) {
        const result = ['Состояние OrcaSlicer'];
        if (data.ready === true) result.push('готов');
        else if (data.ready === false) result.push('не готов');
        if (data.printer) result.push(clip(data.printer, 40));
        return result.join(' · ');
      }
      return data.label;
    }
    case 'get_config': {
      const keys = stringList(input.keys);
      add(keys.length > 0 ? clip(keys.join(', '), 60) : '');
      return parts.join(' · ');
    }
    case 'set_config': {
      const count = changesCount(input.changes);
      if (count > 0) add(pluralPart(count, ['параметр', 'параметра', 'параметров']));
      const statusApplied =
        data.status === '' ||
        COMPLETED.has(data.status) ||
        data.status === 'applied' ||
        data.status === 'ok';
      if (!data.error && data.ok === true && statusApplied) add('применено');
      else if (data.error) add('ошибка');
      return parts.join(' · ');
    }
    case 'slice': {
      if (!data.error && data.status === 'accepted' && data.jobId) add(`задание ${clip(data.jobId, 40)}`);
      return parts.join(' · ');
    }
    case 'get_slice_status': {
      if (data.error) return data.label;
      if (COMPLETED.has(data.status)) {
        const result = ['Слайсинг завершён'];
        if (data.weightG !== null) result.push(formatWeight(data.weightG));
        if (data.actualSec !== null) result.push(durationSeconds(data.actualSec));
        return result.join(' · ');
      }
      if (RUNNING.has(data.status)) {
        return data.progress === null ? 'Слайсинг идёт' : `Слайсинг идёт · ${Math.round(data.progress * 100)}%`;
      }
      return data.label;
    }
    case 'get_slice_warnings': {
      if (!data.hasWarningsField) return data.label;
      if (data.warningExplicitEmpty) {
        add('нет');
        return parts.join(' · ');
      }
      const known = data.warnings.length;
      const unknown = data.warningUnknown;
      const more = data.warningMore;
      if (known > 0 && unknown === 0) add(more > 0 ? `${known} + ещё ${more}` : String(known));
      else if (known > 0) add(`${known} + ${unknown} без текста${more > 0 ? ` + ещё ${more}` : ''}`);
      else if (unknown > 0) add(`${unknown} без текста${more > 0 ? ` + ещё ${more}` : ''}`);
      else if (more > 0) add(`ещё ${more}`);
      return parts.join(' · ');
    }
    case 'get_slice_breakdown': {
      if (data.breakdownCount !== null) add(pluralPart(data.breakdownCount, ['позиция', 'позиции', 'позиций']));
      if (data.breakdownWeightG !== null) add(formatWeight(data.breakdownWeightG));
      return parts.join(' · ');
    }
    case 'cancel_slice': {
      if (!data.error && CANCELLING.has(data.status)) return 'Отмена слайсинга запрошена';
      if (!data.error && CANCELLED.has(data.status)) return 'Слайсинг отменён';
      return data.label;
    }
    case 'slice_and_wait': {
      if (data.error) return data.label;
      if (data.status === 'timeout') return 'Нарезка не завершена · время ожидания истекло';
      if (COMPLETED.has(data.status)) {
        const result = ['Нарезка завершена'];
        if (data.weightG !== null) result.push(formatWeight(data.weightG));
        if (data.actualSec !== null) result.push(durationSeconds(data.actualSec));
        return result.join(' · ');
      }
      return data.label;
    }
    case 'apply_and_slice': {
      const count = changesCount(input.changes);
      if (count > 0) add(pluralPart(count, ['параметр', 'параметра', 'параметров']));
      if (data.error) add('ошибка');
      return parts.join(' · ');
    }
    case 'compare_settings': {
      add(str(input.key).trim());
      const values = list(input.values);
      if (values.length > 0) add(pluralPart(values.length, ['значение', 'значения', 'значений']));
      return parts.join(' · ');
    }
    case 'compare_slices': {
      const count = data.comparison?.variants.length ?? list(input.variants).length;
      if (count > 0) add(String(count));
      if (data.comparison) {
        if (data.comparison.baselineFound) add(`база ${clip(data.comparison.baseline, 40)}`);
        else add(data.comparison.problem === 'invalid' ? 'сравнение недоступно' : 'база не найдена');
      } else {
        const baseline = str(input.baseline).trim();
        if (baseline) add(`база ${clip(baseline, 40)}`);
      }
      return parts.join(' · ');
    }
    case 'set_object_config': {
      add(clip(str(input.object_id).trim(), 40));
      const count = changesCount(input.changes);
      if (count > 0) add(pluralPart(count, ['параметр', 'параметра', 'параметров']));
      return parts.join(' · ');
    }
    case 'duplicate_object':
    case 'delete_object': {
      add(clip(str(input.object_id).trim(), 40));
      return parts.join(' · ');
    }
    case 'transform_object': {
      add(clip(str(input.object_id).trim(), 40));
      const moves: string[] = [];
      if (Array.isArray(input.translate)) moves.push('перенос');
      if (Array.isArray(input.rotate)) moves.push('поворот');
      if (Array.isArray(input.scale)) moves.push('масштаб');
      if (moves.length > 0) add(moves.join(', '));
      return parts.join(' · ');
    }
    case 'set_filament_slot_mapping': {
      const count = changesCount(input.mapping);
      if (count > 0) add(pluralPart(count, ['слот', 'слота', 'слотов']));
      return parts.join(' · ');
    }
    case 'select_printer': {
      add(clip(str(input.printer).trim(), 40));
      return parts.join(' · ');
    }
    case 'select_plate':
    case 'delete_plate': {
      const index = finiteNumber(input.index);
      if (index !== null) add(String(index));
      return parts.join(' · ');
    }
    case 'move_object_to_plate': {
      add(clip(str(input.object_id).trim(), 40));
      const plate = finiteNumber(input.plate);
      if (plate !== null) parts[parts.length - 1] = `${parts[parts.length - 1]} → ${plate}`;
      return parts.join(' · ');
    }
    case 'save_project':
    case 'open_project': {
      add(clip(baseName(str(input.path)), 48));
      return parts.join(' · ');
    }
    case 'open_recent_project':
    case 'forget_recent_project': {
      const index = finiteNumber(input.index);
      if (index !== null) add(String(index));
      else if (input.all === true) add('все');
      return parts.join(' · ');
    }
    case 'new_project': {
      add(clip(str(input.name).trim(), 40));
      return parts.join(' · ');
    }
    case 'browse_projects': {
      add(clip(baseName(str(input.dir)), 40));
      return parts.join(' · ');
    }
    case 'move_project_file':
    case 'delete_project_file': {
      add(clip(baseName(str(input.path)), 48));
      return parts.join(' · ');
    }
    case 'find_config_keys': {
      add(clip(str(input.substring).trim(), 40));
      return parts.join(' · ');
    }
    case 'consult': {
      add(clip(str(input.query).trim(), 40));
      return parts.join(' · ');
    }
    case 'check_profile_physics': {
      const count = changesCount(input.changes);
      if (count > 0) add(pluralPart(count, ['параметр', 'параметра', 'параметров']));
      return parts.join(' · ');
    }
    case 'remember': {
      add(clip(str(input.note).trim(), 60));
      return parts.join(' · ');
    }
    case 'describe_setting': {
      add(clip(str(input.key).trim(), 40));
      return parts.join(' · ');
    }
    case 'search_settings': {
      add(clip(str(input.query).trim(), 40));
      return parts.join(' · ');
    }
    case 'load_model': {
      add(clip(baseName(str(input.path)), 48));
      return parts.join(' · ');
    }
    case 'select_preset': {
      add(clip(str(input.name).trim(), 40));
      return parts.join(' · ');
    }
    case 'save_preset': {
      add(clip(str(input.name).trim(), 40));
      return parts.join(' · ');
    }
    case 'set_filament_slot_preset': {
      const slot = finiteNumber(input.slot);
      if (slot !== null) add(String(slot));
      add(clip(str(input.name).trim(), 40));
      return parts.join(' · ');
    }
    case 'list_presets': {
      add(clip(str(input.type).trim(), 24));
      return parts.join(' · ');
    }
    case 'set_layer_height': {
      add(clip(str(input.object_id).trim(), 40));
      const variant = str(input.quality).trim() || str(input.mode).trim();
      add(clip(variant, 32));
      return parts.join(' · ');
    }
    case 'set_height_range': {
      add(clip(str(input.object_id).trim(), 40));
      const min = finiteNumber(input.min_z);
      const max = finiteNumber(input.max_z);
      if (min !== null || max !== null) {
        add(`${min === null ? '' : numberText(min)}–${max === null ? '' : numberText(max)}`);
      }
      const layer = finiteNumber(input.layer_height);
      if (layer !== null) add(numberText(layer));
      return parts.join(' · ');
    }
    case 'get_preset_config':
    case 'delete_preset': {
      add(clip(str(input.name).trim(), 40));
      return parts.join(' · ');
    }
    case 'edit_preset': {
      add(clip(str(input.name).trim(), 40));
      const count = changesCount(input.changes);
      if (count > 0) add(pluralPart(count, ['параметр', 'параметра', 'параметров']));
      return parts.join(' · ');
    }
    case 'rename_preset': {
      const from = clip(str(input.old_name).trim(), 40);
      const to = clip(str(input.new_name).trim(), 40);
      if (from && to) add(`${from} → ${to}`);
      else add(from || to);
      return parts.join(' · ');
    }
    case 'get_gcode': {
      if (data.gcodeLines !== null) add(pluralPart(data.gcodeLines, ['строка', 'строки', 'строк']));
      return parts.join(' · ');
    }
    case 'save_gcode': {
      add(clip(baseName(str(input.filename)), 48));
      if (!data.error && data.saved) add('сохранено');
      else if (data.error) add('ошибка');
      return parts.join(' · ');
    }
    case 'recall_prints': {
      add(clip(str(input.model_name).trim(), 40));
      return parts.join(' · ');
    }
    case 'get_printer_status': {
      const word = Object.hasOwn(PRINTER_WORDS, data.status) ? PRINTER_WORDS[data.status] : '';
      if (!data.printer && !word && data.progress === null) return data.label;
      const result = ['Принтер OrcaSlicer'];
      if (data.printer) result.push(clip(data.printer, 40));
      if (word) result.push(word);
      if (data.progress !== null) result.push(`${Math.round(data.progress * 100)}%`);
      return result.join(' · ');
    }
    case 'wait_for_printer': {
      add(clip(str(input.until).trim(), 40));
      return parts.join(' · ');
    }
    default:
      return data.label;
  }
}

export function orcaslicerLogic(op: OrcaslicerOp): CardLogic<OrcaData> {
  const read = ORCASLICER_READ.has(op);
  return {
    label: ORCASLICER_LABELS[op],
    noise: read,
    fold: read ? 'orcaslicer' : undefined,
    media: op === 'render_plate',
    resultMedia: op === 'render_plate',
    parse: (call) => parseOrca(op, call),
    summary: (call, data) => summary(call, data),
    word: (call, data) => failureStateWord(call, Boolean(data.error))
  };
}
