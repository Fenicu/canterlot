// Общие данные конвейера CI: точные стадии, задания, границы разбора и честный итог по присланным статусам.
import { bool, isObject, jsonSequence, num, str, type Json, type JsonObject } from './json';
import { cleanDetail } from './changes';
import type { Tone } from './copy';

export type PipelineCategory = 'success' | 'failure' | 'running' | 'waiting' | 'cancelled' | 'skipped' | 'unknown';

/** Точная сырая идентичность стадии для группировки; null — безымянная стадия (не совпадает с «задания»). */
export type PipelineStageKey = string | null;

export interface PipelineJobCore {
  id: string;
  name: string;
  number: string;
  status: PipelineCategory;
  raw: string;
  word: string;
  tone: Tone;
  took: string;
  url: string;
}

export interface PipelineJobView extends PipelineJobCore {
  /** Точный ключ стадии до очистки и обрезки для показа. */
  stageKey: PipelineStageKey;
}

export interface PipelineStageView {
  name: string;
  status: PipelineCategory;
  word: string;
  tone: Tone;
  took: string;
  url: string;
  jobs: PipelineJobView[];
  /** Набор заданий стадии неполон: успех всей стадии не выводится. */
  incomplete: boolean;
  /** Видимая пометка неполноты без выдуманных итогов. */
  note: string;
}

export interface StageMeta {
  took?: string;
  url?: string;
}

export interface StageExplicit {
  category: PipelineCategory;
  raw: string;
  /** Поля status/conclusion противоречат друг другу. */
  conflict: boolean;
  /** Явный статус не распознан (например, completed без conclusion у Forgejo). */
  unknown: boolean;
}

export interface PipelineAdapter {
  /** Точное сырое имя стадии из строки задания (до очистки/обрезки). */
  stageOf(row: JsonObject): string;
  job(row: JsonObject): PipelineJobCore;
  stageMeta?(row: JsonObject): StageMeta;
  /** Явный статус/исход самой стадии из её объекта, с провайдерской картой статусов. */
  stageStatus?(row: JsonObject): StageExplicit | null;
}

export interface PipelineReceipt {
  /** Нативный ответ или внешний признак неполон. */
  incomplete?: boolean;
  /** Верхний уровень уже сообщил о продолжении/обрезке/частичности. */
  partial?: boolean;
  /** Известное общее число заданий верхнего уровня. */
  total?: number | null;
}

export const PIPELINE_MAX_STAGES = 64;
export const PIPELINE_MAX_JOBS = 200;
const PIPELINE_MAX_STAGE_ITEMS = 512;
const UNNAMED_STAGE_LABEL = 'без стадии';
const INCOMPLETE_NOTE = 'список заданий неполный';

export const PIPELINE_WORD: Record<PipelineCategory, { word: string; tone: Tone }> = {
  success: { word: 'успех', tone: 'success' },
  failure: { word: 'сбой', tone: 'danger' },
  running: { word: 'идёт', tone: 'accent' },
  waiting: { word: 'ждёт', tone: 'warning' },
  cancelled: { word: 'отменён', tone: 'muted' },
  skipped: { word: 'пропущен', tone: 'muted' },
  unknown: { word: '', tone: 'muted' }
};

/**
 * Итог стадии по заданиям. Успех ставим только когда все задания успешны (пропуск не мешает),
 * а неизвестный или недописанный статус не даёт объявить стадию успешной.
 */
export function deriveStageCategory(jobs: { status: PipelineCategory }[]): PipelineCategory {
  if (jobs.length === 0) return 'unknown';
  if (jobs.some((job) => job.status === 'failure')) return 'failure';
  if (jobs.some((job) => job.status === 'running')) return 'running';
  if (jobs.some((job) => job.status === 'waiting')) return 'waiting';
  if (jobs.some((job) => job.status === 'unknown')) return 'unknown';
  if (jobs.every((job) => job.status === 'success' || job.status === 'skipped')) {
    return jobs.some((job) => job.status === 'success') ? 'success' : 'skipped';
  }
  if (jobs.every((job) => job.status === 'cancelled' || job.status === 'skipped')) {
    return jobs.some((job) => job.status === 'cancelled') ? 'cancelled' : 'skipped';
  }
  if (jobs.some((job) => job.status === 'cancelled')) return 'cancelled';
  return 'unknown';
}

