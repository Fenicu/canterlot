// Карточка решения владельца по обещанию выпуска: точная цель, версия, состав,
// критерии и разница «было → стало» с позициями без догадок по тексту чата.

export type ReleaseDiffMark = 'added' | 'removed' | 'changed' | 'context' | 'warning';

export interface ReleaseDiffLine {
  mark: ReleaseDiffMark;
  text: string;
}

export interface ReleaseMember {
  title: string;
  acceptance: string | null;
  task_id: string | null;
  revision: number | null;
}

export interface ReleasePromise {
  version: string;
  goal: string;
  tasks: ReleaseMember[];
}

/** Полезная нагрузка карточки `release_change`: так её кладёт хаб (snake_case). */
export interface ReleaseCardPayload {
  release_id?: string;
  operation?: string;
  base_revision?: number;
  reason?: string;
  before?: ReleasePromise | null;
  after?: ReleasePromise | null;
  content_hash?: string;
}

export interface ReleaseChangeView {
  operation: 'freeze' | 'change' | 'unknown';
  title: string;
  version: string;
  baseRevision: number | null;
  reason: string;
  before: ReleasePromise | null;
  after: ReleasePromise | null;
  lines: ReleaseDiffLine[];
  unchanged: number;
  /** Можно ли показать точное обещание целиком: иначе подтверждение недоступно. */
  complete: boolean;
  problem: string;
}

export type ReleaseOutcomeTone = 'done' | 'warning' | 'danger' | 'quiet';

export interface ReleaseOutcome {
  word: string;
  tone: ReleaseOutcomeTone;
  note: string;
}

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const NIL_UUID = '00000000-0000-0000-0000-000000000000';

function usableUuid(value: unknown): value is string {
  return typeof value === 'string' && UUID_PATTERN.test(value) && value.toLowerCase() !== NIL_UUID;
}

function positiveSafeInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 1;
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function memberOf(raw: unknown): ReleaseMember | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const item = record(raw);
  if (typeof item.title !== 'string' || !item.title.trim()) return null;
  if (item.acceptance !== undefined && item.acceptance !== null && typeof item.acceptance !== 'string') {
    return null;
  }
  if (item.task_id !== undefined && item.task_id !== null) {
    if (!usableUuid(item.task_id)) return null;
  }
  if (
    item.revision !== undefined &&
    item.revision !== null &&
    !positiveSafeInteger(item.revision)
  ) {
    return null;
  }
  const taskId = typeof item.task_id === 'string' ? item.task_id : null;
  const revision = typeof item.revision === 'number' ? item.revision : null;
  if ((taskId === null) !== (revision === null)) return null;
  return {
    title: item.title,
    acceptance: typeof item.acceptance === 'string' ? item.acceptance : null,
    task_id: taskId,
    revision
  };
}

function promiseOf(raw: unknown): ReleasePromise | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const item = record(raw);
  if (typeof item.version !== 'string' || !item.version.trim()) return null;
  if (typeof item.goal !== 'string' || !item.goal.trim()) return null;
  if (!Array.isArray(item.tasks)) return null;
  const tasks: ReleaseMember[] = [];
  for (const rawMember of item.tasks) {
    const member = memberOf(rawMember);
    if (!member) return null;
    tasks.push(member);
  }
  return { version: item.version, goal: item.goal, tasks };
}

function memberText(member: ReleaseMember): string {
  const parts = [member.title];
  if (member.acceptance) parts.push(`критерий: ${member.acceptance}`);
  if (member.task_id) {
    parts.push(`задача ${member.task_id}${member.revision ? `@${member.revision}` : ''}`);
  } else {
    parts.push('вручную');
  }
  return parts.join(' · ');
}

function memberKey(member: ReleaseMember): string {
  return member.task_id ? `task:${member.task_id}` : `manual:${member.title}`;
}

function sameMember(a: ReleaseMember, b: ReleaseMember): boolean {
  return (
    a.title === b.title &&
    (a.acceptance ?? '') === (b.acceptance ?? '') &&
    (a.task_id ?? '') === (b.task_id ?? '') &&
    (a.revision ?? null) === (b.revision ?? null)
  );
}

function taskLines(
  before: ReleaseMember[],
  after: ReleaseMember[]
): { lines: ReleaseDiffLine[]; unchanged: number } {
  const lines: ReleaseDiffLine[] = [];
  let unchanged = 0;
  const used = new Set<number>();
  for (let afterIndex = 0; afterIndex < after.length; afterIndex += 1) {
    const next = after[afterIndex]!;
    const key = memberKey(next);
    let index = before.findIndex(
      (old, position) => !used.has(position) && memberKey(old) === key && sameMember(old, next)
    );
    if (index < 0) {
      index = before.findIndex((old, position) => !used.has(position) && memberKey(old) === key);
    }
    if (index < 0) {
      lines.push({
        mark: 'added',
        text: `+ Позиция ${afterIndex + 1} · ${memberText(next)}`
      });
      continue;
    }
    used.add(index);
    const previous = before[index]!;
    if (sameMember(previous, next)) {
      if (index !== afterIndex) {
        lines.push({
          mark: 'changed',
          text: `Позиция ${index + 1} → ${afterIndex + 1} · ${memberText(next)}`
        });
      } else {
        unchanged += 1;
      }
    } else {
      lines.push({
        mark: 'changed',
        text: `Позиция ${index + 1} → ${afterIndex + 1}\nБыло: ${memberText(previous)}\nСтало: ${memberText(next)}`
      });
    }
  }
  before.forEach((previous, index) => {
    if (!used.has(index)) {
      lines.push({
        mark: 'removed',
        text: `− Позиция ${index + 1} · ${memberText(previous)}`
      });
    }
  });
  return { lines, unchanged };
}

