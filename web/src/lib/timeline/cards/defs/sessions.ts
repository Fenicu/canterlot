// Карточки инструментов сессий canterlot: запуск, приёмка, сообщение, просмотр и управление.
import { fmt } from '#lib/format/ru.js';
import { effortName, pairName, type ModelTitles } from '#lib/routing/decision.js';
import { itemReason } from '#lib/routing/queue.js';
import { goToolErrorText, parseGoTrace, type GoTracePreview } from '#lib/routing/goText.js';
import type { HubEvent } from '#lib/timeline/hubEvent.js';
import { bool, isObject, list, num, obj, str, type JsonObject } from '../json';
import { hubError, quoted, say, sessionWord, stateCountWord, type SessionWord, type Tone } from '../copy';
import type { CardCall, CardLogic, SessionFacts } from '../types';
import { planError, spawnPlanTask, type SpawnPlanTask } from './plan';
import { commitsFromInspectGit, commitsFromResult, resultElapsedMs, shortLine, type ProfileCommits } from '../sessionProfile';

/** Заголовок сессии: из списка владельца, иначе из ответа, иначе начало id. */
export function sessionTitle(call: CardCall, id: string, fallback = ''): string {
  return call.session(id)?.title || fallback || (id ? `сессия ${id.slice(0, 8)}` : '');
}

function at(value: string): number | null {
  const ts = Date.parse(value);
  return Number.isFinite(ts) ? ts : null;
}

/* ------------------------------------------------------------------ запуск */

export type SpawnStatus = 'running' | 'started' | 'pending_approval' | 'queued' | 'error' | 'cancelled';

export interface SpawnData {
  status: SpawnStatus;
  title: string;
  brief: string;
  /** Бриф пришёл не целиком: история отдала только начало вызова. */
  briefCut: boolean;
  sessionId: string;
  /** Исполнитель словами: «DeepSeek · высокое» или «Claude · Opus 1M». */
  executor: string;
  harness: string;
  model: string;
  effort: string;
  /** Тип задачи маршрута, если запуск шёл по маршруту. */
  route: string;
  routing: JsonObject | null;
  isolated: boolean;
  branch: string;
  /** Имя машины запуска, если делегат пошёл не на машину родителя; иначе пусто. */
  machine: string;
  queue: { reason: string; detail: string; notBefore: number | null; position: number | null } | null;
  /** Запрос владельцу на запуск вне белого списка. */
  requestId: string;
  /** Решение владельца из события хаба: allowed, denied, failed, lapsed. */
  decision: string;
  error: string;
  metricsStale: boolean;
  /** Задача плана, которую делегат взял в работу (`plan_task`). */
  planTask: SpawnPlanTask | null;
  /** Назначенная подписка Go; пусто у прежнего пути. */
  goAccount: string;
  /** Воркер уже подтвердил старт подписки: только явное `go_confirmed === true`. */
  goConfirmed: boolean;
  /** Честная строка подтверждения/ожидания подписки Go. */
  goNote: string;
}

const HARNESS_IDS: Record<string, string> = { claude: 'claude_code', claude_code: 'claude_code', codex: 'codex', opencode: 'opencode', pi: 'pi' };

export function spawnExecutor(harness: string, model: string, effort: string, titles?: ModelTitles): string {
  if (!harness && !model) return effort ? effortName(effort) : '';
  const pair = pairName(HARNESS_IDS[harness] ?? harness, model, titles);
  return [pair, effort ? effortName(effort) : ''].filter(Boolean).join(' · ');
}

function approvalOf(call: CardCall, requestId: string): HubEvent | null {
  if (!requestId) return null;
  return call.events('').find((event) => event.kind === 'approval' && event.request_id === requestId) ?? null;
}

/** Ошибка запуска: отказы по задаче плана — по-русски, остальное — текст хаба. */
function spawnError(output: string): string {
  if (/^\s*plan_/.test(output)) return planError(output).text;
  const message = hubError(output);
  return goToolErrorText(message) ?? message;
}

function spawnGoNote(status: SpawnStatus, confirmed: boolean, decision: string): string {
  if (confirmed) return 'Воркер подтвердил запуск';
  if (status === 'pending_approval') {
    if (decision === 'denied') return 'Отклонено владельцем; запуск подписки не подтверждён';
    if (decision === 'lapsed') return 'Запрос истёк; запуск подписки не подтверждён';
    return 'Ожидает согласия владельца и подтверждения воркера';
  }
  if (status === 'queued') return 'Запуск в очереди; воркер не подтвердил старт';
  if (status === 'started') return 'Воркер не подтвердил старт';
  if (status === 'error' || status === 'cancelled') return 'Воркер не подтвердил старт';
  return 'Ожидает подтверждения воркера';
}

