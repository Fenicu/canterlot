import { branchStartReasonLabel, failureLabel, providerLabel } from '#lib/format/labels.js';
import { fmt } from '#lib/format/ru.js';
import { alarmEventLine, alarmTextCount } from '#lib/timeline/alarm.js';
import type { InputOrigin } from '#lib/stores/inputs.js';

export type HubEvent = NonNullable<InputOrigin['event']>;
export type HubFact = { label: string; value: string };
/** Строка раздела «Тесты»: counters with duration and the commit marker separately. */
export type TurnTestLine = {
  tool: string;
  main: string;
  marker: string | null;
  failed: boolean;
  stale: boolean;
};

/** Поля сработавшего будильника: хаб кладёт их в origin рядом с общими полями события. */
type AlarmFacts = {
  alarm_id?: string | null;
  alarm_ids?: string[] | null;
  alarm_key?: string | null;
  fired_reason?: string | null;
  alarm_path?: string | null;
  alarm_size?: number | null;
};
type AlarmOrigin = InputOrigin & AlarmFacts & { event?: (HubEvent & AlarmFacts) | null };

const SESSION_KINDS = new Set(['session_result', 'asked', 'stalled', 'failed', 'quota_paused']);

/** Слова состояния чужой сессии: их же говорят карточки запуска и просмотра. */
export const SESSION_STATE_WORD: Record<string, string> = {
  idle: 'завершена',
  waiting_for_user: 'задала вопрос',
  stalled: 'зависла',
  failed: 'сорвалась',
  quota_paused: 'ждёт лимита',
  stopped: 'остановлена'
};

export const LEGACY_LIMIT = 420;

// Вызывается на каждой записи ленты при каждой пересборке окна: вид читается один раз,
// чтобы поле не подписывало строку дважды.
export function isEventOrigin(origin: InputOrigin | null | undefined): boolean {
  const kind = origin?.kind;
  return kind === 'event' || kind === 'alarm' || kind === 'nudge';
}

export function isSessionEvent(event: HubEvent | null | undefined): boolean {
  return event != null && SESSION_KINDS.has(event.kind);
}

export function sessionStatus(event: HubEvent): string {
  return (event.state && SESSION_STATE_WORD[event.state]) || 'завершена';
}

export function eventTitle(origin: InputOrigin | null | undefined): string {
  return origin?.title?.trim() || 'Сессия';
}

export function eventSessionId(origin: InputOrigin | null | undefined): string | null {
  return origin?.event?.session_id ?? origin?.from ?? null;
}

const LIMIT_WINDOWS: Record<string, string> = {
  five_hour: '5 часов',
  weekly: 'неделя',
  weekly_fable: 'Fable, неделя'
};

const PHASES: Record<string, string> = {
  generating: 'генерирует ответ',
  running_tool: 'выполняет инструмент',
  context_maintenance: 'сжимает контекст',
  starting: 'запускается',
  stopping: 'останавливается',
  delivering_attachments: 'передаёт файлы',
  awaiting_permission: 'ждёт разрешения',
  awaiting_answer: 'ждёт ответа',
  no_link: 'нет связи с машиной'
};

export function windowLabel(value: string): string {
  return LIMIT_WINDOWS[value] ?? 'другое окно';
}

function phaseLabel(value: string): string {
  return PHASES[value] ?? 'работает';
}

function reasonLabel(value: string): string {
  const label = failureLabel(value);
  return label === 'причина неизвестна' ? value : label;
}

function moment(value: string | null | undefined): string | null {
  if (!value) return null;
  const ts = Date.parse(value);
  return Number.isFinite(ts) ? fmt.resetAt(ts, ts) : null;
}

export function eventFacts(event: HubEvent): HubFact[] {
  const facts: HubFact[] = [];
  if (event.turns != null) facts.push({ label: 'ходы', value: String(event.turns) });
  if (event.duration_ms != null) {
    if (event.working_ms != null)
      facts.push({ label: 'работала', value: fmt.worked(event.working_ms, event.duration_ms) });
    else facts.push({ label: 'время', value: fmt.duration(event.duration_ms) });
  } else if (event.working_ms != null)
    facts.push({ label: 'работала', value: fmt.durationCoarse(event.working_ms) });
  if (event.commits != null)
    facts.push({ label: 'коммиты', value: String(event.commits.length) });
  if (event.changed_files != null)
    facts.push({ label: 'файлы', value: String(event.changed_files) });
  if (event.question) facts.push({ label: 'вопрос', value: event.question });
  if (event.reason) facts.push({ label: 'причина', value: reasonLabel(event.reason) });
  if (event.provider)
    facts.push({ label: 'провайдер', value: providerLabel(event.provider) });
  if (event.window)
    facts.push({ label: 'окно лимита', value: windowLabel(event.window) });
  const until = moment(event.until);
  if (until) facts.push({ label: 'лимит до', value: until });
  if (event.phase)
    facts.push({ label: 'последнее действие', value: phaseLabel(event.phase) });
  const last = moment(event.last_event_at);
  if (last) facts.push({ label: 'последнее событие', value: last });
  return facts;
}