function diffLines(
  before: ReleasePromise | null,
  after: ReleasePromise
): { lines: ReleaseDiffLine[]; unchanged: number } {
  if (!before) {
    const lines: ReleaseDiffLine[] = [
      { mark: 'added', text: `Версия: ${after.version}` },
      { mark: 'added', text: `Цель: ${after.goal}` }
    ];
    after.tasks.forEach((member, index) => {
      lines.push({ mark: 'added', text: `+ Позиция ${index + 1} · ${memberText(member)}` });
    });
    return { lines, unchanged: 0 };
  }
  const lines: ReleaseDiffLine[] = [];
  let unchanged = 0;
  if (before.version !== after.version) {
    lines.push({ mark: 'changed', text: `Версия: ${before.version} → ${after.version}` });
  } else {
    unchanged += 1;
  }
  if (before.goal !== after.goal) {
    lines.push({ mark: 'changed', text: `Цель: ${before.goal} → ${after.goal}` });
  } else {
    unchanged += 1;
  }
  const tasks = taskLines(before.tasks, after.tasks);
  lines.push(...tasks.lines);
  unchanged += tasks.unchanged;
  return { lines, unchanged };
}

export function releaseChangeView(payload: unknown): ReleaseChangeView {
  const raw = record(payload) as ReleaseCardPayload;
  const operation =
    raw.operation === 'freeze' ? 'freeze' : raw.operation === 'change' ? 'change' : 'unknown';
  const hasBefore = raw.before !== null && raw.before !== undefined;
  const after = promiseOf(raw.after);
  const before = promiseOf(raw.before);
  let complete = false;
  let problem = '';
  if (!usableUuid(raw.release_id)) {
    problem = 'В карточке нет корректного идентификатора выпуска.';
  } else if (!positiveSafeInteger(raw.base_revision)) {
    problem = 'В карточке нет корректной ревизии выпуска.';
  } else if (operation === 'unknown') {
    problem = 'Неизвестный вид решения по выпуску.';
  } else if (!after) {
    problem = 'В карточке не удалось разобрать новое обещание выпуска.';
  } else if (operation === 'freeze') {
    if (hasBefore) {
      problem = 'Карточка фиксации содержит лишнее прежнее обещание.';
    } else {
      complete = true;
    }
  } else if (!hasBefore || !before) {
    problem = 'В карточке не удалось разобрать прежнее обещание выпуска.';
  } else {
    complete = true;
  }
  const shownBefore = complete && operation === 'change' ? before : null;
  const shownAfter = complete ? after : null;
  const diff =
    complete && shownAfter
      ? diffLines(shownBefore, shownAfter)
      : { lines: [], unchanged: 0 };
  return {
    operation,
    title:
      operation === 'freeze' ? 'Зафиксировать выпуск' : operation === 'change' ? 'Изменить выпуск' : 'Выпуск',
    version: shownAfter?.version ?? '',
    baseRevision: positiveSafeInteger(raw.base_revision) ? raw.base_revision : null,
    reason: text(raw.reason).trim(),
    before: shownBefore,
    after: shownAfter,
    lines: diff.lines,
    unchanged: diff.unchanged,
    complete,
    problem
  };
}

export function releaseOutcome(reason: string | undefined): ReleaseOutcome {
  switch (reason) {
    case 'allowed':
    case 'applied':
      return { word: 'Применено', tone: 'done', note: '' };
    case 'declined':
      return { word: 'Отклонено', tone: 'quiet', note: 'Обещание осталось прежним.' };
    case 'release_changed':
    case 'setting_changed':
      return {
        word: 'Выпуск уже изменился',
        tone: 'warning',
        note: 'Решение относилось к другой редакции; новая редакция не изменилась.'
      };
    case 'release_closed':
      return {
        word: 'Выпуск закрыт',
        tone: 'quiet',
        note: 'Обещание уже нельзя менять в этом состоянии.'
      };
    case 'release_authority_lost':
      return {
        word: 'Нет доступа к выпуску',
        tone: 'danger',
        note: 'Сессия больше не имеет доступа к выпуску; ничего не изменено.'
      };
    case 'release_not_found':
      return { word: 'Выпуск не найден', tone: 'quiet', note: 'Ничего не изменено.' };
    case 'expired':
      return { word: 'Срок истёк', tone: 'quiet', note: 'Ничего не изменено.' };
    case 'job_failed':
    case 'invalid_payload':
    case 'release_task_conflict':
      return {
        word: 'Решение не применилось',
        tone: 'danger',
        note: 'Хаб не смог применить решение; новая редакция не изменилась.'
      };
    default:
      return { word: 'Не применено', tone: 'quiet', note: '' };
  }
}
