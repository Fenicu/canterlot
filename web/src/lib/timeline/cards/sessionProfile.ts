// Компактный профиль делегата для карточек сессий: только факты из ответа, списка,
// точной задачи плана и событий этой же сессии. Без запросов и без текста сообщений.
import { getRuntime } from '#lib/app/runtime.js';
import { fmt } from '#lib/format/ru.js';
import { catalogTitles, effortName, harnessName, pairName, type ModelTitles } from '#lib/routing/decision.js';
import { commitsText, filesText } from '#lib/screens/plan/planText.js';
import type { PlanModel, PlanTask, PlanTaskState } from '#lib/stores/plan.svelte.js';
import type { HubEvent } from '#lib/timeline/hubEvent.js';
import { sessionWord, type Tone } from './copy';
import { planState } from './defs/plan';
import { isObject, type Json } from './json';

export interface LiveSessionRow {
  id?: string;
  title?: string;
  model?: string;
  model_resolved?: string | null;
  effort?: string;
  harness?: { id?: string; title?: string; provider?: string } | null;
  activity?: { state?: string; evidence?: Json; since?: string } | null;
  working_ms?: number | null;
  accepted?: boolean;
  archived?: boolean;
  worktree?: { branch?: string; path?: string; state?: string } | null;
  parent_id?: string | null;
  created_at?: string;
  routing?: unknown;
}

export interface SessionProfilePlan {
  orchestratorId: string;
  number: number;
  title: string;
  state: PlanTaskState | null;
}

export interface ProfileCommit {
  sha: string;
  subject: string;
}

export interface ProfileCommits {
  count: number;
  /** Число коммитов реально пришло в ответе (иначе известны только файлы). */
  commitsKnown: boolean;
  changedFiles: number | null;
  /** Флаг неполноты данных Git от хаба/воркера: не означает «есть ещё коммиты». */
  truncated: boolean;
  /** Для показа: не больше MAX_COMMIT_ITEMS, короткие темы. */
  items: ProfileCommit[];
}

export interface SessionProfileActivity {
  text: string;
  tone: Tone;
  live: boolean;
}

export interface SessionProfileModel {
  executor: string;
  plan: SessionProfilePlan | null;
  activity: SessionProfileActivity | null;
  elapsed: string;
  branch: string;
  commits: ProfileCommits | null;
  commitsSummary: string;
  showPlan?: boolean;
  showBranch?: boolean;
}

const MAX_COMMIT_ITEMS = 20;
const MAX_PLAN_CANDIDATES_SCAN = 2000;

/** Строка без управляющих байтов и без разрастания: режем исходник до нормализации. */
export function shortLine(value: unknown, max = 100): string {
  if (typeof value !== 'string') return '';
  const head = value.slice(0, Math.max(max * 2, 64));
  const clean = head
    .replace(/[\u0000-\u001f\u007f]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  if (clean.length <= max) return clean;
  return `${clean.slice(0, max - 1).trimEnd()}…`;
}

/** Живая строка сессии из списка владельца; вне приложения и без runtime — null. */
export function liveSession(id: string): LiveSessionRow | null {
  if (!id) return null;
  try {
    const runtime = getRuntime();
    const items = runtime?.list?.items;
    if (!items || typeof items.get !== 'function') return null;
    const row = items.get(id) as unknown;
    return row && typeof row === 'object' ? (row as LiveSessionRow) : null;
  } catch {
    return null;
  }
}

/** Названия моделей из каталога машин, если runtime доступен; иначе подпись по id. */
export function runtimeModelTitles(): ModelTitles | undefined {
  try {
    const runtime = getRuntime();
    const items = runtime?.machines?.items;
    if (!items || typeof items.values !== 'function') return undefined;
    return catalogTitles(items.values());
  } catch {
    return undefined;
  }
}

/** Харнесс, модель и усилие одной строкой: «OpenCode · DeepSeek · высокое». */
export function executorText(harness: string, model: string, effort: string, titles?: ModelTitles): string {
  const h = harness ? harnessName(harness) : '';
  const parts: string[] = [];
  if (h) parts.push(h);
  const pair = model ? pairName(harness, model, titles) : '';
  if (pair && pair !== h) parts.push(pair);
  if (effort) {
    const label = effortName(effort);
    if (label) parts.push(label);
  }
  return parts.join(' · ');
}

/** Усилие из живой строки — только если та же сессия и та же пара харнесса и модели. */
export function effortForLive(id: string, harness: string, model: string): string {
  const row = liveSession(id);
  if (!row) return '';
  if (row.harness?.id !== harness || row.model !== model) return '';
  return typeof row.effort === 'string' ? row.effort : '';
}

export function liveElapsedMs(row: LiveSessionRow | null): number | null {
  const ms = row?.working_ms;
  return typeof ms === 'number' && Number.isFinite(ms) && ms > 0 ? ms : null;
}

export function elapsedText(value: unknown): string {
  if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) return '';
  return `работала ${fmt.durationCoarse(value)}`;
}