export function hasMoreFlag(value: JsonObject | null | undefined): boolean {
  if (!value || !isObject(value)) return false;
  if (
    bool(value.has_more) === true ||
    bool(value.truncated) === true ||
    bool(value.partial) === true ||
    bool(value.incomplete) === true
  ) {
    return true;
  }
  const nextPage = num(value.next_page);
  if (nextPage !== null && nextPage > 0) return true;
  return Boolean(str(value.next_page) || str(value.next_cursor) || str(value.next));
}

/** Сводит явные status/conclusion стадии с учётом провайдерской карты и completed-обёртки Forgejo. */
export function stageOutcome(
  statusRaw: string,
  conclusionRaw: string,
  map: (raw: string) => PipelineCategory | null,
  deferToConclusion: (raw: string) => boolean = () => false
): StageExplicit | null {
  const status = statusRaw.trim();
  const conclusion = conclusionRaw.trim();
  if (!status && !conclusion) return null;
  const statusCat = status ? map(status) : null;
  const conclusionCat = conclusion ? map(conclusion) : null;
  if (status && deferToConclusion(status.toLowerCase())) {
    if (conclusion) {
      if (conclusionCat) return { category: conclusionCat, raw: conclusion, conflict: false, unknown: false };
      return { category: 'unknown', raw: conclusion, conflict: false, unknown: true };
    }
    return { category: 'unknown', raw: status, conflict: false, unknown: true };
  }
  if (status && conclusion) {
    if (statusCat === null || conclusionCat === null || statusCat !== conclusionCat) {
      const failure = statusCat === 'failure' || conclusionCat === 'failure';
      return { category: failure ? 'failure' : 'unknown', raw: conclusion, conflict: true, unknown: statusCat === null || conclusionCat === null };
    }
    return { category: statusCat, raw: status, conflict: false, unknown: false };
  }
  if (status) {
    if (statusCat) return { category: statusCat, raw: status, conflict: false, unknown: false };
    return { category: 'unknown', raw: status, conflict: false, unknown: true };
  }
  if (conclusionCat) return { category: conclusionCat, raw: conclusion, conflict: false, unknown: false };
  return { category: 'unknown', raw: conclusion, conflict: false, unknown: true };
}

function resolveStageOutcome(derived: PipelineCategory, explicit: StageExplicit | null): { status: PipelineCategory; incomplete: boolean; details: string[] } {
  const details: string[] = [];
  if (!explicit) return { status: derived, incomplete: false, details };
  let incomplete = false;
  if (explicit.conflict) {
    incomplete = true;
    addDetail(details, `явный статус стадии противоречит: ${cleanDetail(explicit.raw, 40) || '—'}`);
  }
  if (explicit.unknown) {
    incomplete = true;
    addDetail(details, `явный статус стадии не распознан: ${cleanDetail(explicit.raw, 40) || '—'}`);
  }
  const exp = explicit.category;
  if (exp === 'failure' || derived === 'failure') {
    if (exp === 'success' || (derived === 'success' && exp !== 'failure')) {
      incomplete = true;
      addDetail(details, 'явный статус стадии не совпадает с заданиями');
    }
    return { status: 'failure', incomplete, details };
  }
  if (exp === 'running' || exp === 'waiting') {
    if (derived === 'cancelled' || derived === 'skipped') {
      incomplete = true;
      addDetail(details, 'явный статус стадии не совпадает с заданиями');
    }
    return { status: exp, incomplete, details };
  }
  if (exp === 'success') {
    if (derived === 'success') return { status: 'success', incomplete, details };
    incomplete = true;
    if (derived === 'running' || derived === 'waiting') {
      addDetail(details, 'явный статус стадии не совпадает с заданиями');
      return { status: derived, incomplete, details };
    }
    if (derived === 'unknown') addDetail(details, 'явный успех стадии не подтверждён заданиями');
    else addDetail(details, 'явный успех стадии противоречит заданиям');
    return { status: 'unknown', incomplete, details };
  }
  if (exp === 'cancelled' || exp === 'skipped') {
    if (derived === 'success' || derived === 'unknown') return { status: exp, incomplete, details };
    if (derived === 'running' || derived === 'waiting') return { status: derived, incomplete, details };
    return { status: exp, incomplete, details };
  }
  const status = derived === 'running' || derived === 'waiting' ? derived : 'unknown';
  return { status, incomplete: true, details };
}