export const spawn: CardLogic<SpawnData> = {
  label: 'Запуск',
  parse(call) {
    const input = call.input;
    const answer = call.answer ?? {};
    const status = str(answer.status);
    const routeInput = obj(input.route);
    const routing = isObject(answer.routing) ? answer.routing : null;
    const brief = str(input.brief);
    if (!call.hasInput && !call.answer && call.state !== 'error' && call.state !== 'running') return null;
    const requestId = str(answer.request_id);
    const approval = approvalOf(call, requestId);
    const sessionId = str(answer.session_id) || (approval?.decision === 'allowed' ? (approval.session_id ?? approval.child_id ?? '') : '');
    const known: SpawnStatus =
      call.state === 'error'
        ? 'error'
        : call.state === 'running' || !call.output
          ? 'running'
          : status === 'started' || status === 'already_started'
            ? 'started'
            : status === 'pending_approval'
              ? approval?.decision === 'allowed' && sessionId
                ? 'started'
                : 'pending_approval'
              : status === 'queued'
                ? 'queued'
                : status === 'cancelled' || status === 'expired' || status === 'failed'
                  ? status === 'cancelled'
                    ? 'cancelled'
                    : 'error'
                  : call.answer
                    ? 'started'
                    : 'error';
    const harness = str(routing?.harness) || str(input.harness);
    const model = str(routing?.model) || str(input.model);
    const effort = str(routing?.effort) || str(input.effort);
    const worktree = obj(answer.worktree);
    const reason = str(answer.reason);
    const goAccount = str(answer.go_account).trim();
    const goConfirmed = known === 'started' && bool(answer.go_confirmed) === true;
    return {
      status: known,
      title: str(input.title),
      brief,
      briefCut: call.partial && brief.length > 0,
      sessionId,
      executor: spawnExecutor(harness, model, effort),
      harness,
      model,
      effort,
      route: str(routing?.task_type) || str(routeInput.task_type),
      routing,
      isolated: bool(input.isolated) === true || Object.keys(worktree).length > 0,
      branch: str(worktree.branch),
      machine: str(answer.machine_name),
      queue:
        known === 'queued'
          ? { reason, detail: str(answer.detail), notBefore: at(str(answer.not_before)), position: num(answer.position) }
          : null,
      requestId,
      decision: approval?.decision ?? '',
      error: known === 'error' ? (call.output ? spawnError(call.output) : '') || (isObject(answer.reason) ? str(answer.reason.reason) : '') : '',
      metricsStale: str(answer.machine_metrics) === 'stale',
      planTask: spawnPlanTask(call),
      goAccount,
      goConfirmed,
      goNote: goAccount ? spawnGoNote(known, goConfirmed, approval?.decision ?? '') : ''
    };
  },
  summary(call, data) {
    const title = data.sessionId ? sessionTitle(call, data.sessionId, data.title) : data.title;
    const named = title ? quoted(title) : '';
    switch (data.status) {
      case 'running':
        return say(call.voice, `Запускает ${named || 'делегата'}`, `Запуск делегата${named ? ` ${named}` : ''}`);
      case 'started':
        return say(call.voice, `Запустила ${named || 'делегата'}`, `Запуск делегата${named ? ` ${named}` : ''}`);
      case 'pending_approval':
        return say(call.voice, `Попросила разрешения на запуск${named ? ` ${named}` : ''}`, `Запуск${named ? ` ${named}` : ' делегата'} ждёт разрешения`);
      case 'queued':
        return say(call.voice, `Поставила в очередь ${named || 'запуск делегата'}`, `Запуск${named ? ` ${named}` : ' делегата'} в очереди`);
      case 'cancelled':
        return `Запуск${named ? ` ${named}` : ' делегата'} отменён`;
      case 'error':
        return say(call.voice, `Не запустила ${named || 'делегата'}`, `Запуск${named ? ` ${named}` : ' делегата'} не удался`);
    }
  }
};

/** Слово и тон состояния запуска: у запущенного — живое состояние ребёнка из списка. */
export function spawnWord(call: CardCall, data: SpawnData, now: number): SessionWord {
  switch (data.status) {
    case 'running':
      return { word: 'запускается', tone: 'accent', live: true };
    case 'pending_approval':
      return data.decision === 'denied'
        ? { word: 'отклонён', tone: 'danger', live: false }
        : data.decision === 'lapsed'
          ? { word: 'запрос истёк', tone: 'muted', live: false }
          : { word: 'ждёт владельца', tone: 'warning', live: false };
    case 'queued': {
      const next = data.queue?.notBefore ?? null;
      return { word: next !== null && next > now ? `следующий ${fmt.whenAt(next, now)}` : 'в очереди', tone: 'warning', live: false };
    }
    case 'cancelled':
      return { word: 'отменён', tone: 'muted', live: false };
    case 'error':
      return { word: 'не запущен', tone: 'danger', live: false };
    case 'started': {
      const row = data.sessionId ? call.session(data.sessionId) : null;
      return sessionWord(row?.state, { accepted: row?.accepted });
    }
  }
}

/** Строка очереди: «Запуск в очереди: частота запусков: …». */
export function queueLine(data: SpawnData, now: number): string {
  if (!data.queue) return '';
  return `Запуск в очереди: ${itemReason({ reason: data.queue.reason, detail: data.queue.detail }, now)}`;
}