function quoted(title: string): string {
  return title ? `«${title}»` : 'Сессия';
}

const TEST_TOOLS: Record<string, string> = {
  nextest: 'nextest',
  playwright: 'Playwright',
  vitest: 'vitest'
};

const TEST_WORDS = {
  passed: ['прошёл', 'прошли', 'прошли'],
  failed: ['упал', 'упали', 'упали'],
  flaky: ['нестабильный', 'нестабильных', 'нестабильных'],
  skipped: ['пропущен', 'пропущены', 'пропущены'],
  did_not_run: ['не запустился', 'не запустились', 'не запустились'],
  timed_out: ['истёк по таймауту', 'истекли по таймауту', 'истекли по таймауту']
} as const;

function counter(count: number, forms: readonly [string, string, string]): string {
  return `${count} ${fmt.plural(count, forms as [string, string, string])}`;
}

/** Раздел «Тесты» итога: последний прогон каждого инструмента и отметка о коммите. */
export function testLines(event: HubEvent): TurnTestLine[] {
  if (!event.tests?.length) return [];
  return event.tests.map((test) => {
    const parts = [counter(test.passed, TEST_WORDS.passed)];
    if (test.failed > 0) parts.push(counter(test.failed, TEST_WORDS.failed));
    if (test.flaky > 0) parts.push(counter(test.flaky, TEST_WORDS.flaky));
    if (test.skipped > 0) parts.push(counter(test.skipped, TEST_WORDS.skipped));
    if (test.did_not_run > 0) parts.push(counter(test.did_not_run, TEST_WORDS.did_not_run));
    if (test.timed_out > 0) parts.push(counter(test.timed_out, TEST_WORDS.timed_out));
    if (test.duration_ms != null) parts.push(fmt.duration(test.duration_ms));
    const stale = test.freshness === 'stale';
    const marker = stale && test.stale_before
      ? `до коммита ${test.stale_before} (устарел)`
      : test.freshness === 'fresh'
        ? 'после последнего коммита'
        : null;
    return {
      tool: TEST_TOOLS[test.tool] ?? test.tool,
      main: parts.join(', '),
      marker,
      failed: test.failed > 0,
      stale
    };
  });
}

function branchClause(branch: string | null | undefined, kept: boolean): string {
  return branch ? `, ветка ${branch} ${kept ? 'оставлена' : 'удалена'}` : '';
}

/** Тихая строка для мелкого события: русский текст строится только из фактов. */
export function eventLine(event: HubEvent, title: string): string | null {
  const name = quoted(title);
  switch (event.kind) {
    case 'accepted': {
      if (event.closed) return `${name} принята родителем, события больше не придут`;
      switch (event.worktree) {
        case 'removed':
          return event.branch_kept != null
            ? `${name} принята, рабочая копия убрана${branchClause(event.branch, event.branch_kept)}`
            : `${name} принята, рабочая копия убрана`;
        case 'none':
          return `${name} принята, сессия остановлена и в архиве`;
        case 'dirty':
          return `${name} остановлена, в рабочей копии остались правки`;
        case 'failed':
          return `${name} остановлена, рабочую копию убрать не удалось`;
        default:
          return `${name} принята`;
      }
    }
    case 'stopped':
      return `${name} остановлена`;
    case 'approval':
      switch (event.decision) {
        case 'allowed':
          return title ? `Запуск «${title}» разрешён` : 'Запуск сессии разрешён';
        case 'denied':
          return 'Запуск сессии отклонён владельцем';
        case 'failed':
          return 'Запуск разрешён, но сессия не стартовала';
        case 'lapsed':
          return 'Запрос на запуск истёк';
        default:
          return null;
      }
    case 'deleted':
      return title ? `${name} удалена` : 'Сессия удалена';
    case 'alarm':
      return alarmEventLine(event);
    case 'turn_hung':
      if (event.turn_hung_notice) return null;
      return event.turn_hung_action === 'steered'
        ? 'Ход завис в генерации, влито и продолжено'
        : 'Ход завис в генерации, прерван и продолжен';
    case 'plan_reminder': {
      const tasks = (event.plan_tasks ?? []).map((n) => `#${n}`);
      if (tasks.length === 0) return 'Напоминание о плане';
      return `Напоминание о плане: ${tasks.length === 1 ? 'задача' : 'задачи'} ${tasks.join(', ')}`;
    }
    case 'todo_reminder':
      return 'Напоминание о списке задач';
    case 'continuation_gave_up':
      return 'Автопродолжение сдалось после трёх попыток';
    case 'branch_fallback':
      // Хаб уже повторил ветку текстом; владельцу нужна причина словами, а не код события.
      return `Ветка продолжена текстом: ${branchStartReasonLabel('fork_failed')}`;
    case 'spawn_queue':
      switch (event.state) {
        case 'started':
          return title ? `Запуск из очереди: ${name} создана` : 'Запуск из очереди: сессия создана';
        case 'failed':
          return event.detail ? `Запуск из очереди не удался: ${event.detail}` : 'Запуск из очереди не удался';
        case 'cancelled':
          return 'Запуск из очереди отменён, сессия не создана';
        case 'expired':
          return 'Срок ожидания запуска вышел, сессия не создана';
        default:
          return null;
      }
    default:
      return null;
  }
}