export function branchText(value: unknown): string {
  const branch = shortLine(value, 120);
  return branch ? `ветка ${branch}` : '';
}

export function liveBranch(row: LiveSessionRow | null): string {
  return branchText(row?.worktree?.branch);
}

export function worktreeBranch(value: Json | undefined): string {
  return isObject(value) ? branchText(value.branch) : '';
}

const PHASES: Record<string, string> = {
  starting: 'запускается',
  generating: 'генерирует',
  running_tool: 'выполняет инструмент',
  context_maintenance: 'сжимает контекст',
  delivering_attachments: 'передаёт файлы',
  awaiting_permission: 'ждёт разрешения',
  awaiting_answer: 'ждёт ответа',
  stopping: 'останавливается',
  no_link: 'нет связи с машиной'
};

const PHASE_STATES = new Set(['working', 'waiting_for_user', 'stalled', 'quota_paused']);

/** Этап работы словами состояния и фазы; вопрос, инструмент и причина не раскрываются. */
export function activityText(
  activity: { state?: unknown; evidence?: Json } | null | undefined,
  opts: { accepted?: boolean } = {}
): SessionProfileActivity | null {
  const state = typeof activity?.state === 'string' ? activity.state : '';
  if (!state) return null;
  const word = sessionWord(state, { accepted: opts.accepted === true });
  let phase = '';
  const evidence = activity?.evidence;
  if (!opts.accepted && PHASE_STATES.has(state) && isObject(evidence)) {
    const raw = (evidence as Record<string, unknown>).phase;
    if (typeof raw === 'string') phase = PHASES[raw] ?? '';
  }
  return {
    text: phase ? `${word.word} · ${phase}` : word.word,
    tone: word.tone,
    live: word.live
  };
}

function preferredPlanTask(tasks: PlanTask[], conversationId: string): PlanTask | null {
  if (tasks.length === 0) return null;
  const active = tasks.filter((task) => !task.archived && ['waiting', 'in_progress', 'in_review', 'blocked'].includes(task.state));
  const pool = active.length > 0 ? active : tasks;
  const exact = conversationId ? pool.find((task) => task.orchestrator_id === conversationId) : undefined;
  if (exact) return exact;
  return (
    [...pool].sort((a, b) => {
      const byTime = String(b.updated_at ?? '').localeCompare(String(a.updated_at ?? ''));
      return byTime || (b.revision ?? 0) - (a.revision ?? 0);
    })[0] ?? null
  );
}

/** Задача плана этого исполнителя: связь только по executor_id, не по названию. */
export function findPlanTask(plan: PlanModel | null, sessionId: string, conversationId = ''): PlanTask | null {
  if (!sessionId) return null;
  return planTasksByExecutor(plan, conversationId).get(sessionId) ?? null;
}