function readAnswerTotals(answer: JsonObject | null): { total: number | null; present: boolean; invalidOrConflict: boolean } {
  if (!answer) return { total: null, present: false, invalidOrConflict: false };
  const read = (value: Json | undefined): { present: boolean; value: number | null } => {
    if (value === undefined || value === null) return { present: false, value: null };
    const parsed = num(value);
    if (parsed === null || !Number.isFinite(parsed) || parsed < 0 || Math.trunc(parsed) !== parsed) {
      return { present: true, value: null };
    }
    return { present: true, value: Math.trunc(parsed) };
  };
  const a = read(answer.total_count);
  const b = read(answer.total);
  if (a.present && b.present) {
    if (a.value === null || b.value === null || a.value !== b.value) return { total: null, present: true, invalidOrConflict: true };
    return { total: a.value, present: true, invalidOrConflict: false };
  }
  if (a.present) return { total: a.value, present: true, invalidOrConflict: a.value === null };
  if (b.present) return { total: b.value, present: true, invalidOrConflict: b.value === null };
  return { total: null, present: false, invalidOrConflict: false };
}

export function declaredReceipt(answer: JsonObject | null): { total: number | null; partial: boolean } {
  const info = readAnswerTotals(answer);
  return { total: info.total, partial: hasMoreFlag(answer) || info.invalidOrConflict };
}

/** Общий итог списка: явный счёт сверяется с показанным, противоречия и неполнота не прячутся. */
export function listReceipt(answer: JsonObject | null, shown: number, more: boolean): { total: number | null; partial: boolean } {
  const info = readAnswerTotals(answer);
  const flagged = more || hasMoreFlag(answer) || info.invalidOrConflict;
  if (info.invalidOrConflict) return { total: null, partial: true };
  if (info.present && info.total !== null) {
    if (info.total < shown) return { total: null, partial: true };
    if (info.total > shown) return { total: info.total, partial: true };
    if (flagged) return { total: null, partial: true };
    return { total: info.total, partial: false };
  }
  if (flagged) return { total: null, partial: true };
  if (shown > 0 || answer !== null) return { total: shown, partial: false };
  return { total: null, partial: false };
}

function stageKeyOf(raw: string): PipelineStageKey {
  return raw === '' ? null : raw;
}

function stageLabelOf(key: PipelineStageKey): string {
  if (key === null) return UNNAMED_STAGE_LABEL;
  const cleaned = cleanDetail(key, 120);
  return cleaned || UNNAMED_STAGE_LABEL;
}

function readTotalField(value: Json | undefined): { present: boolean; value: number | null } {
  if (value === undefined || value === null) return { present: false, value: null };
  const parsed = num(value);
  if (parsed === null || !Number.isFinite(parsed) || parsed < 0 || Math.trunc(parsed) !== parsed) {
    return { present: true, value: null };
  }
  return { present: true, value: Math.trunc(parsed) };
}

function addDetail(details: string[], detail: string): void {
  if (detail && !details.includes(detail)) details.push(detail);
}

function makeNote(details: string[]): string {
  return details.length > 0 ? `${INCOMPLETE_NOTE}: ${details.join('; ')}` : INCOMPLETE_NOTE;
}

interface Declaration {
  meta: StageMeta;
  localIncomplete: boolean;
  details: string[];
  explicit: StageExplicit | null;
  emptyNested: boolean;
}

interface NestedEntry {
  row: JsonObject;
  fallbackKey: PipelineStageKey;
}

