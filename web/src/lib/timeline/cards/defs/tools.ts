// Навыки, Taiga, Context7, вопрос владельцу, субагент и служебные вызовы.
import { bool, isObject, list, num, obj, str, strings, type Json, type JsonObject } from '../json';
import { clip, say } from '../copy';
import { resultIncomplete } from '../receipt';
import { mcpOperationName } from './mcpOps';
import type { CardCall, CardLogic } from '../types';

/* ------------------------------------------------------------------ навык */

export interface SkillData {
  name: string;
  /** Плагин или набор навыков: `superpowers` у `superpowers:brainstorming`. */
  plugin: string;
  /** Аргументы вызова навыка (Claude Code `args`). */
  args: string;
}

export const skill: CardLogic<SkillData> = {
  noise: true,
  label: 'Навык',
  parse(call) {
    const raw = (str(call.input.skill) || str(call.input.name) || call.argument).trim();
    if (!raw) return null;
    const colon = raw.lastIndexOf(':');
    const args = call.input.args;
    return {
      name: raw.slice(colon + 1).trim(),
      plugin: colon > 0 ? raw.slice(0, colon) : '',
      args: (typeof args === 'string' ? args : args === undefined || args === null ? '' : JSON.stringify(args)).trim()
    };
  },
  summary: (_call, data) => `Навык: ${data.name}`
};

/* ------------------------------------------------------------------ Taiga */

const ENTITIES: Record<string, [string, string, string, string, string, string]> = {
  // винительный, родительный, именительный, родительный множественного, дательный, творительный
  userstory: ['историю', 'истории', 'история', 'историй', 'истории', 'историей'],
  task: ['задачу', 'задачи', 'задача', 'задач', 'задаче', 'задачей'],
  issue: ['запрос', 'запроса', 'запрос', 'запросов', 'запросу', 'запросом'],
  epic: ['эпик', 'эпика', 'эпик', 'эпиков', 'эпику', 'эпиком'],
  sprint: ['спринт', 'спринта', 'спринт', 'спринтов', 'спринту', 'спринтом'],
  project: ['проект', 'проекта', 'проект', 'проектов', 'проекту', 'проектом'],
  wiki: ['страницу вики', 'страницы вики', 'страница вики', 'страниц вики', 'странице вики', 'страницей вики'],
  comment: ['комментарий', 'комментария', 'комментарий', 'комментариев', 'комментарию', 'комментарием']
};

/** Винительный, родительный и родительный множественного для счёта созданных записей. */
const CREATED_FORMS: Record<string, [string, string, string]> = {
  userstory: ['историю', 'истории', 'историй'],
  task: ['задачу', 'задачи', 'задач'],
  issue: ['запрос', 'запроса', 'запросов'],
  epic: ['эпик', 'эпика', 'эпиков'],
  sprint: ['спринт', 'спринта', 'спринтов'],
  wiki: ['страницу вики', 'страницы вики', 'страниц вики'],
  project: ['проект', 'проекта', 'проектов']
};

const LIST_HEAD: Record<string, string> = {
  userstory: 'истории',
  task: 'задачи',
  issue: 'запросы',
  epic: 'эпики',
  sprint: 'спринты',
  wiki: 'страницы вики',
  project: 'проекты'
};

export type TaigaKind = 'get' | 'create' | 'update' | 'delete' | 'list' | 'search' | 'bulk' | 'comment_add' | 'comment_list' | 'link' | 'other';

export interface TaigaRow {
  ref: string;
  subject: string;
  status: string;
  assigned: string;
  kind: string;
  url: string;
}

export interface TaigaComment {
  author: string;
  text: string;
}

export interface TaigaData {
  kind: TaigaKind;
  entity: string;
  verb: string;
  ref: string;
  subject: string;
  status: string;
  assigned: string;
  sprint: string;
  points: string;
  blocked: boolean;
  blockedWord: string;
  target: string;
  url: string;
  query: string;
  rows: TaigaRow[];
  created: TaigaRow[];
  failed: number;
  total: number | null;
  changes: string[];
  comment: string;
  lastComment: TaigaComment | null;
  totalComments: number;
  hint: string;
  error: string;
  from: TaigaRow | null;
  to: TaigaRow | null;
  remove: boolean;
}