/** Задача по точному оркестратору и номеру без привязки к исполнителю (для проверки связи). */
export function planTaskAt(plan: PlanModel | null, orchestratorId: string, number: number): PlanTask | null {
  if (!plan || !orchestratorId || !Number.isFinite(number) || number <= 0) return null;
  const matches = (task: PlanTask | undefined | null): task is PlanTask =>
    Boolean(task && task.orchestrator_id === orchestratorId && task.number === number);
  if (typeof plan.of === 'function') {
    try {
      const tasks = plan.of(orchestratorId, true);
      const limit = Math.min(tasks.length, 1000);
      for (let index = 0; index < limit; index += 1) {
        const task = tasks[index];
        if (matches(task)) return task;
      }
    } catch {
      // Испорченный план не должен ронять карточку: ниже остаётся только живой снимок.
    }
  }
  let scanned = 0;
  for (const task of plan.tasks.values()) {
    scanned += 1;
    if (scanned > MAX_PLAN_CANDIDATES_SCAN) break;
    if (matches(task)) return task;
  }
  return null;
}

/** Индекс задач по id исполнителя: один проход по живому снимку и загруженным деталям разговора. */
export function planTasksByExecutor(plan: PlanModel | null, conversationId = ''): Map<string, PlanTask> {
  if (!plan) return new Map();
  const byId = new Map<string, PlanTask>();
  const add = (task: PlanTask | null | undefined): void => {
    if (!task || typeof task.id !== 'string' || !task.id) return;
    byId.set(task.id, task);
  };
  let scanned = 0;
  for (const task of plan.tasks.values()) {
    scanned += 1;
    if (scanned > MAX_PLAN_CANDIDATES_SCAN) break;
    add(task);
  }
  // PlanModel.loaded хранит PlanTaskDetail (с коммитами) отдельно; plan.of отдаёт их,
  // когда живой снимок их не перекрывает. Запросов здесь нет.
  if (conversationId && typeof plan.of === 'function') {
    try {
      const tasks = plan.of(conversationId, true);
      const limit = Math.min(tasks.length, MAX_PLAN_CANDIDATES_SCAN);
      for (let index = 0; index < limit; index += 1) add(tasks[index]);
    } catch {
      // Битый загруженный план не мешает живому снимку.
    }
  }
  const grouped = new Map<string, PlanTask[]>();
  for (const task of byId.values()) {
    if (!task.executor_id) continue;
    const list = grouped.get(task.executor_id);
    if (list) list.push(task);
    else grouped.set(task.executor_id, [task]);
  }
  const out = new Map<string, PlanTask>();
  for (const [id, tasks] of grouped) {
    const chosen = preferredPlanTask(tasks, conversationId);
    if (chosen) out.set(id, chosen);
  }
  return out;
}

export function planRef(task: PlanTask | null): SessionProfilePlan | null {
  if (!task) return null;
  const number = typeof task.number === 'number' && Number.isFinite(task.number) ? task.number : 0;
  if (number <= 0) return null;
  return {
    orchestratorId: typeof task.orchestrator_id === 'string' ? task.orchestrator_id : '',
    number,
    title: shortLine(task.title, 120),
    state: planState(task.state)
  };
}

function commitItems(raw: unknown, limit = MAX_COMMIT_ITEMS): ProfileCommit[] {
  if (!Array.isArray(raw)) return [];
  const out: ProfileCommit[] = [];
  const max = Math.min(raw.length, limit);
  for (let index = 0; index < max; index += 1) {
    const entry = raw[index];
    if (!isObject(entry)) continue;
    const sha = shortLine(entry.sha, 12);
    const subject = shortLine(entry.title ?? entry.subject, 100);
    if (!sha && !subject) continue;
    out.push({ sha, subject });
  }
  return out;
}