/** Где работает делегат: отдельная копия и её ветка. */
export function placeLine(data: SpawnData): string {
  const copy = data.branch ? `отдельная копия, ветка ${data.branch}` : data.isolated ? 'отдельная копия' : '';
  return [data.machine ? `машина ${data.machine}` : '', copy].filter(Boolean).join(' · ');
}

/* ------------------------------------------------------------------ приёмка */

export interface AcceptData {
  sessionId: string;
  status: string;
  error: string;
  /** Итог приёмки из события хаба: убрана ли копия и что с веткой. */
  worktree: string;
  branch: string;
  branchKept: boolean | null;
  commits: number | null;
  /** Коммиты и файлы последнего итога той же сессии: короткие темы для раскрытия. */
  commitsInfo: ProfileCommits | null;
  /** Надёжное время последнего хода из события итога, если оно пришло. */
  resultElapsedMs: number | null;
}

/** Последнее событие нужного вида о сессии. */
function lastEvent(call: CardCall, sessionId: string, kind: string): HubEvent | null {
  return (
    call.events(sessionId).findLast((event) => event.kind === kind && event.session_id === sessionId) ?? null
  );
}

export const accept: CardLogic<AcceptData> = {
  label: 'Приёмка',
  parse(call) {
    const sessionId = str(call.input.session_id);
    if (!sessionId && !call.answer && call.state !== 'error') return null;
    const accepted = sessionId ? lastEvent(call, sessionId, 'accepted') : null;
    const result = sessionId ? lastEvent(call, sessionId, 'session_result') : null;
    return {
      sessionId,
      status: str(call.answer?.status),
      error: call.state === 'error' ? hubError(call.output) : '',
      worktree: accepted?.worktree ?? '',
      branch: accepted?.branch ?? '',
      branchKept: accepted?.branch_kept ?? null,
      commits: result?.commits ? result.commits.length : null,
      commitsInfo: commitsFromResult(result),
      resultElapsedMs: resultElapsedMs(result)
    };
  },
  summary(call, data) {
    const title = sessionTitle(call, data.sessionId);
    if (data.error) return say(call.voice, `Не приняла ${quoted(title)}`, `Приёмка ${quoted(title)} не удалась`);
    // Ответ хаба ещё не пришёл (или ход оборван): приёмка не состоялась, прошедшее время было бы догадкой.
    if (call.state === 'running') return say(call.voice, `Принимает ${quoted(title)}`, `Приёмка ${quoted(title)}`);
    if (call.state === 'interrupted') return say(call.voice, `Не успела принять ${quoted(title)}`, `Приёмка ${quoted(title)}: прервано`);
    return say(call.voice, `Приняла ${quoted(title)}`, `Приёмка ${quoted(title)}`);
  }
};

/** Что известно об итоге приёмки: коммиты, копия, ветка. */
export function acceptFacts(data: AcceptData): string[] {
  const facts: string[] = [];
  if (data.commits !== null) facts.push(`${data.commits} ${fmt.plural(data.commits, ['коммит', 'коммита', 'коммитов'])}`);
  if (data.worktree === 'removed') facts.push('рабочая копия убрана');
  else if (data.worktree === 'dirty') facts.push('в копии остались правки');
  else if (data.worktree === 'failed') facts.push('копию убрать не удалось');
  if (data.branch && data.branchKept !== null) facts.push(`ветка ${data.branch} ${data.branchKept ? 'оставлена' : 'удалена'}`);
  return facts;
}

export function acceptWord(call: CardCall, data: AcceptData): SessionWord {
  if (data.error) return { word: 'ошибка', tone: 'danger', live: false };
  if (call.state === 'running') return { word: 'принимается', tone: 'accent', live: true };
  if (call.state === 'interrupted') return { word: 'прервано', tone: 'warning', live: false };
  const row = call.session(data.sessionId);
  if (data.worktree || row?.accepted || row?.state === 'stopped' || data.status === 'done') return { word: 'остановлена', tone: 'muted', live: false };
  if (data.status === 'removing') return { word: 'убирается копия', tone: 'accent', live: true };
  return { word: 'останавливается', tone: 'accent', live: true };
}

/* ------------------------------------------------------------------ сообщение */

export interface SendData {
  sessionId: string;
  text: string;
  textCut: boolean;
  subscribed: boolean;
  paused: boolean;
  stopped: boolean;
  error: string;
}

export const send: CardLogic<SendData> = {
  label: 'Сообщение',
  parse(call) {
    const sessionId = str(call.input.session_id);
    const text = str(call.input.text);
    if (!sessionId && !text) return null;
    const answer = call.answer ?? {};
    return {
      sessionId,
      text,
      textCut: call.partial && text.length > 0,
      subscribed: bool(answer.subscribed) ?? bool(call.input.subscribe) ?? true,
      paused: bool(answer.target_paused) === true,
      stopped: bool(answer.target_stopped) === true,
      error: call.state === 'error' ? hubError(call.output) : ''
    };
  },
  summary(call, data) {
    const title = quoted(sessionTitle(call, data.sessionId));
    if (call.state === 'running') return say(call.voice, `Пишет ${title}`, `Сообщение ${title}`);
    if (call.state === 'error') return say(call.voice, `Не написала ${title}`, `Сообщение ${title} не отправлено`);
    if (call.state === 'interrupted') return say(call.voice, `Не успела написать ${title}`, `Сообщение ${title}: прервано`);
    // Ответа хаба нет: «Написала» было бы догадкой, строка называет только предмет.
    if (!call.answer) return `Сообщение ${title}`;
    return say(call.voice, `Написала ${title}`, `Сообщение ${title}`);
  }
};