/**
 * Общий разбор стадий и заданий GitLab/Forgejo: точные ключи стадий до санитизации, отдельные
 * вложенные стадии и их локальные счета, общие лимиты 64 стадии/200 заданий на плоский и
 * вложенный списки вместе, сохранение всех подтверждённых заданий и запрет выводить успех
 * стадии при неполноте, противоречиях или обрезке.
 */
export function parsePipelineStages(
  adapter: PipelineAdapter,
  rawJobs: Json[],
  rawStages: Json | undefined,
  receipt: PipelineReceipt = {}
): PipelineStageView[] {
  const declarations = new Map<PipelineStageKey, Declaration>();
  const declaredOrder: PipelineStageKey[] = [];
  const nestedEntries: NestedEntry[] = [];
  let cappedStages = false;
  let cappedJobs = false;
  let droppedData = false;
  let duplicateConflict = false;
  let nestedRawTotal = 0;
  let nestedStored = 0;

  const acceptDeclaration = (key: PipelineStageKey): Declaration | null => {
    const existing = declarations.get(key);
    if (existing) return existing;
    if (declarations.size >= PIPELINE_MAX_STAGES) {
      cappedStages = true;
      return null;
    }
    const decl: Declaration = { meta: {}, localIncomplete: false, details: [], explicit: null, emptyNested: false };
    declarations.set(key, decl);
    declaredOrder.push(key);
    return decl;
  };

  if (rawStages !== undefined && rawStages !== null && !Array.isArray(rawStages)) droppedData = true;
  const rawStageList: Json[] = Array.isArray(rawStages) ? rawStages : [];
  if (rawStageList.length > PIPELINE_MAX_STAGE_ITEMS) cappedStages = true;
  for (const item of rawStageList.slice(0, PIPELINE_MAX_STAGE_ITEMS)) {
    if (typeof item === 'string') {
      acceptDeclaration(stageKeyOf(item));
      continue;
    }
    if (!isObject(item)) {
      droppedData = true;
      continue;
    }
    const rawName = str(item.name) || str(item.stage) || str(item.title);
    const key = stageKeyOf(rawName);
    const decl = declarations.get(key) ?? acceptDeclaration(key);
    if (!decl) continue;
    const meta = adapter.stageMeta?.(item);
    if (meta?.took && !decl.meta.took) decl.meta.took = meta.took;
    if (meta?.url && !decl.meta.url) decl.meta.url = meta.url;
    const explicit = adapter.stageStatus?.(item) ?? null;
    if (explicit) {
      if (!decl.explicit) decl.explicit = explicit;
      else {
        const same =
          !decl.explicit.conflict &&
          !explicit.conflict &&
          decl.explicit.category === explicit.category &&
          decl.explicit.raw === explicit.raw &&
          decl.explicit.unknown === explicit.unknown;
        if (!same) {
          const failure = decl.explicit.category === 'failure' || explicit.category === 'failure';
          decl.explicit = {
            category: failure ? 'failure' : 'unknown',
            raw: explicit.raw,
            conflict: true,
            unknown: decl.explicit.unknown || explicit.unknown
          };
          decl.localIncomplete = true;
          addDetail(decl.details, 'явный статус стадии противоречив');
        }
      }
    }

    const jobsValue = item.jobs;
    if (!(Array.isArray(jobsValue) && jobsValue.length > 0)) decl.emptyNested = true;
    if (jobsValue !== undefined && jobsValue !== null && !Array.isArray(jobsValue)) {
      decl.localIncomplete = true;
      addDetail(decl.details, 'список заданий не распознан');
    }
    const rawList: Json[] = Array.isArray(jobsValue) ? jobsValue : [];
    nestedRawTotal += rawList.length;
    if (rawList.length > PIPELINE_MAX_JOBS) {
      cappedJobs = true;
      decl.localIncomplete = true;
      addDetail(decl.details, 'часть заданий отброшена лимитом');
    }
    const scan = rawList.slice(0, PIPELINE_MAX_JOBS);
    let validCount = 0;
    let droppedInStage = false;
    for (const entry of scan) {
      if (!isObject(entry)) {
        droppedInStage = true;
        continue;
      }
      validCount += 1;
      if (nestedStored < PIPELINE_MAX_JOBS) {
        nestedEntries.push({ row: entry, fallbackKey: key });
        nestedStored += 1;
      } else {
        cappedJobs = true;
      }
    }
    if (droppedInStage) {
      droppedData = true;
      decl.localIncomplete = true;
      addDetail(decl.details, 'часть записей пропущена');
    }

    const countA = readTotalField(item.total_count);
    const countB = readTotalField(item.total);
    let stageTotal: number | null = null;
    if (countA.present && countB.present) {
      if (countA.value === null || countB.value === null || countA.value !== countB.value) {
        decl.localIncomplete = true;
        addDetail(decl.details, 'общий счёт противоречив');
      } else {
        stageTotal = countA.value;
      }
    } else if (countA.present) {
      if (countA.value === null) {
        decl.localIncomplete = true;
        addDetail(decl.details, 'общий счёт некорректен');
      } else {
        stageTotal = countA.value;
      }
    } else if (countB.present) {
      if (countB.value === null) {
        decl.localIncomplete = true;
        addDetail(decl.details, 'общий счёт некорректен');
      } else {
        stageTotal = countB.value;
      }
    }
    if (stageTotal !== null && stageTotal !== validCount) {
      decl.localIncomplete = true;
      addDetail(decl.details, stageTotal > validCount ? `показаны ${validCount} из ${stageTotal}` : 'общий счёт не совпадает с заданиями');
    }
    if (hasMoreFlag(item)) {
      decl.localIncomplete = true;
      addDetail(decl.details, 'список заданий продолжается');
    }
  }

  for (const decl of declarations.values()) {
    if (decl.emptyNested) {
      decl.localIncomplete = true;
      addDetail(decl.details, 'вложенный список заданий пуст или отсутствует');
    }
  }

  if (rawJobs.length > PIPELINE_MAX_JOBS) cappedJobs = true;
  const totalRawJobs = rawJobs.length + nestedRawTotal;
  if (totalRawJobs > PIPELINE_MAX_JOBS) cappedJobs = true;
  const flatEntries: JsonObject[] = [];
  for (const entry of rawJobs.slice(0, PIPELINE_MAX_JOBS)) {
    if (isObject(entry)) flatEntries.push(entry);
    else droppedData = true;
  }

  interface Candidate {
    view: PipelineJobView;
    origin: 'flat' | 'nested';
  }
  const candidates: Candidate[] = [];
  for (const row of flatEntries) {
    candidates.push({ view: { ...adapter.job(row), stageKey: stageKeyOf(adapter.stageOf(row)) }, origin: 'flat' });
  }
  for (const entry of nestedEntries) {
    const own = adapter.stageOf(entry.row);
    const key = own !== '' ? stageKeyOf(own) : entry.fallbackKey;
    candidates.push({ view: { ...adapter.job(entry.row), stageKey: key }, origin: 'nested' });
  }

  const seen = new Map<string, { view: PipelineJobView; origin: 'flat' | 'nested' }>();
  const views: PipelineJobView[] = [];
  for (const candidate of candidates) {
    const id = candidate.view.id.trim();
    if (id) {
      const existing = seen.get(id);
      if (existing) {
        const sameCore =
          existing.view.status === candidate.view.status &&
          existing.view.raw === candidate.view.raw &&
          existing.view.name === candidate.view.name &&
          existing.view.stageKey === candidate.view.stageKey &&
          existing.view.number === candidate.view.number;
        if (sameCore) {
          if (existing.origin !== candidate.origin) continue;
        } else {
          duplicateConflict = true;
        }
      } else {
        seen.set(id, { view: candidate.view, origin: candidate.origin });
      }
    }
    views.push(candidate.view);
  }

  const groups = new Map<PipelineStageKey, PipelineJobView[]>();
  const groupOrder: PipelineStageKey[] = [];
  for (const key of declaredOrder) {
    if (!groups.has(key)) {
      groups.set(key, []);
      groupOrder.push(key);
    }
  }
  let displayedJobs = 0;
  for (const view of views) {
    if (displayedJobs >= PIPELINE_MAX_JOBS) {
      cappedJobs = true;
      continue;
    }
    let list = groups.get(view.stageKey);
    if (!list) {
      if (groups.size >= PIPELINE_MAX_STAGES) {
        cappedStages = true;
        continue;
      }
      list = [];
      groups.set(view.stageKey, list);
      groupOrder.push(view.stageKey);
    }
    list.push(view);
    displayedJobs += 1;
  }

  const declaredTotal = receipt.total;
  const totalMismatch = declaredTotal !== undefined && declaredTotal !== null && declaredTotal !== displayedJobs;
  const globalIncomplete =
    Boolean(receipt.incomplete || receipt.partial) ||
    cappedStages ||
    cappedJobs ||
    droppedData ||
    duplicateConflict ||
    totalMismatch;
  const globalDetails: string[] = [];
  if (receipt.incomplete || receipt.partial) addDetail(globalDetails, 'ответ пришёл не целиком');
  if (cappedStages) addDetail(globalDetails, 'часть стадий отброшена лимитом');
  if (cappedJobs) addDetail(globalDetails, 'часть заданий отброшена лимитом');
  if (droppedData) addDetail(globalDetails, 'часть записей пропущена');
  if (duplicateConflict) addDetail(globalDetails, 'противоречивые дубликаты заданий');
  if (totalMismatch && declaredTotal !== null && declaredTotal !== undefined) {
    addDetail(globalDetails, declaredTotal > displayedJobs ? `показаны ${displayedJobs} из ${declaredTotal}` : 'общий счёт не совпадает с заданиями');
  }

  const stages: PipelineStageView[] = [];
  let globalShown = false;
  for (const key of groupOrder) {
    const decl = declarations.get(key);
    const list = groups.get(key) ?? [];
    const derived = deriveStageCategory(list);
    const resolved = resolveStageOutcome(derived, decl?.explicit ?? null);
    const localIncomplete = decl?.localIncomplete === true || resolved.incomplete;
    const details: string[] = [];
    if (decl) for (const detail of decl.details) addDetail(details, detail);
    for (const detail of resolved.details) addDetail(details, detail);
    const globalHere = globalIncomplete && !globalShown;
    if (globalHere) {
      for (const detail of globalDetails) addDetail(details, detail);
      globalShown = true;
    }
    const incomplete = globalIncomplete || localIncomplete;
    let status = resolved.status;
    if (incomplete && status === 'success') status = 'unknown';
    if ((decl?.explicit?.conflict || decl?.explicit?.unknown) && status === 'success') status = 'unknown';
    const word = PIPELINE_WORD[status];
    const hasVisibleNote = (localIncomplete || globalHere) && incomplete;
    stages.push({
      name: stageLabelOf(key),
      status,
      word: word.word,
      tone: word.tone,
      took: decl?.meta.took ?? '',
      url: decl?.meta.url ?? '',
      jobs: list,
      incomplete,
      note: hasVisibleNote ? makeNote(details) : ''
    });
  }
  return stages;
}

/** В сыром списке ответа были записи, которые jsonItems отбросил как не-объекты. */
export function hasDroppedItems(text: string | null | undefined, keys: string[]): boolean {
  const values = jsonSequence(text ?? '');
  if (values.length === 0) return false;
  const listOf = (value: Json): Json[] => {
    if (Array.isArray(value)) return value;
    if (!isObject(value)) return [];
    for (const key of [...keys, 'result', 'items']) {
      const field = value[key];
      if (Array.isArray(field)) return field;
    }
    return [];
  };
  if (values.length === 1) {
    const list = listOf(values[0]!);
    return list.length > 0 && list.some((entry) => !isObject(entry));
  }
  return values.some((value) => !isObject(value) && !Array.isArray(value)) ||
    values.some((value) => Array.isArray(value) && value.some((entry) => !isObject(entry)));
}