/** Коммиты и файлы из события session_result (hub_event): только для своей сессии. */
export function commitsFromResult(event: HubEvent | null): ProfileCommits | null {
  if (!event || event.kind !== 'session_result') return null;
  const raw = (event as { commits?: unknown }).commits;
  const filesRaw = (event as { changed_files?: unknown }).changed_files;
  const changedFiles = typeof filesRaw === 'number' && Number.isFinite(filesRaw) && filesRaw >= 0 ? Math.trunc(filesRaw) : null;
  if (!Array.isArray(raw) && changedFiles === null) return null;
  const list = Array.isArray(raw) ? raw : [];
  const items = commitItems(list);
  return { count: list.length, commitsKnown: Array.isArray(raw), changedFiles, truncated: false, items };
}

/**
 * Детали точной задачи плана (PlanTaskDetail) проверяются по форме: обычная PlanTask
 * из событий/снимка не имеет права выдавать себя за носителя коммитов.
 */
export function commitsFromPlanTask(task: unknown): ProfileCommits | null {
  if (!task || typeof task !== 'object') return null;
  const record = task as Record<string, unknown>;
  const raw = record.commits;
  const filesRaw = record.files_changed;
  const truncatedRaw = record.commits_truncated;
  if (raw === undefined && filesRaw === undefined) return null;
  if (raw !== undefined && !Array.isArray(raw)) return null;
  if (filesRaw !== undefined && (typeof filesRaw !== 'number' || !Number.isFinite(filesRaw) || filesRaw < 0)) return null;
  if (truncatedRaw !== undefined && typeof truncatedRaw !== 'boolean') return null;
  if (Array.isArray(raw)) {
    const check = Math.min(raw.length, 50);
    for (let index = 0; index < check; index += 1) {
      const commit = raw[index] as unknown;
      if (!commit || typeof commit !== 'object' || Array.isArray(commit)) return null;
      const fields = commit as Record<string, unknown>;
      if (typeof fields.sha !== 'string' || typeof fields.subject !== 'string') return null;
    }
  }
  const list = Array.isArray(raw) ? raw : [];
  const items = commitItems(list);
  return {
    count: list.length,
    commitsKnown: Array.isArray(raw),
    changedFiles: typeof filesRaw === 'number' ? Math.trunc(filesRaw) : null,
    truncated: truncatedRaw === true,
    items
  };
}

export function resultElapsedMs(event: HubEvent | null): number | null {
  if (!event) return null;
  const working = (event as { working_ms?: unknown }).working_ms;
  if (typeof working === 'number' && Number.isFinite(working) && working > 0) return working;
  const duration = (event as { duration_ms?: unknown }).duration_ms;
  if (typeof duration === 'number' && Number.isFinite(duration) && duration > 0) return duration;
  return null;
}

/** Итог последнего хода из session_inspect: только числа, без путей и сообщений. */
export function commitsFromInspectGit(git: Json | undefined): ProfileCommits | null {
  if (!isObject(git) || git.available !== true) return null;
  const rawCount = git.commits;
  const rawFiles = git.files;
  const count = typeof rawCount === 'number' && Number.isFinite(rawCount) && rawCount >= 0 ? Math.trunc(rawCount) : null;
  const changedFiles = typeof rawFiles === 'number' && Number.isFinite(rawFiles) && rawFiles >= 0 ? Math.trunc(rawFiles) : null;
  const truncated = git.truncated === true;
  if (count === null && changedFiles === null && !truncated) return null;
  return { count: count ?? 0, commitsKnown: count !== null, changedFiles, truncated, items: [] };
}

/** Наблюдаемые числа, без вывода «более N» из флага truncated. */
export function commitsSummaryText(commits: ProfileCommits | null): string {
  if (!commits) return '';
  const parts: string[] = [];
  if (commits.commitsKnown) parts.push(commitsText(commits.count, false));
  if (commits.changedFiles !== null) parts.push(filesText(commits.changedFiles));
  return parts.join(' · ');
}

/** Отдельная пометка неполноты данных Git; флаг не означает, что коммитов больше. */
export function gitIncompleteText(commits: ProfileCommits | null): string {
  return commits?.truncated ? 'Сведения Git могут быть неполными: часть данных обрезана или не прочитана' : '';
}