/* ------------------------------------------------------------------ просмотр */

export interface InspectData {
  sessionId: string;
  title: string;
  state: string;
  /** Читалась страница одного ответа, а не обзор. */
  page: boolean;
  harness: string;
  model: string;
  /** Снимок активности из ответа обзора; `null` у страницы и испорченного ответа. */
  activity: { state: string; evidence: JsonObject | null } | null;
  /** Ветка рабочей копии из ответа; путь не показываем. */
  worktreeBranch: string;
  /** Время последнего хода из ответа: только явное число, не вывод из отметок. */
  durationMs: number | null;
  /** Числа коммитов и изменённых файлов из last_run.git. */
  git: ProfileCommits | null;
  messagesOmitted: number;
  messagesTruncated: number;
  blockKind: string;
  hasNextPage: boolean;
  /** Ответ не принадлежит запрошенной сессии или личность не читается: детали не прикреплены. */
  identityError: boolean;
}

export const inspect: CardLogic<InspectData> = {
  label: 'Просмотр',
  parse(call) {
    const answer = call.answer ?? {};
    const session = obj(answer.session);
    const block = isObject(answer.block) ? answer.block : null;
    const page = Boolean(str(call.input.block_id).trim()) || block !== null;
    // Личность ответа: обзор — session.id, страница блока — session_id (как в read.rs).
    const rawBlock = call.input.block_id;
    const inputBlockMalformed = rawBlock !== undefined && typeof rawBlock !== 'string';
    const requestedBlock = typeof rawBlock === 'string' ? rawBlock.trim() : '';
    const blockIdRaw = block ? block.id : undefined;
    const blockIdMalformed = block !== null && blockIdRaw !== undefined && typeof blockIdRaw !== 'string';
    const responseBlockId = typeof blockIdRaw === 'string' ? blockIdRaw.trim() : '';
    const rawInput = call.input.session_id;
    const inputMalformed = rawInput !== undefined && typeof rawInput !== 'string';
    const requested = typeof rawInput === 'string' ? rawInput.trim() : '';
    const topRaw = answer.session_id;
    const topMalformed = topRaw !== undefined && typeof topRaw !== 'string';
    const topId = typeof topRaw === 'string' ? topRaw.trim() : '';
    const sessionRaw = session.id;
    const sessionMalformed = sessionRaw !== undefined && typeof sessionRaw !== 'string';
    const sessionObjId = typeof sessionRaw === 'string' ? sessionRaw.trim() : '';
    let mismatch = inputMalformed || topMalformed || sessionMalformed;
    if (page) {
      if (inputBlockMalformed || requestedBlock === '') mismatch = true;
      if (block === null || blockIdRaw === undefined || blockIdMalformed || responseBlockId === '') mismatch = true;
      if (block === null || str(block.block_kind).trim() === '') mismatch = true;
      if (requestedBlock !== '' && responseBlockId !== '' && requestedBlock !== responseBlockId) mismatch = true;
      if (topId === '') mismatch = true;
      if (topRaw !== undefined && topId === '') mismatch = true;
      if (sessionObjId !== '' && sessionObjId !== topId) mismatch = true;
      if (requested !== '' && topId === '') mismatch = true;
    } else {
      if (sessionObjId === '') mismatch = true;
      if (sessionRaw !== undefined && sessionObjId === '') mismatch = true;
      if (topRaw !== undefined && topId === '') mismatch = true;
      if (topId !== '' && topId !== sessionObjId) mismatch = true;
      if (requested !== '' && sessionObjId === '') mismatch = true;
    }
    const supplied = [requested, topId, sessionObjId].filter((id) => id !== '');
    if (new Set(supplied).size > 1) mismatch = true;
    const responseId = page ? topId : sessionObjId;
    const sessionId = requested || (mismatch ? '' : responseId);
    if (!sessionId) return null;
    if (mismatch) {
      return {
        sessionId,
        title: '',
        state: '',
        page,
        harness: '',
        model: '',
        activity: null,
        worktreeBranch: '',
        durationMs: null,
        git: null,
        messagesOmitted: 0,
        messagesTruncated: 0,
        blockKind: '',
        hasNextPage: false,
        identityError: true
      };
    }
    const activityObj = isObject(answer.activity) ? answer.activity : null;
    const activityState = activityObj ? str(activityObj.state) : '';
    const lastRun = isObject(answer.last_run) ? answer.last_run : null;
    const durationRaw = lastRun ? num(lastRun.duration_ms) : null;
    const omittedRaw = num(answer.messages_omitted);
    return {
      sessionId,
      title: str(session.title),
      state: activityState,
      page,
      harness: str(session.harness),
      model: str(session.model),
      activity:
        activityObj && activityState
          ? { state: activityState, evidence: isObject(activityObj.evidence) ? activityObj.evidence : null }
          : null,
      worktreeBranch: isObject(answer.worktree) ? str(answer.worktree.branch) : '',
      durationMs: durationRaw !== null && durationRaw > 0 ? durationRaw : null,
      git: commitsFromInspectGit(lastRun?.git),
      messagesOmitted: omittedRaw !== null && omittedRaw > 0 ? Math.trunc(omittedRaw) : 0,
      messagesTruncated: list(answer.messages).filter((item) => isObject(item) && item.truncated === true).length,
      blockKind: block ? str(block.block_kind) : '',
      hasNextPage: block ? num(block.next_offset) !== null : false,
      identityError: false
    };
  },
  summary(call, data) {
    const title = quoted(sessionTitle(call, data.sessionId, data.title));
    const what = data.page ? `ответ ${title}` : title;
    if (call.state === 'running') return say(call.voice, `Смотрит ${what}`, data.page ? `Ответ ${title}` : `Просмотр ${title}`);
    if (call.state === 'error') {
      const why = hubError(call.output) || 'ошибка';
      return data.page
        ? say(call.voice, `Не посмотрела ответ ${title}: ${why}`, `Ответ ${title} не прочитан: ${why}`)
        : say(call.voice, `Не посмотрела ${title}: ${why}`, `Просмотр ${title} не удался: ${why}`);
    }
    if (call.state === 'interrupted') {
      return data.page
        ? say(call.voice, `Не успела прочитать ответ ${title}`, `Ответ ${title}: чтение прервано`)
        : say(call.voice, `Не успела посмотреть ${title}`, `Просмотр ${title}: прервано`);
    }
    // Без ответа хаба прошлое время было бы догадкой.
    if (!call.answer) return data.page ? `Ответ ${title}` : `Просмотр ${title}`;
    if (data.identityError) {
      return data.page
        ? say(call.voice, `Ответ ${title} не прочитан: ответ не совпал с запросом`, `Ответ ${title}: ответ не совпал с запросом`)
        : say(call.voice, `Не посмотрела ${title}: ответ не совпал с запросом`, `Просмотр ${title}: ответ не совпал с запросом`);
    }
    if (data.page) return say(call.voice, `Прочитала ответ ${title}`, `Ответ ${title}`);
    const word = data.state ? ` · ${sessionWord(data.state).word}` : '';
    return say(call.voice, `Посмотрела ${title}${word}`, `Просмотр ${title}${word}`);
  }
};