function refOf(...values: unknown[]): string {
  for (const value of values) {
    if (typeof value === 'number' && Number.isFinite(value)) return String(value);
    if (typeof value === 'string' && /^#?\d+$/.test(value.trim())) return value.trim().replace(/^#/, '');
  }
  return '';
}

function textOf(...values: unknown[]): string {
  for (const value of values) if (typeof value === 'string' && value.trim()) return value.trim();
  return '';
}

/** `story` и `milestone` — другие имена тех же записей Taiga. */
export function taigaEntity(value: string): string {
  const word = value.trim().toLowerCase();
  if (word === 'userstory' || word === 'story' || word === 'userstories') return 'userstory';
  if (word === 'milestone' || word === 'milestones') return 'sprint';
  if (word === 'task' || word === 'issue' || word === 'epic' || word === 'sprint' || word === 'project' || word === 'wiki' || word === 'comment') return word;
  return '';
}

/** Адрес из ответа Taiga: поле `permalink`/`url` или первая ссылка в тексте. */
export function taigaUrl(answer: JsonObject | null, text: string): string {
  const field = str(answer?.permalink) || str(answer?.url) || str(answer?.link);
  if (/^https?:\/\//.test(field)) return field;
  const found = text.match(/https?:\/\/[^\s"'<>)\]]+/g) ?? [];
  return found.find((url) => /\/(us|task|issue|epic|wiki)\//.test(url)) ?? found[0] ?? '';
}

function pointsWord(value: number): string {
  const mod10 = Math.abs(value) % 10;
  const mod100 = Math.abs(value) % 100;
  if (mod10 === 1 && mod100 !== 11) return 'очко';
  if (mod10 >= 2 && mod10 <= 4 && (mod100 < 10 || mod100 >= 20)) return 'очка';
  return 'очков';
}

function pointsText(value: Json | undefined): string {
  if (typeof value === 'number' && Number.isFinite(value)) return `${value} ${pointsWord(value)}`;
  if (isObject(value)) {
    return Object.entries(value)
      .map(([role, point]) => {
        const text = typeof point === 'number' ? String(point) : str(point);
        return text ? `${role} ${text}` : '';
      })
      .filter(Boolean)
      .join(', ');
  }
  return typeof value === 'string' ? value.trim() : '';
}

function statusOf(raw: JsonObject, entity: string): string {
  const status = str(raw.status);
  if (status) return status;
  if (entity === 'sprint') {
    const closed = bool(raw.closed);
    if (closed !== null) return closed ? 'закрыт' : 'открыт';
  }
  return '';
}

function assignedOf(raw: JsonObject): string {
  return textOf(raw.assigned_to, strings(raw.assigned_users).join(', '));
}

function blockedWord(entity: string): string {
  return entity === 'issue' || entity === 'epic' ? 'заблокирован' : 'заблокирована';
}

function rowOf(entity: string, raw: JsonObject): TaigaRow {
  return {
    ref: refOf(raw.ref),
    subject: textOf(raw.subject, raw.name, raw.slug, raw.title),
    status: statusOf(raw, entity),
    assigned: assignedOf(raw),
    kind: entity,
    url: taigaUrl(raw, '')
  };
}

function mainRow(entity: string, input: JsonObject, answer: JsonObject | null, url: string): TaigaRow {
  return {
    ref: refOf(input.ref, input.object_ref, answer?.ref, input.number),
    subject: textOf(answer?.subject, input.subject, answer?.name, input.name, answer?.slug, input.slug),
    status: textOf(answer?.status, typeof input.status === 'string' ? input.status : '') || (answer ? statusOf(answer, entity) : ''),
    assigned: assignedOf(answer ?? {}) || assignedOf(input),
    kind: entity,
    url
  };
}

function pluralWord(entity: string, count: number): string {
  const forms = CREATED_FORMS[entity];
  if (!forms) return 'записей';
  const mod10 = count % 10;
  const mod100 = count % 100;
  if (mod10 === 1 && mod100 !== 11) return forms[0];
  if (mod10 >= 2 && mod10 <= 4 && (mod100 < 10 || mod100 >= 20)) return forms[1];
  return forms[2];
}

function errorLine(output: string): string {
  const line = output.split('\n').map((part) => part.trim()).find(Boolean) ?? '';
  return line.replace(/^(?:error|taiga_error|mcp_error):\s*/i, '').trim();
}

/** Правки из входа вызова: владелец читает с телефона, что именно изменилось. */
function changesOf(input: JsonObject, answer: JsonObject | null): string[] {
  const changes: string[] = [];
  const has = (key: string) => Object.hasOwn(input, key) && input[key] !== undefined && input[key] !== null;
  const answerName = (key: string) => textOf(answer?.[key]);
  const named = (key: string, fallback = 'изменено') => answerName(key) || textOf(input[key]) || fallback;

  if (has('status')) changes.push(`статус → ${named('status')}`);
  if (has('assigned_to')) {
    const value = input.assigned_to;
    changes.push(value === '' ? 'сняла исполнителя' : `исполнитель → ${named('assigned_to')}`);
  }
  if (has('assigned_users')) {
    const names = strings(input.assigned_users);
    changes.push(names.length > 0 ? `исполнители → ${names.join(', ')}` : 'сняла исполнителей');
  }
  if (has('sprint')) {
    const value = textOf(input.sprint);
    changes.push(value ? `спринт → ${value}` : 'убрала из спринта');
  }
  if (has('subject')) changes.push(`тема → «${textOf(input.subject)}»`);
  if (has('description')) changes.push('описание изменено');
  if (has('append_description')) changes.push('описание дополнено');
  if (has('tags')) {
    const tags = strings(input.tags);
    changes.push(tags.length > 0 ? `теги → ${tags.join(', ')}` : 'сняла теги');
  }
  if (has('add_tags')) {
    const tags = strings(input.add_tags);
    if (tags.length > 0) changes.push(`добавила теги: ${tags.join(', ')}`);
  }
  if (has('points')) {
    const points = pointsText(input.points);
    if (points) changes.push(`очки → ${points}`);
  }
  if (has('estimate')) {
    const estimate = num(input.estimate);
    if (estimate !== null) changes.push(`оценка → ${estimate}`);
  }
  if (has('role')) {
    const role = textOf(input.role);
    if (role) changes.push(`роль → ${role}`);
  }
  if (has('priority')) changes.push(`приоритет → ${named('priority')}`);
  if (has('severity')) changes.push(`важность → ${named('severity')}`);
  if (has('type')) changes.push(`тип → ${named('type')}`);
  if (has('due_date')) {
    const date = textOf(input.due_date);
    changes.push(date ? `срок → ${date}` : 'сняла срок');
  }
  if (has('is_blocked')) changes.push(bool(input.is_blocked) === true ? 'заблокировала' : 'разблокировала');
  if (has('blocked_note')) {
    changes.push(textOf(input.blocked_note) ? 'заметка о блокировке' : 'сняла заметку о блокировке');
  }
  if (has('user_story')) {
    const ref = refOf(input.user_story);
    if (ref) changes.push(`история → #${ref}`);
  }
  if (has('epic')) {
    const epic = textOf(input.epic);
    changes.push(epic ? `эпик → «${epic}»` : 'убрала из эпика');
  }
  if (has('client_requirement')) changes.push(`требование клиента: ${bool(input.client_requirement) ? 'да' : 'нет'}`);
  if (has('team_requirement')) changes.push(`требование команды: ${bool(input.team_requirement) ? 'да' : 'нет'}`);
  if (has('color')) changes.push(`цвет → ${textOf(input.color)}`);
  if (has('name')) changes.push(`название → «${textOf(input.name)}»`);
  if (has('closed')) changes.push(bool(input.closed) === true ? 'закрыла спринт' : 'открыла спринт');
  if (has('estimated_start')) changes.push(`начало → ${textOf(input.estimated_start)}`);
  if (has('estimated_finish')) changes.push(`конец → ${textOf(input.estimated_finish)}`);
  if (has('content')) changes.push('содержимое изменено');
  if (has('backlog_order')) {
    const order = num(input.backlog_order);
    if (order !== null) changes.push(`порядок в бэклоге → ${order}`);
  }
  return changes;
}

function listModifiers(call: CardCall, data: TaigaData): string[] {
  const input = call.input;
  const mods: string[] = [];
  if (data.entity === 'userstory') {
    const sprint = textOf(input.sprint);
    if (sprint) mods.push(`спринта «${clip(sprint, 40)}»`);
    if (bool(input.in_backlog) === true) mods.push('бэклога');
  }
  if (data.entity === 'task') {
    const sprint = textOf(input.sprint);
    if (sprint) mods.push(`спринта «${clip(sprint, 40)}»`);
    const story = refOf(input.user_story);
    if (story) mods.push(`истории #${story}`);
  }
  const status = textOf(input.status);
  if (status) mods.push(`со статусом «${clip(status, 40)}»`);
  const assigned = textOf(input.assigned_to);
  if (assigned) mods.push(`исполнителя «${clip(assigned, 40)}»`);
  const epic = textOf(input.epic);
  if (epic) mods.push(`эпика «${clip(epic, 40)}»`);
  const tags = strings(input.tags);
  if (tags.length > 0) mods.push(`с тегами ${tags.join(', ')}`);
  const priority = textOf(input.priority);
  if (priority) mods.push(`с приоритетом «${clip(priority, 40)}»`);
  const severity = textOf(input.severity);
  if (severity) mods.push(`с важностью «${clip(severity, 40)}»`);
  const type = textOf(input.type);
  if (type) mods.push(`с типом «${clip(type, 40)}»`);
  return mods;
}

function listSummary(call: CardCall, data: TaigaData): string {
  const head = LIST_HEAD[data.entity] ?? 'записи';
  if (data.entity === 'sprint') {
    const closed = bool(call.input.closed);
    if (closed === true) return `закрытые спринты${data.total !== null ? `: ${data.total}` : ''}`;
    if (closed === false) return `открытые спринты${data.total !== null ? `: ${data.total}` : ''}`;
  }
  const mods = listModifiers(call, data);
  const text = mods.length > 0 ? `${head} ${mods.join(' ')}` : head;
  return data.total !== null ? `${text}: ${data.total}` : `список ${ENTITIES[data.entity]?.[3] ?? 'записей'}`;
}

function linkSummary(data: TaigaData, she: boolean): string {
  if (!data.from?.ref || !data.to?.ref) return 'связь записей';
  const fromForms = ENTITIES[data.from.kind];
  const toForms = ENTITIES[data.to.kind];
  const fromRef = `#${data.from.ref}`;
  const toRef = `#${data.to.ref}`;
  if (data.remove) {
    const from = fromForms?.[1] ?? 'записи';
    const to = toForms?.[5] ?? 'записью';
    return she ? `сняла связь ${from} ${fromRef} с ${to} ${toRef}` : `снятие связи ${from} ${fromRef} с ${to} ${toRef}`;
  }
  const from = fromForms?.[0] ?? 'запись';
  const to = toForms?.[5] ?? 'записью';
  return she ? `связала ${from} ${fromRef} с ${to} ${toRef}` : `связь ${fromForms?.[1] ?? 'записи'} ${fromRef} с ${to} ${toRef}`;
}

function linkRow(raw: JsonObject, ref: unknown, kind: string): TaigaRow | null {
  const value = refOf(raw.ref, ref);
  if (!value) return null;
  return {
    ref: value,
    subject: str(raw.subject),
    status: '',
    assigned: '',
    kind: taigaEntity(str(raw.kind)) || kind,
    url: taigaUrl(raw, '')
  };
}

export const taiga: CardLogic<TaigaData> = {
  label: 'Taiga',
  parse(call) {
    const op = call.id.slice('taiga.'.length);
    const match = /^(userstory|story|task|issue|epic|sprint|milestone|project|wiki)s?_(\w+)$/.exec(op);
    const input = call.input;
    const answer = call.answer;
    const query = str(input.query) || str(input.text) || str(input.q);
    const target = taigaEntity(str(input.resource) || str(input.object_type) || str(input.type) || str(input.entity) || str(input.content_type));
    let entity = taigaEntity(match?.[1] ?? '');
    let verb = match?.[2] ?? op;
    let kind: TaigaKind = 'other';
    if (op === 'search') {
      verb = 'search';
      kind = 'search';
    } else if (op === 'link') {
      verb = 'link';
      kind = 'link';
    } else if (op === 'comment_add' || op === 'comment_list') {
      entity = 'comment';
      verb = op === 'comment_add' ? 'add' : 'list';
      kind = op as TaigaKind;
    } else if (op === 'bulk_create') {
      entity = taigaEntity(str(input.resource)) || 'task';
      verb = 'create';
      kind = 'bulk';
    } else if (verb === 'get') kind = 'get';
    else if (verb === 'list') kind = 'list';
    else if (verb === 'create' || verb === 'add') kind = 'create';
    else if (verb === 'update' || verb === 'edit' || verb === 'patch') kind = 'update';
    else if (verb === 'delete') kind = 'delete';

    const url = taigaUrl(answer, call.output);
    const data: TaigaData = {
      kind,
      entity,
      verb,
      ref: refOf(input.ref, input.object_ref, answer?.ref, input.number),
      subject: textOf(answer?.subject, input.subject, answer?.name, input.name, answer?.slug, input.slug),
      status: textOf(answer?.status, typeof input.status === 'string' ? input.status : '') || (answer ? statusOf(answer, entity) : ''),
      assigned: assignedOf(answer ?? {}) || assignedOf(input),
      sprint: textOf(answer?.sprint, input.sprint),
      points: pointsText(answer?.points ?? input.points),
      blocked: bool(answer?.is_blocked) === true,
      blockedWord: blockedWord(entity),
      target,
      url,
      query,
      rows: [],
      created: [],
      failed: 0,
      total: null,
      changes: [],
      comment: '',
      lastComment: null,
      totalComments: 0,
      hint: str(answer?.hint),
      error: call.state === 'error' ? errorLine(call.output) : '',
      from: null,
      to: null,
      remove: input.remove === true
    };

    if (kind === 'get' && answer && (data.ref || data.subject || data.status)) data.rows = [mainRow(entity, input, answer, url)];
    if (kind === 'create') {
      const created = mainRow(entity, input, answer, url);
      if (created.ref || created.subject) data.rows = [created];
    }
    // Список правок называет случившееся: у ходящего, сорванного и оборванного вызова его нет.
    if (kind === 'update' && call.state === 'done') data.changes = changesOf(input, answer);
    if (kind === 'list') {
      const items = list(answer?.items).filter(isObject);
      data.rows = items.map((item) => rowOf(entity, item));
      data.total = answer ? (num(answer.total) ?? data.rows.length) : null;
    }
    if (kind === 'search') {
      const buckets: [string, string][] = [
        ['userstories', 'userstory'],
        ['tasks', 'task'],
        ['issues', 'issue'],
        ['epics', 'epic'],
        ['wikipages', 'wiki']
      ];
      data.rows = buckets.flatMap(([key, bucket]) => list(answer?.[key]).filter(isObject).map((item) => rowOf(bucket, item)));
      data.total = answer ? (num(answer.count) ?? data.rows.length) : null;
    }
    if (kind === 'bulk') {
      data.created = list(answer?.created).filter(isObject).map((item) => rowOf(entity, item));
      data.failed = list(answer?.failed).length;
      data.total = answer ? data.created.length : null;
    }
    if (kind === 'comment_add') {
      data.comment = str(input.comment) || str(input.text);
      data.totalComments = data.comment ? 1 : 0;
    }
    if (kind === 'comment_list') {
      const items = list(answer?.items).filter(isObject);
      const comments = items
        .map((item) => ({ author: str(item.author), text: str(item.comment) }))
        .filter((item) => item.text !== '');
      data.totalComments = answer ? (num(answer.total) ?? comments.length) : 0;
      data.lastComment = comments.at(-1) ?? null;
    }
    if (kind === 'link') {
      data.from = linkRow(obj(answer?.from), input.from, '');
      data.to = linkRow(obj(answer?.to), input.to, '');
    }
    if (entity === 'comment' && kind === 'comment_add') data.totalComments = 1;
    if (kind === 'get') data.totalComments = num(answer?.total_comments) ?? 0;
    return data;
  },
  summary(call, data) {
    const forms = ENTITIES[data.entity];
    const ref = data.ref ? ` #${data.ref}` : '';
    const subject = data.subject ? ` «${clip(data.subject, 60)}»` : '';
    // Прошедшее время — только готовому вызову: ход, ошибка и обрыв называют запись безлично.
    const she = call.voice === 'she' && call.state === 'done';
    let text: string;
    if (data.kind === 'list') {
      text = listSummary(call, data);
    } else if (data.kind === 'search') {
      text = data.query ? `поиск «${clip(data.query, 60)}»${data.total !== null ? `: ${data.total}` : ''}` : 'поиск';
    } else if (data.kind === 'bulk') {
      const count = data.created.length;
      text = she ? `создала ${count} ${pluralWord(data.entity, count)}` : `создание: ${count} ${pluralWord(data.entity, count)}`;
    } else if (data.kind === 'comment_add' || data.kind === 'comment_list') {
      const about = data.target ? `${ENTITIES[data.target]?.[4] ?? 'записи'}${ref}` : ref.trim() || 'записи';
      text = data.kind === 'comment_list'
        ? `комментарии к ${about}${data.totalComments > 0 ? `: ${data.totalComments}` : ''}`
        : `комментарий к ${about}`;
    } else if (data.kind === 'link') {
      text = linkSummary(data, she);
    } else if (data.kind === 'get') {
      text = she ? `открыла ${forms?.[0] ?? 'запись'}${ref}${subject}` : `${forms?.[2] ?? 'запись'}${ref}${subject}`;
    } else if (data.kind === 'create') {
      text = she
        ? `создала ${forms?.[0] ?? 'запись'}${ref}${subject}`
        : `новая ${forms?.[2] ?? 'запись'}${ref}${subject}`.replace(/^новая (эпик|спринт|проект|запрос|комментарий)/, 'новый $1');
    } else if (data.kind === 'update') {
      text = she ? `обновила ${forms?.[0] ?? 'запись'}${ref}${subject}` : `обновление ${forms?.[1] ?? 'записи'}${ref}${subject}`;
    } else if (data.kind === 'delete') {
      text = she ? `удалила ${forms?.[0] ?? 'запись'}${ref}` : `удаление ${forms?.[1] ?? 'записи'}${ref}`;
    } else if (forms) {
      if (data.verb === 'schema') text = `схема ${forms[1]}`;
      else text = `${forms[2]}${ref}${subject}`;
    } else if (data.verb === 'stats') text = 'статистика';
    else if (data.verb === 'whoami') text = 'профиль';
    else text = data.verb.replace(/_/g, ' ') || 'вызов';
    return `Taiga · ${text}`;
  }
};

/* ------------------------------------------------------------------ Context7 */

export type DocsAction =
  | 'resolve'
  | 'docs'
  | 'read'
  | 'grep'
  | 'glob'
  | 'find'
  | 'upgrade'
  | 'feedback'
  | 'calls'
  | 'callees'
  | 'trace'
  | 'search'
  | 'impact'
  | 'map'
  | 'diff';

export interface DocsCandidate {
  title: string;
  id: string;
  description: string;
  /** Всего сниппетов у библиотеки по данным ответа; отсутствие числа — не ноль. */
  snippets: number | null;
  reputation: string;
  benchmark: string;
  /** Релевантность или место показываем только если их прислал сам ответ. */
  relevance: string;
  rank: string;
}

export interface DocsSection {
  title: string;
}

export interface DocsExample {
  lang: string;
  code: string;
  source: string;
  /** Код сокращён границами карточки; полный текст остаётся в раскрытии. */
  truncated: boolean;
  /** В коде скрыты небезопасные части URL или похожие на секреты значения. */
  redacted: boolean;
}

export interface DocsData {
  library: string;
  topic: string;
  resolving: boolean;
  action: DocsAction;
  repo: string;
  file: string;
  offset: number | null;
  pattern: string;
  path: string;
  operation: string;
  symbol: string;
  fromVersion: string;
  toVersion: string;
  from: string;
  to: string;
  query: string;
  candidates: DocsCandidate[];
  sections: DocsSection[];
  examples: DocsExample[];
  /** Сколько примеров реально вернул ответ; `null`, если ответ не разобран целиком. */
  exampleTotal: number | null;
  /** Всего сниппетов библиотеки из шапки ответа; не путать с числом примеров ответа. */
  snippetTotal: number | null;
  reputation: string;
  benchmark: string;
  requestedVersion: string;
  servedVersion: string;
  error: string;
  /** Нативный ответ инструмента неполон: счётчики и фрагменты нельзя считать полными. */
  incomplete: boolean;
}

const DOCS_PARSE_CHARS = 200_000;
const DOCS_PARSE_LINES = 4000;
const DOCS_CANDIDATES_PARSE = 32;
const DOCS_SECTIONS_PARSE = 64;
const DOCS_EXAMPLES_PARSE = 32;
const DOCS_EXAMPLE_LINES = 20;
const DOCS_EXAMPLE_CHARS = 1200;
export const CONTEXT7_MAX_SECTIONS = 12;
export const CONTEXT7_MAX_EXAMPLES = 4;

function libraryName(id: string): string {
  const parts = id.split('/').filter(Boolean);
  return parts.at(-1) ?? id;
}

/**
 * Строку ленты не должны уносить переводы строк, query-строки URL и явные секреты из входа.
 * Чистим только ограниченное начало: в обрезанный вывод всё равно попадает оно одно,
 * а общий поиск `?key=` по длинному входу без пробелов квадратично буксует на телефоне.
 * `?` в glob и regex запроса за URL не считаем — query срезаем лишь после схемы URL.
 */
function cleanSubject(raw: string): string {
  let text = raw.replace(/\s+/g, ' ').trim().slice(0, 256);
  // Userinfo (`https://user:pass@host/…`) в строке ленты не нужен.
  text = text.replace(/([a-z][a-z0-9+.-]*:\/\/)[^\s/@:]+(?::[^\s/@]*)?@/gi, '$1');
  text = text.replace(/([a-z][a-z0-9+.-]*:\/\/[^\s?#]*)(?:[?#][^\s]*)?/gi, '$1');
  // Значение явного секрета и всё, что идёт за ним, не показываем: у Authorization
  // после `Bearer` идёт ещё сам токен, одним словом тут не обойтись.
  const credentials = /\b(password|passwd|secret|token|api[_-]?key|authorization)\b\s*[:=]/i.exec(text);
  if (credentials) text = `${text.slice(0, credentials.index)}${credentials[1]}: …`;
  return text;
}

function subject(raw: string, max = 60): string {
  return clip(cleanSubject(raw), max);
}

function baseName(raw: string): string {
  const clean = cleanSubject(raw).split(/[?#]/)[0] ?? '';
  const parts = clean.split(/[\\/]+/).filter(Boolean);
  return parts.at(-1) ?? '';
}

function cleanSource(raw: string): string {
  const cleaned = cleanSubject(raw);
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(cleaned)) {
    try {
      const url = new URL(cleaned);
      url.username = '';
      url.password = '';
      url.search = '';
      url.hash = '';
      return clip(url.href, 200);
    } catch {
      return clip(cleaned, 200);
    }
  }
  return clip(cleaned, 200);
}

function sanitizeSnippetUrl(raw: string): string | null {
  try {
    const url = new URL(raw);
    url.username = '';
    url.password = '';
    url.search = '';
    url.hash = '';
    return url.href;
  } catch {
    return null;
  }
}

const SENSITIVE_SEGMENTS = new Set([
  'password',
  'passwd',
  'passphrase',
  'secret',
  'secrets',
  'token',
  'tokens',
  'credential',
  'credentials',
  'authorization',
  'bearer'
]);
const SENSITIVE_KEY_PREFIXES = new Set([
  'api',
  'access',
  'private',
  'secret',
  'client',
  'auth',
  'credential',
  'credentials',
  'oauth',
  'session',
  'account',
  'refresh',
  'bearer',
  'personal',
  'admin',
  'root',
  'master',
  'db',
  'database'
]);
const SENSITIVE_COMPOUND_KEY = /^(?:api|access|private|secret|client|auth|credential|credentials|oauth|session|account|refresh|bearer|personal|admin|root|master|db|database)key$/;
const SENSITIVE_ROOTS = ['password', 'passwd', 'passphrase', 'secret', 'token', 'credential', 'authorization', 'bearer'];
const SENSITIVE_COMPACT_SUFFIX = /^(?:s|es|id|ids|name|names|value|values|key|keys|hash|header|headers|string|str|text|field|fields|env|config|data|file|path|url|uri|length|size|count|expiry|expires|type|source|pool|store|manager|provider|client|server|service|code|token|secret|password|passwd)?$/;

function splitSnippetIdentifier(identifier: string): string[] {
  const spaced = identifier
    .replace(/([A-Z]+)([A-Z][a-z])/g, '$1 $2')
    .replace(/([a-z0-9])([A-Z])/g, '$1 $2');
  return spaced
    .split(/[^A-Za-z0-9]+/)
    .filter(Boolean)
    .map((part) => part.toLowerCase().replace(/\d+$/, ''))
    .filter(Boolean);
}

function isSensitiveSnippetIdentifier(identifier: string): boolean {
  const parts = splitSnippetIdentifier(identifier);
  if (parts.some((part) => SENSITIVE_SEGMENTS.has(part))) return true;
  if (parts.includes('key') && parts.some((part) => part !== 'key' && SENSITIVE_KEY_PREFIXES.has(part))) return true;
  const compact = identifier.toLowerCase().replace(/[^a-z0-9]/g, '');
  if (SENSITIVE_COMPOUND_KEY.test(compact)) return true;
  for (const root of SENSITIVE_ROOTS) {
    if (compact === root || compact === `${root}s`) return true;
    if (compact.endsWith(root)) {
      const prefix = compact.slice(0, -root.length);
      if (prefix.length >= 2) return true;
    }
    if (compact.startsWith(root)) {
      const suffix = compact.slice(root.length);
      if (SENSITIVE_COMPACT_SUFFIX.test(suffix)) return true;
    }
  }
  return false;
}

function isSensitiveSnippetLine(line: string): boolean {
  for (const identifier of line.match(/[A-Za-z][A-Za-z0-9_-]*/g) ?? []) {
    if (isSensitiveSnippetIdentifier(identifier)) return true;
  }
  return false;
}

/** Убирает из удобного фрагмента небезопасные части ссылок и закрыто скрывает подозрительные строки. */
function sanitizeSnippetLine(line: string): { text: string; redacted: boolean; blocked: boolean } {
  if (isSensitiveSnippetLine(line)) return { text: '…', redacted: true, blocked: true };
  let redacted = false;
  let blocked = false;
  const text = line.replace(/\b[a-z][a-z0-9+.-]*:\/\/[^\s"'`<>]+/gi, (match) => {
    const tail = /[.,;:!?]+$/.exec(match)?.[0] ?? '';
    const core = tail ? match.slice(0, -tail.length) : match;
    const safe = sanitizeSnippetUrl(core);
    if (safe === null) {
      redacted = true;
      blocked = true;
      return match;
    }
    if (safe + tail !== match) redacted = true;
    return safe + tail;
  });
  if (blocked) return { text: '…', redacted: true, blocked: true };
  return { text, redacted, blocked: false };
}

function cleanError(output: string): string {
  const line = output.slice(0, 4096).split('\n').find((part) => part.trim())?.trim() ?? '';
  const match = /^([a-z_]+):\s*(.+)$/.exec(line);
  return subject(match?.[2] ?? line, 160);
}

function reputationLabel(value: string): string {
  const lower = value.trim().toLowerCase();
  if (lower === 'high' || lower === 'высокая') return 'высокая';
  if (lower === 'medium' || lower === 'средняя') return 'средняя';
  if (lower === 'low' || lower === 'низкая') return 'низкая';
  return subject(value, 40);
}

/** Целое из поля ответа; «примерно» и диапазоны не превращаем в число. */
function intValue(raw: string): number | null {
  const match = /^(\d[\d\s,_]*)/.exec(raw.trim());
  if (!match) return null;
  const digits = match[1]!.replace(/\D/g, '');
  if (!digits) return null;
  const value = Number.parseInt(digits, 10);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

function fieldOf(line: string): { key: string; value: string } | null {
  const trimmed = line.trim();
  if (!trimmed) return null;
  const withoutBullet = trimmed.replace(/^(?:[-*]|\d+[.)])\s+/, '');
  const field = /^([A-Za-z][A-Za-z0-9 _-]*?)\s*:\s*(.*)$/.exec(withoutBullet);
  if (!field) return null;
  return { key: field[1]!.trim().toLowerCase().replace(/[\s_-]+/g, ' '), value: field[2]!.trim() };
}

function parseResolveCandidates(output: string): DocsCandidate[] {
  if (!output) return [];
  const lines = output.slice(0, DOCS_PARSE_CHARS).split('\n').slice(0, DOCS_PARSE_LINES);
  const candidates: DocsCandidate[] = [];
  let current: DocsCandidate | null = null;
  const blank = (): DocsCandidate => ({ title: '', id: '', description: '', snippets: null, reputation: '', benchmark: '', relevance: '', rank: '' });
  for (const rawLine of lines) {
    const field = fieldOf(rawLine);
    if (!field) continue;
    const { key, value } = field;
    if (key === 'title' || key === 'name') {
      if (current && (current.title || current.id)) {
        candidates.push(current);
        current = null;
        if (candidates.length >= DOCS_CANDIDATES_PARSE) break;
      }
      if (!current) current = blank();
      current.title = subject(value, 80);
      continue;
    }
    if (key === 'context7 compatible library id' || key === 'context7-compatible library id' || key === 'library id' || key === 'context7compatiblelibraryid') {
      if (!current) current = blank();
      current.id = subject(value, 160);
      continue;
    }
    if (!current) continue;
    switch (key) {
      case 'description':
        current.description = subject(value, 200);
        break;
      case 'code snippets':
      case 'total snippets':
      case 'snippets':
        current.snippets = intValue(value);
        break;
      case 'source reputation':
      case 'reputation':
        current.reputation = reputationLabel(value);
        break;
      case 'benchmark score':
      case 'benchmark':
        current.benchmark = subject(value, 24);
        break;
      case 'relevance':
      case 'relevance score':
        current.relevance = subject(value, 24);
        break;
      case 'rank':
        current.rank = subject(value, 24);
        break;
      default:
        break;
    }
  }
  if (current && (current.title || current.id)) candidates.push(current);
  return candidates.filter((item) => item.title || item.id).slice(0, DOCS_CANDIDATES_PARSE);
}

function fenceOpen(line: string): { char: string; len: number; info: string } | null {
  const match = /^\s*(`{3,}|~{3,})\s*([^\s`]*)/.exec(line);
  if (!match) return null;
  const marker = match[1]!;
  return { char: marker[0]!, len: marker.length, info: match[2] ?? '' };
}

function fenceClose(line: string, char: string, len: number): boolean {
  const trimmed = line.trim();
  if (trimmed.length < len) return false;
  for (const item of trimmed) if (item !== char) return false;
  return true;
}

function boundExampleCode(lines: string[], more: boolean): { code: string; truncated: boolean } {
  const kept = lines.slice(0, DOCS_EXAMPLE_LINES);
  let code = kept.join('\n');
  let truncated = more;
  if (code.length > DOCS_EXAMPLE_CHARS) {
    code = code.slice(0, DOCS_EXAMPLE_CHARS).trimEnd();
    truncated = true;
  }
  return { code: truncated ? `${code}\n…` : code, truncated };
}

interface ParsedDocs {
  sections: DocsSection[];
  examples: DocsExample[];
  exampleTotal: number | null;
  snippetTotal: number | null;
  reputation: string;
  benchmark: string;
  servedVersion: string;
}

function parseDocsOutput(output: string, incomplete = false): ParsedDocs {
  const rawLines = output.slice(0, DOCS_PARSE_CHARS).split('\n');
  const capped = output.length > DOCS_PARSE_CHARS || rawLines.length > DOCS_PARSE_LINES;
  const lines = rawLines.slice(0, DOCS_PARSE_LINES);
  const sections: DocsSection[] = [];
  const examples: DocsExample[] = [];
  let exampleCount = 0;
  let inFence: { char: string; len: number; lang: string } | null = null;
  let codeLines: string[] = [];
  let codeMore = false;
  let codeRedacted = false;
  let codeBlocked = false;
  let currentSource = '';
  let snippetTotal: number | null = null;
  let reputation = '';
  let benchmark = '';
  let servedVersion = '';
  let section = 0;
  let lastExampleSection = -1;
  for (const rawLine of lines) {
    const line = rawLine.replace(/\r$/, '');
    if (inFence) {
      if (fenceClose(line, inFence.char, inFence.len)) {
        exampleCount += 1;
        if (examples.length < DOCS_EXAMPLES_PARSE) {
          const bounded = boundExampleCode(codeLines, codeMore);
          examples.push({
            lang: inFence.lang,
            code: codeBlocked ? '…' : bounded.code,
            source: currentSource,
            truncated: codeBlocked ? false : bounded.truncated,
            redacted: codeRedacted || codeBlocked
          });
          lastExampleSection = section;
        }
        inFence = null;
        codeLines = [];
        codeMore = false;
        codeRedacted = false;
        codeBlocked = false;
      } else if (codeLines.length < DOCS_EXAMPLE_LINES) {
        const clean = sanitizeSnippetLine(line);
        if (clean.redacted) codeRedacted = true;
        if (clean.blocked) codeBlocked = true;
        codeLines.push(clean.text);
      } else {
        codeMore = true;
      }
      continue;
    }
    const opened = fenceOpen(line);
    if (opened) {
      inFence = { char: opened.char, len: opened.len, lang: subject(opened.info, 24) };
      codeLines = [];
      codeMore = false;
      codeRedacted = false;
      codeBlocked = false;
      continue;
    }
    const heading = /^\s{0,3}#{1,6}\s+(.+)$/.exec(line);
    if (heading) {
      currentSource = '';
      section += 1;
      const title = subject(heading[1] ?? '', 80);
      if (title && sections.length < DOCS_SECTIONS_PARSE) sections.push({ title });
      continue;
    }
    const field = fieldOf(line);
    if (!field) continue;
    const { key, value } = field;
    if (key === 'source') {
      const source = cleanSource(value);
      currentSource = source;
      const last = examples[examples.length - 1];
      if (last && !last.source && lastExampleSection === section) last.source = source;
      continue;
    }
    switch (key) {
      case 'version':
      case 'library version':
      case 'served version':
        servedVersion = subject(value, 40);
        break;
      case 'code snippets':
      case 'total snippets':
      case 'snippets':
        snippetTotal = intValue(value);
        break;
      case 'source reputation':
      case 'reputation':
        reputation = reputationLabel(value);
        break;
      case 'benchmark score':
      case 'benchmark':
        benchmark = subject(value, 24);
        break;
      default:
        // Идентификатор библиотеки и прочие поля не превращаем в версию или число.
        break;
    }
  }
  return {
    sections,
    examples,
    exampleTotal: exampleCount === 0 ? null : capped || incomplete || inFence !== null ? null : exampleCount,
    snippetTotal,
    reputation,
    benchmark,
    servedVersion
  };
}

const emptyDocs: DocsData = {
  library: '',
  topic: '',
  resolving: false,
  action: 'docs',
  repo: '',
  file: '',
  offset: null,
  pattern: '',
  path: '',
  operation: '',
  symbol: '',
  fromVersion: '',
  toVersion: '',
  from: '',
  to: '',
  query: '',
  candidates: [],
  sections: [],
  examples: [],
  exampleTotal: null,
  snippetTotal: null,
  reputation: '',
  benchmark: '',
  requestedVersion: '',
  servedVersion: '',
  error: '',
  incomplete: false
};

export const context7: CardLogic<DocsData> = {
  noise: true,
  label: 'Документация',
  parse(call) {
    const input = call.input;
    // Имена инструментов приходят то через `_`, то через `-` — действие одно.
    const op = call.id.slice('context7.'.length).replace(/_/g, '-').toLowerCase();
    const id = str(input.context7CompatibleLibraryID) || str(input.libraryId) || str(input.library_id);
    const library = libraryName(id) || str(input.libraryName);
    const repo = str(input.repo).trim();
    const error = call.state === 'error' ? cleanError(call.output) : '';
    const incomplete = resultIncomplete(call);
    const base = { ...emptyDocs, error, incomplete };

    if (op === 'resolve-library-id') {
      const name = str(input.libraryName) || str(input.query);
      if (!name) return null;
      return {
        ...base,
        action: 'resolve',
        resolving: true,
        library: name,
        candidates: error ? [] : parseResolveCandidates(call.output)
      };
    }
    if (op === 'query-docs' || op === 'get-library-docs') {
      const topic = str(input.topic) || str(input.query);
      if (!library && !topic) return null;
      const parsed = error ? null : parseDocsOutput(call.output, incomplete);
      return {
        ...base,
        library,
        topic,
        requestedVersion: str(input.version) || str(input.version_id) || str(input.versionId),
        servedVersion: parsed?.servedVersion ?? '',
        sections: parsed?.sections ?? [],
        examples: parsed?.examples ?? [],
        exampleTotal: parsed?.exampleTotal ?? null,
        snippetTotal: incomplete ? null : parsed?.snippetTotal ?? null,
        reputation: parsed?.reputation ?? '',
        benchmark: parsed?.benchmark ?? ''
      };
    }
    if (op === 'read-code') {
      const file = baseName(str(input.file_path) || str(input.filePath));
      if (!repo || !file) return null;
      const rawOffset = num(input.offset);
      const offset = rawOffset !== null && rawOffset >= 1 ? Math.trunc(rawOffset) : null;
      return { ...base, action: 'read', library: baseName(repo), repo, file, offset };
    }
    if (op === 'grep-code') {
      const pattern = str(input.pattern).trim();
      if (!repo || !pattern) return null;
      return { ...base, action: 'grep', library: baseName(repo), repo, pattern, path: str(input.path).trim() };
    }
    if (op === 'glob-code') {
      if (!repo) return null;
      return {
        ...base,
        action: 'glob',
        library: baseName(repo),
        repo,
        pattern: str(input.pattern).trim(),
        path: str(input.path).trim()
      };
    }
    if (op === 'find-symbol') {
      const operation = str(input.operation).trim().toLowerCase().replace(/_/g, '-') || 'definition';
      if (operation !== 'definition' && operation !== 'references' && operation !== 'outline') return null;
      const symbol = str(input.symbol).trim();
      // Для структуры файла символ не нужен, для определения и ссылок — обязателен.
      if (!repo || (operation !== 'outline' && !symbol)) return null;
      return {
        ...base,
        action: 'find',
        library: baseName(repo),
        repo,
        operation,
        symbol,
        path: str(input.path).trim()
      };
    }
    if (op === 'find-callers' || op === 'find-callees') {
      const symbol = str(input.symbol).trim() || str(input.name).trim();
      if (!repo || !symbol) return null;
      return {
        ...base,
        action: op === 'find-callers' ? 'calls' : 'callees',
        library: baseName(repo),
        repo,
        symbol,
        path: str(input.path).trim()
      };
    }
    if (op === 'trace-call-path') {
      const from = str(input.from_symbol) || str(input.fromSymbol) || str(input.from) || str(input.source) || str(input.start) || str(input.caller);
      const to = str(input.to_symbol) || str(input.toSymbol) || str(input.to) || str(input.target) || str(input.end) || str(input.callee);
      if (!repo || !from || !to) return null;
      return { ...base, action: 'trace', library: baseName(repo), repo, from, to };
    }
    if (op === 'search-code') {
      const query = str(input.query) || str(input.pattern) || str(input.q);
      if (!repo || !query.trim()) return null;
      return { ...base, action: 'search', library: baseName(repo), repo, query, path: str(input.path).trim() };
    }
    if (op === 'analyze-impact') {
      const symbol = str(input.symbol).trim() || str(input.name).trim();
      if (!repo || !symbol) return null;
      return { ...base, action: 'impact', library: baseName(repo), repo, symbol, path: str(input.path).trim() };
    }
    if (op === 'get-repo-map') {
      if (!repo) return null;
      return { ...base, action: 'map', library: baseName(repo), repo };
    }
    if (op === 'diff-code') {
      if (!repo) return null;
      const from = str(input.from) || str(input.fromVersion) || str(input.from_version) || str(input.base) || str(input.ref);
      const to = str(input.to) || str(input.toVersion) || str(input.to_version) || str(input.head) || str(input.target);
      return { ...base, action: 'diff', library: baseName(repo), repo, from, to };
    }
    if (op === 'get-upgrade-guide') {
      const fromVersion = str(input.fromVersion) || str(input.from_version);
      if (!library || !fromVersion) return null;
      return {
        ...base,
        action: 'upgrade',
        library,
        fromVersion,
        toVersion: str(input.toVersion) || str(input.to_version)
      };
    }
    if (op === 'submit-docs-feedback') {
      const score = num(input.score);
      if (!library || score === null || score < 0 || score > 5 || !str(input.comment).trim()) return null;
      return { ...base, action: 'feedback', library };
    }
    return null;
  },
  summary(_call, data) {
    switch (data.action) {
      case 'resolve':
        return `Документация: поиск библиотеки ${subject(data.library)}`;
      case 'read':
        return `Чтение: ${subject(data.file)}${data.offset !== null ? ` · с ${data.offset}-й строки` : ''}`;
      case 'grep':
        return `Поиск кода: ${subject(data.pattern)}`;
      case 'glob': {
        const what = data.pattern || data.path || baseName(data.repo);
        const where = data.pattern && data.path && data.path !== data.pattern ? ` · ${subject(data.path, 40)}` : '';
        return `Файлы: ${subject(what)}${where}`;
      }
      case 'find': {
        if (data.operation === 'outline') {
          const what = data.path ? baseName(data.path) : data.symbol || baseName(data.repo);
          return `Структура: ${subject(what)}`;
        }
        const head = data.operation === 'references' ? 'Ссылки' : 'Определение';
        return `${head}: ${subject(data.symbol)}${data.path ? ` · ${subject(baseName(data.path), 40)}` : ''}`;
      }
      case 'calls':
        return `Вызовы: ${subject(data.symbol)}`;
      case 'callees':
        return `Вызываемые: ${subject(data.symbol)}`;
      case 'trace':
        return `Путь вызова: ${subject(data.from)} → ${subject(data.to)}`;
      case 'search':
        return `Поиск кода: ${subject(data.query)}`;
      case 'impact':
        return `Влияние: ${subject(data.symbol)}`;
      case 'map':
        return `Карта репозитория: ${subject(data.repo)}`;
      case 'diff':
        return data.from && data.to
          ? `Разница кода: ${subject(data.from)} → ${subject(data.to)}`
          : `Разница кода: ${subject(data.repo)}`;
      case 'upgrade':
        return `Обновление: ${subject(data.library)} · с ${subject(data.fromVersion, 40)}${data.toVersion ? ` на ${subject(data.toVersion, 40)}` : ''}`;
      case 'feedback':
        return `Отзыв о документации: ${subject(data.library)}`;
      default:
        if (data.library && data.topic) return `Документация: ${subject(data.library)} — ${subject(data.topic)}`;
        return `Документация: ${subject(data.library || data.topic)}`;
    }
  }
};

/* ------------------------------------------------------------------ вопрос */

export interface QuestionData {
  questions: { question: string; answer: string }[];
}

/** Ответ CLI на вопрос: `"Вопрос"="Ответ", "Вопрос"="Ответ"`. */
export function questionAnswers(text: string): Map<string, string> {
  const answers = new Map<string, string>();
  for (const match of text.matchAll(/"([^"]+)"="([^"]*)"/g)) answers.set(match[1]!, match[2]!);
  return answers;
}

/** Ответ Pi на вопрос: `The owner answered:` и пары «1. Вопрос» / «Ответ» на следующих строках. */
export function numberedAnswers(text: string): Map<string, string> {
  const answers = new Map<string, string>();
  const lines = text.split('\n');
  for (let index = 0; index < lines.length; index += 1) {
    const asked = /^\s*\d+\.\s+(.+?)\s*$/.exec(lines[index]!);
    if (!asked) continue;
    const next = lines[index + 1]?.trim() ?? '';
    if (next && !/^\s*\d+\.\s+/.test(next)) answers.set(asked[1]!, next);
  }
  return answers;
}

export const question: CardLogic<QuestionData> = {
  yieldsToRequest: true,
  label: 'Вопрос',
  parse(call) {
    const answers = questionAnswers(call.output);
    for (const [asked, answer] of numberedAnswers(call.output)) if (!answers.has(asked)) answers.set(asked, answer);
    const asked = list(call.input.questions)
      .filter(isObject)
      .map((item) => str(item.question) || str(item.header) || str(item.prompt))
      .filter(Boolean);
    const names = asked.length > 0 ? asked : [...answers.keys()];
    if (names.length === 0) return null;
    return { questions: names.map((text) => ({ question: text, answer: answers.get(text) ?? '' })) };
  },
  summary(call, data) {
    const first = data.questions[0]!;
    const more = data.questions.length > 1 ? ` и ещё ${data.questions.length - 1}` : '';
    const head = say(call.voice, 'Спросила', 'Вопрос');
    return `${head}: ${clip(first.question, 80)}${more}`;
  }
};

/* ------------------------------------------------------------------ субагент */

export interface SubagentData {
  /** Описание задачи: у OpenCode `description`, у Claude Code и Codex — сводка вызова. */
  label: string;
}

/** Строку субагента рисует его ветка: данных сверх описания не нужно. */
export const subagent: CardLogic<SubagentData> = {
  label: 'Субагент',
  parse(call) {
    const description = str(call.input.description).trim();
    const prompt = str(call.input.prompt).trim();
    const label = description || (prompt ? clip(prompt.split('\n')[0] ?? '', 80) : '') || call.argument;
    return { label };
  },
  summary: (_call, data) => `Субагент${data.label ? `: ${clip(data.label, 80)}` : ''}`
};

/* ------------------------------------------------------------------ служебные */

const QUIET_NAMES: Record<string, string> = {
  'meta.tool_search': 'Поиск инструментов',
  'meta.monitor': 'Наблюдение',
  'meta.task_stop': 'Остановка фоновой задачи',
  'meta.task_output': 'Вывод фоновой задачи',
  'meta.list_agents': 'Список агентов',
  'meta.send_message': 'Сообщение агенту',
  'meta.push_notification': 'Уведомление владельцу',
  'todo.read': 'Чтение списка задач',
  'taiga.whoami': 'Профиль Taiga',
  'taiga.project_schema': 'Схема проекта',
  'taiga.project_list': 'Проекты Taiga',
  'taiga.project_get': 'Проект Taiga',
  'taiga.stats': 'Статистика Taiga'
};

/** Известное имя служебного вызова; `null` — такого имени в карточках нет. */
export function knownQuietName(id: string): string | null {
  return Object.hasOwn(QUIET_NAMES, id) ? QUIET_NAMES[id]! : null;
}

export function quietName(id: string): string {
  return knownQuietName(id) ?? 'Служебный вызов';
}

/** Читаемое имя операции для поиска инструментов: только доказанные карточки и списки Taiga. */
export function lookupOperationName(id: string): string | null {
  const quiet = knownQuietName(id);
  if (quiet) return quiet;
  const mcp = mcpOperationName(id);
  if (mcp) return mcp;
  const list = /^taiga\.([a-z]+)_list$/.exec(id);
  if (!list) return null;
  const entity = taigaEntity(list[1] ?? '');
  if (!entity) return null;
  if (entity === 'comment') return 'Комментарии';
  const forms = ENTITIES[entity];
  return forms ? `Список ${forms[3]}` : null;
}

function quietDetail(call: CardCall): string {
  const input = call.input;
  switch (call.id) {
    case 'meta.tool_search':
      return str(input.query).replace(/^select:/, '');
    case 'meta.monitor':
      return str(input.description) || str(input.command);
    case 'meta.send_message':
      return str(input.to) || str(input.agent);
    case 'meta.push_notification':
      return str(input.message) || str(input.title);
    case 'meta.task_stop':
    case 'meta.task_output':
      return str(input.task_id) || str(input.shell_id) || str(input.bash_id);
    case 'taiga.whoami':
    case 'taiga.project_schema':
    case 'taiga.project_list':
      return '';
    case 'taiga.project_get':
      return str(input.project) || str(input.slug);
    case 'taiga.stats':
      return str(input.sprint) || 'проект';
    default:
      return num(input.limit) !== null ? '' : call.argument;
  }
}

export const quiet: CardLogic<{ name: string; detail: string }> = {
  quiet: true,
  parse(call) {
    return { name: quietName(call.id), detail: clip(quietDetail(call) || '', 80) };
  },
  summary: (_call, data) => (data.detail ? `${data.name}: ${data.detail}` : data.name)
};

