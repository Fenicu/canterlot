// Карточка решения владельца по обещанию выпуска: точная цель, версия, состав,
// критерии и разница «было → стало» без догадок по тексту чата.

export type ReleaseDiffMark = 'added' | 'removed' | 'changed' | 'context' | 'warning';

export interface ReleaseDiffLine {
  mark: ReleaseDiffMark;
  text: string;
}

export interface ReleaseMember {
  title?: string;
  acceptance?: string | null;
  task_id?: string | null;
  revision?: number | null;
}

export interface ReleasePromise {
  version?: string;
  goal?: string;
  tasks?: ReleaseMember[];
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
}

export type ReleaseOutcomeTone = 'done' | 'warning' | 'danger' | 'quiet';

export interface ReleaseOutcome {
  word: string;
  tone: ReleaseOutcomeTone;
  note: string;
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' ? (value as Record<string, unknown>) : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function memberOf(raw: unknown): ReleaseMember {
  const item = record(raw);
  return {
    title: text(item.title),
    acceptance: typeof item.acceptance === 'string' ? item.acceptance : null,
    task_id: typeof item.task_id === 'string' && item.task_id ? item.task_id : null,
    revision: typeof item.revision === 'number' ? item.revision : null
  };
}

function promiseOf(raw: unknown): ReleasePromise | null {
  if (!raw || typeof raw !== 'object') return null;
  const item = record(raw);
  return {
    version: text(item.version),
    goal: text(item.goal),
    tasks: Array.isArray(item.tasks) ? item.tasks.map(memberOf) : []
  };
}

function memberText(member: ReleaseMember): string {
  const parts = [member.title ?? ''];
  if (member.acceptance) parts.push(`критерий: ${member.acceptance}`);
  if (member.task_id) {
    parts.push(`задача ${member.task_id}${member.revision ? `@${member.revision}` : ''}`);
  } else {
    parts.push('вручную');
  }
  return parts.join(' · ');
}

function memberKey(member: ReleaseMember): string {
  return member.task_id ? `task:${member.task_id}` : `manual:${member.title ?? ''}`;
}

function sameMember(a: ReleaseMember, b: ReleaseMember): boolean {
  return (
    (a.title ?? '') === (b.title ?? '') &&
    (a.acceptance ?? '') === (b.acceptance ?? '') &&
    (a.task_id ?? '') === (b.task_id ?? '') &&
    (a.revision ?? null) === (b.revision ?? null)
  );
}

function taskLines(before: ReleaseMember[], after: ReleaseMember[]): { lines: ReleaseDiffLine[]; unchanged: number } {
  const lines: ReleaseDiffLine[] = [];
  let unchanged = 0;
  const used = new Set<number>();
  for (const next of after) {
    const key = memberKey(next);
    let index = before.findIndex((old, position) => !used.has(position) && memberKey(old) === key);
    if (index < 0 && next.task_id) {
      index = before.findIndex((old, position) => !used.has(position) && old.task_id === next.task_id);
    }
    if (index < 0) {
      lines.push({ mark: 'added', text: `+ ${memberText(next)}` });
      continue;
    }
    used.add(index);
    const previous = before[index]!;
    if (sameMember(previous, next)) {
      unchanged += 1;
    } else {
      lines.push({
        mark: 'changed',
        text: `Было: ${memberText(previous)}\nСтало: ${memberText(next)}`
      });
    }
  }
  before.forEach((previous, index) => {
    if (!used.has(index)) {
      lines.push({ mark: 'removed', text: `− ${memberText(previous)}` });
    }
  });
  return { lines, unchanged };
}

function diffLines(before: ReleasePromise | null, after: ReleasePromise): { lines: ReleaseDiffLine[]; unchanged: number } {
  if (!before) {
    const lines: ReleaseDiffLine[] = [
      { mark: 'added', text: `Версия: ${after.version ?? ''}` },
      { mark: 'added', text: `Цель: ${after.goal ?? ''}` }
    ];
    for (const member of after.tasks ?? []) {
      lines.push({ mark: 'added', text: `+ ${memberText(member)}` });
    }
    return { lines, unchanged: 0 };
  }
  const lines: ReleaseDiffLine[] = [];
  let unchanged = 0;
  if ((before.version ?? '') !== (after.version ?? '')) {
    lines.push({ mark: 'changed', text: `Версия: ${before.version ?? ''} → ${after.version ?? ''}` });
  } else {
    unchanged += 1;
  }
  if ((before.goal ?? '') !== (after.goal ?? '')) {
    lines.push({ mark: 'changed', text: `Цель: ${before.goal ?? ''} → ${after.goal ?? ''}` });
  } else {
    unchanged += 1;
  }
  const tasks = taskLines(before.tasks ?? [], after.tasks ?? []);
  lines.push(...tasks.lines);
  unchanged += tasks.unchanged;
  return { lines, unchanged };
}

export function releaseChangeView(payload: unknown): ReleaseChangeView {
  const raw = record(payload) as ReleaseCardPayload;
  const operation = raw.operation === 'freeze' ? 'freeze' : raw.operation === 'change' ? 'change' : 'unknown';
  const before = promiseOf(raw.before);
  const after = promiseOf(raw.after);
  const diff = after ? diffLines(before, after) : { lines: [], unchanged: 0 };
  return {
    operation,
    title: operation === 'freeze' ? 'Зафиксировать выпуск' : operation === 'change' ? 'Изменить выпуск' : 'Выпуск',
    version: after?.version ?? '',
    baseRevision: typeof raw.base_revision === 'number' ? raw.base_revision : null,
    reason: text(raw.reason).trim(),
    before,
    after,
    lines: diff.lines,
    unchanged: diff.unchanged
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