export interface ListedSession {
  id: string;
  title: string;
  state: string;
  harness: string;
  model: string;
  activity: { state: string; evidence: JsonObject | null; since: string };
  branch: string;
}

export interface ListData {
  sessions: ListedSession[];
  counts: { state: string; count: number }[];
  queued: number;
  /** Отказ хаба: список не прочитан, и это не «других нет». */
  error: string;
}

const COUNT_ORDER = ['working', 'waiting_for_user', 'stalled', 'quota_paused', 'failed', 'idle', 'stopped'];

export const sessionsList: CardLogic<ListData> = {
  label: 'Сессии',
  parse(call) {
    const failed = call.state === 'error' ? hubError(call.output) || 'ошибка' : '';
    if (failed) return { sessions: [], counts: [], queued: 0, error: failed };
    if (!call.answer || !Array.isArray(call.answer.sessions)) return call.state === 'running' ? { sessions: [], counts: [], queued: 0, error: '' } : null;
    const sessions = list(call.answer.sessions)
      .filter(isObject)
      .filter((row) => bool(row.is_self) !== true)
      .map((row) => {
        const activity = isObject(row.activity) ? row.activity : {};
        const state = str(activity.state);
        const worktree = isObject(row.worktree) ? row.worktree : {};
        return {
          id: str(row.id),
          title: str(row.title),
          state,
          harness: str(row.harness),
          model: str(row.model),
          activity: {
            state,
            evidence: isObject(activity.evidence) ? activity.evidence : null,
            since: str(activity.since)
          },
          branch: str(worktree.branch)
        };
      })
      .filter((row) => row.id !== '');
    const tally = new Map<string, number>();
    for (const row of sessions) tally.set(row.state, (tally.get(row.state) ?? 0) + 1);
    const counts = [...tally]
      .map(([state, count]) => ({ state, count }))
      .sort((a, b) => rank(a.state) - rank(b.state));
    return { sessions, counts, queued: num(obj(call.answer.queued_spawns).count) ?? 0, error: '' };
  },
  summary(call, data) {
    if (data.error) return `Сессии: ${data.error}`;
    if (call.state === 'running') return 'Сессии: список';
    if (data.sessions.length === 0) return 'Сессии: других нет';
    const parts = data.counts.map((item) => stateCountWord(item.state, item.count));
    if (data.queued > 0) parts.push(`${data.queued} в очереди запуска`);
    return `Сессии: ${parts.join(', ')}`;
  }
};