function stringValues(value: unknown): string[] {
  if (Array.isArray(value))
    return value.filter((item): item is string => typeof item === 'string' && item.trim() !== '');
  return typeof value === 'string' && value.trim() !== '' ? [value] : [];
}

/** Идентификаторы сработавших будильников: новые клиенты получают их списком, старые — по одному. */
export function alarmIdentifiers(origin: InputOrigin | null | undefined): string[] {
  const value = origin as AlarmOrigin | null | undefined;
  return [
    ...new Set([
      ...stringValues(value?.alarm_ids),
      ...stringValues(value?.event?.alarm_ids),
      ...stringValues(value?.alarm_id),
      ...stringValues(value?.event?.alarm_id)
    ])
  ];
}

/** Сколько будильников сработало: список в origin или разделы доставленного текста. */
export function alarmFiredCount(origin: InputOrigin | null | undefined, text: string): number {
  return Math.max(alarmIdentifiers(origin).length, alarmTextCount(text));
}

/** Строка на ввод: слабая ссылка не держит ушедшие записи. */
const alarmLines = new WeakMap<object, { key: string; text: string; line: string }>();

/** Всё, от чего зависит строка: тот же ввод с тем же текстом не разбирается заново. */
function alarmLineKey(origin: InputOrigin): string {
  const event = (origin as AlarmOrigin).event;
  return [
    ...alarmIdentifiers(origin),
    event?.alarm_key ?? '',
    event?.fired_reason ?? '',
    event?.alarm_path ?? '',
    String(event?.alarm_size ?? '')
  ].join('\u0000');
}

/** Тихая строка-заголовок будильника: имя одного или число сработавших. */
export function alarmEntryLine(origin: InputOrigin | null | undefined, text: string): string | null {
  if (origin?.kind !== 'alarm') return null;
  // Текст доставки разбирается один раз на ввод: пересборка окна и снимок не гоняют регулярки заново.
  const key = alarmLineKey(origin);
  const known = alarmLines.get(origin);
  if (known && known.key === key && known.text === text) return known.line;
  const line = alarmTitleLine(origin, text);
  alarmLines.set(origin, { key, text, line });
  return line;
}

function alarmTitleLine(origin: InputOrigin, text: string): string {
  const event = (origin as AlarmOrigin).event;
  const count = alarmFiredCount(origin, text);
  if (count > 1)
    return `${fmt.plural(count, ['Сработал', 'Сработали', 'Сработали'])} ${count} ${fmt.plural(
      count,
      ['будильник', 'будильника', 'будильников']
    )}`;
  return alarmEventLine({
    alarm_key: event?.alarm_key,
    fired_reason: event?.fired_reason,
    alarm_path: event?.alarm_path,
    alarm_size: event?.alarm_size
  });
}

export function isLongText(text: string): boolean {
  return text.length > LEGACY_LIMIT;
}

export function collapsedText(text: string): string {
  return isLongText(text) ? `${text.slice(0, LEGACY_LIMIT)}…` : text;
}

export const LEGACY_CAPTION = 'Сообщение хаба';