function rank(state: string): number {
  const index = COUNT_ORDER.indexOf(state);
  return index < 0 ? COUNT_ORDER.length : index;
}

export interface WaitData {
  sessionId: string;
  state: string;
  timedOut: boolean;
}

export const wait: CardLogic<WaitData> = {
  label: 'Ожидание',
  parse(call) {
    const sessionId = str(call.input.session_id);
    if (!sessionId) return null;
    const answer = call.answer ?? {};
    return { sessionId, state: str(answer.state), timedOut: bool(answer.timed_out) === true };
  },
  summary(call, data) {
    const title = quoted(sessionTitle(call, data.sessionId));
    if (call.state === 'running') return say(call.voice, `Ждёт ${title}`, `Ожидание ${title}`);
    if (call.state === 'error') {
      const why = hubError(call.output) || 'ошибка';
      return say(call.voice, `Не дождалась ${title}: ${why}`, `Ожидание ${title} не удалось: ${why}`);
    }
    if (call.state === 'interrupted') return say(call.voice, `Не дождалась ${title}`, `Ожидание ${title}: прервано`);
    // Без ответа хаба ни итог ожидания, ни срок не известны.
    if (!call.answer) return `Ожидание ${title}`;
    if (data.timedOut) return say(call.voice, `Не дождалась ${title}`, `Ожидание ${title}: срок вышел`);
    const word = data.state ? ` · ${sessionWord(data.state).word}` : '';
    return say(call.voice, `Дождалась ${title}${word}`, `Ожидание ${title}${word}`);
  }
};

/* ------------------------------------------------------------------ управление */

/** Однострочные карточки: факт из входа и ответа хаба. */
export interface LineData {
  text: string;
  sessionId: string;
  tone: Tone;
  word: string;
}

function line(text: string, sessionId = '', word = '', tone: Tone = 'muted'): LineData {
  return { text, sessionId, word, tone };
}

function control(
  build: (call: CardCall, sessionId: string, title: string) => LineData | null,
  label: string,
  running?: (call: CardCall, sessionId: string, title: string) => LineData | null
): CardLogic<LineData> {
  return {
    label,
    parse(call) {
      const sessionId = str(call.input.session_id);
      const title = sessionId ? quoted(sessionTitle(call, sessionId)) : '';
      if (call.state === 'error') return line(`${label}: ${hubError(call.output) || 'ошибка'}`, sessionId, 'ошибка', 'danger');
      if (call.state === 'running' && running) return running(call, sessionId, title);
      // Оборванный вызов не сделал ничего: строка называет обрыв, а слово берёт `defaultWord`.
      if (call.state === 'interrupted') return line(`${label}: прервано`, sessionId);
      return build(call, sessionId, title);
    },
    summary: (_call, data) => data.text
  };
}

export const stop = control(
  (call, id, title) => {
    if (!id) return null;
    const status = str(call.answer?.status);
    // Ход не шёл или владельца нет: остановки не было, и строка не может её утверждать.
    if (status === 'nothing_running') return line(say(call.voice, `Останавливать было нечего: ${title}`, `Остановка ${title}: ход не шёл`), id, 'не работала');
    if (status === 'owner_lost') return line(say(call.voice, `Не остановила ${title}`, `Остановка ${title} не удалась`), id, 'не удалась', 'danger');
    // Хаб отвечает просьбой, а не итогом: «останавливается», пока сессия ещё в работе.
    const kept = bool(call.answer?.worktree_kept) === true ? ' · копия сохранена' : '';
    const asked = say(call.voice, `Попросила остановить ${title}${kept}`, `Остановка ${title} запрошена${kept}`);
    const stopped = call.session(id)?.state === 'stopped';
    if (status === 'stopping') return line(asked, id, stopped ? 'остановлена' : 'останавливается', stopped ? 'muted' : 'accent');
    if (status === 'already_stopping') return line(asked, id, stopped ? 'остановлена' : 'уже останавливается', stopped ? 'muted' : 'accent');
    // Состояния нет — нет и утверждения об остановке.
    return line(asked, id);
  },
  'Остановка',
  (call, id, title) => (id ? line(say(call.voice, `Останавливает ${title}`, `Остановка ${title}`), id) : null)
);

export const interrupt = control(
  (call, id, title) => {
    if (!id) return null;
    const status = str(call.answer?.status);
    if (status === 'nothing_running') return line(say(call.voice, `Прерывать было нечего: ${title}`, `Прерывание ${title}: ход не шёл`), id, 'ход не шёл');
    // Прерывание тоже просьба: «прерывается», пока ход ещё идёт.
    const asked = say(call.voice, `Попросила прервать ход ${title}`, `Прерывание хода ${title}`);
    const stopped = call.session(id)?.state === 'stopped';
    if (status === 'interrupted') return line(asked, id, stopped ? 'остановлена' : 'прерывается', stopped ? 'muted' : 'accent');
    return line(asked, id);
  },
  'Прерывание',
  (call, id, title) => (id ? line(say(call.voice, `Прерывает ход ${title}`, `Прерывание хода ${title}`), id) : null)
);

export const subscribe = control(
  (call, id, title) => {
    if (!id) return null;
    if (call.answer?.subscribed !== true) return line(`Подписка на ${title}`, id);
    return line(say(call.voice, `Подписалась на ${title}`, `Подписка на ${title}`), id);
  },
  'Подписка',
  (call, id, title) => (id ? line(say(call.voice, `Подписывается на ${title}`, `Подписка на ${title}`), id) : null)
);
export const unsubscribe = control(
  (call, id, title) => {
    if (!id) return null;
    if (call.answer?.subscribed !== false) return line(`Отписка от ${title}`, id);
    return line(say(call.voice, `Отписалась от ${title}`, `Отписка от ${title}`), id);
  },
  'Отписка',
  (call, id, title) => (id ? line(say(call.voice, `Отписывается от ${title}`, `Отписка от ${title}`), id) : null)
);

export const nudgeSet = control((call, id, title) => {
  if (!id) return null;
  if (bool(call.input.enabled) === false) return line(`Подталкивание ${title} выключено`, id);
  const rule = obj(call.answer?.rule);
  const times = num(call.input.max_nudges) ?? num(rule.max_consecutive);
  const idle = num(call.input.idle_minutes) ?? num(rule.idle_minutes);
  const facts = [times !== null ? `до ${times} ${fmt.plural(times, ['раза', 'раз', 'раз'])} подряд` : '', idle !== null ? `после ${idle} мин тишины` : ''].filter(Boolean);
  return line(`Подталкивание ${title}${facts.length ? ` · ${facts.join(', ')}` : ''}`, id);
}, 'Подталкивание');

export const nudgeClear = control((call, id, title) => {
  if (!id) return null;
  const none = str(call.answer?.state) === 'none';
  return line(none ? `Подталкивания у ${title} не было` : `Подталкивание ${title} снято`, id);
}, 'Подталкивание');

export const spawnCancel = control(
  (call) => {
    const status = str(call.answer?.status);
    const id = str(call.answer?.session_id);
    // «Уже запущен» — не отмена: строка называет то, что случилось, и ведёт в живого ребёнка.
    if (status === 'already_started') {
      const child = id ? `: ${quoted(sessionTitle(call, id))}` : '';
      return line(`Запуск уже стартовал${child}`, id, 'уже запущен');
    }
    if (status === 'already_cancelled') return line('Запуск уже отменён', '', 'уже отменён');
    if (status === 'expired') return line('Запуск уже истёк', '', 'истёк');
    if (status === 'failed') return line('Запуск сорвался', '', 'сорвался', 'danger');
    if (status === 'cancelled') return line(say(call.voice, 'Отменила запуск из очереди', 'Отмена запуска из очереди'));
    // Состояния нет: отмена не подтверждена, строка только называет действие.
    return line('Отмена запуска из очереди');
  },
  'Отмена запуска',
  (call) => line(say(call.voice, 'Отменяет запуск из очереди', 'Отмена запуска из очереди'))
);

export interface RouteCandidateData {
  harness: string;
  model: string;
  verdict: string;
  reason: string;
}

export interface RoutePreviewData {
  task: string;
  level: string;
  direct: boolean;
  chosen: {
    harness: string;
    model: string;
    effort: string;
    policyRevision: number | null;
    goAccount: string;
    goPricing: string;
    goBasis: string;
  } | null;
  candidates: RouteCandidateData[];
  go: GoTracePreview | null;
  guard: { stale: boolean; blocked: boolean; violations: string[]; detail: string } | null;
  machineStale: boolean;
  types: { key: string; title: string }[];
  typesCount: number;
  error: { code: string; text: string } | null;
}

export const routePreview: CardLogic<RoutePreviewData> = {
  label: 'Маршрут',
  parse(call) {
    const answer = call.answer ?? {};
    const decision = isObject(answer.decision) ? answer.decision : {};
    const task = str(call.input.task_type);
    const decisionTask = shortLine(str(decision.task_type), 80);
    const taskMismatch = task !== '' && decisionTask !== '' && task !== decisionTask;
    const harness = str(decision.harness);
    const model = str(decision.model);
    const effort = str(decision.effort);
    const chosen =
      !taskMismatch && (harness || model || effort)
        ? {
            harness: shortLine(harness, 80),
            model: shortLine(model, 120),
            effort: shortLine(effort, 40),
            policyRevision: num(decision.policy_revision),
            goAccount: shortLine(str(decision.go_account), 80),
            goPricing: shortLine(str(decision.go_pricing), 40),
            goBasis: shortLine(str(decision.go_basis), 40)
          }
        : null;
    const candidates = (taskMismatch ? [] : list(decision.considered))
      .filter(isObject)
      .slice(0, 50)
      .map((entry) => ({
        harness: shortLine(str(entry.harness), 80),
        model: shortLine(str(entry.model), 120),
        verdict: shortLine(str(entry.verdict), 60),
        reason: shortLine(str(entry.reason), 240)
      }))
      .filter((entry) => entry.harness !== '' || entry.model !== '');
    const guardRaw = !taskMismatch && isObject(answer.guard) ? answer.guard : null;
    const guard = guardRaw
      ? {
          stale: bool(guardRaw.stale) === true,
          blocked: bool(guardRaw.blocked) === true,
          violations: list(guardRaw.violations)
            .filter((item): item is string => typeof item === 'string')
            .slice(0, 20)
            .map((item) => shortLine(item, 200)),
          detail: shortLine(str(guardRaw.detail), 240)
        }
      : null;
    const machine = !taskMismatch && isObject(answer.machine) ? answer.machine : null;
    const rawTypes = list(answer.task_types);
    const types = rawTypes
      .filter(isObject)
      .slice(0, 50)
      .map((item) => ({ key: shortLine(str(item.key), 80), title: shortLine(str(item.title), 120) }))
      .filter((item) => item.key !== '' || item.title !== '');
    let error: { code: string; text: string } | null = taskMismatch
      ? { code: 'task_type_mismatch', text: 'Маршрут не проверен: ответ относится к другому типу задачи' }
      : null;
    if (call.state === 'error') {
      const first = call.output.slice(0, 1024).split('\n').find((part) => part.trim())?.trim() ?? '';
      const code = /^([a-z_]+):/.exec(first)?.[1] ?? '';
      const label =
        code === 'no_executor_available'
          ? 'Нет доступного исполнителя'
          : code === 'task_type_unknown'
            ? 'Неизвестный тип задачи'
            : 'Маршрут не проверен';
      error = { code, text: `${label}: ${shortLine(hubError(call.output) || 'ошибка', 300)}` };
    }
    const direct = str(call.input.harness) !== '' || str(call.input.model) !== '';
    return {
      task,
      level: shortLine(str(decision.level) || str(call.input.level), 40),
      direct,
      chosen,
      candidates,
      go: taskMismatch ? null : parseGoTrace(answer.go),
      guard,
      machineStale: machine ? bool(machine.stale) === true : false,
      types,
      typesCount: rawTypes.length,
      error
    };
  },
  summary(call, data) {
    if (call.state === 'error') return `Маршрут: ${hubError(call.output) || 'ошибка'}`;
    if (call.state === 'interrupted') return 'Маршрут: прервано';
    if (!data.task && data.direct) {
      const executor = spawnExecutor(data.chosen?.harness ?? '', data.chosen?.model ?? '', data.chosen?.effort ?? '');
      return `Прямой выбор модели${executor ? `: ${executor}` : ''}`;
    }
    if (!data.task) {
      const types = data.typesCount;
      return types ? `Маршруты: ${types} ${fmt.plural(types, ['тип задачи', 'типа задач', 'типов задач'])}` : 'Маршруты';
    }
    const executor = spawnExecutor(data.chosen?.harness ?? '', data.chosen?.model ?? '', data.chosen?.effort ?? '');
    return `Маршрут «${data.task}»${executor ? `: ${executor}` : ''}`;
  }
};

/* ------------------------------------------------------------------ пресеты */

export const presetsList = control((call) => {
  const presets = list(call.answer?.presets).length;
  const applied = str(obj(call.answer?.applied).title);
  const id = str(call.input.id);
  if (id) return line(`Пресет «${str(obj(call.answer?.preset).title) || id}»`);
  return line(`Пресеты инструкций${presets ? `: ${presets}` : ''}${applied ? ` · сейчас «${applied}»` : ''}`);
}, 'Пресеты');

export const presetSave = control(
  (call) => {
    const title = str(call.input.title);
    const revision = num(call.answer?.revision);
    // Без ответа хаба «сохранила» было бы догадкой.
    if (!call.answer) return line(`Пресет «${title}»`);
    return line(say(call.voice, `Сохранила пресет «${title}»`, `Пресет «${title}» сохранён`), '', revision !== null ? `версия ${revision}` : '');
  },
  'Пресет',
  (call) => line(say(call.voice, `Сохраняет пресет «${str(call.input.title)}»`, `Пресет «${str(call.input.title)}»`))
);

export const presetApply = control(
  (call) => {
    const id = str(call.input.id);
    const name = PRESET_NAMES[id] ?? id;
    if (!call.answer) return line(`Пресет «${name}»`);
    return line(say(call.voice, `Применила пресет «${name}»`, `Пресет «${name}»`), '', 'со следующего хода');
  },
  'Пресет',
  (call) => {
    const id = str(call.input.id);
    const name = PRESET_NAMES[id] ?? id;
    return line(say(call.voice, `Применяет пресет «${name}»`, `Пресет «${name}»`));
  }
);

const PRESET_NAMES: Record<string, string> = { clean: 'Без инструкций', owner: 'Как у владельца' };

/** Ссылка на сессию, о которой строка; без заголовка — пусто. */
export function knownSession(call: CardCall, id: string): SessionFacts | null {
  return id ? call.session(id) : null;
}

