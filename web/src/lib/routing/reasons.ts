// Причины маршрута и очереди приходят от хаба одной английской строкой: строки
// известного вида переводятся здесь, незнакомые показываются как есть.
import { fmt } from '#lib/format/ru.js';
import { harnessTitle, modelLabel, providerLabel } from '#lib/format/labels.js';

const NBSP = ' ';

const WINDOWS: Record<string, string> = {
  weekly: 'неделя',
  weekly_fable: 'Fable, неделя',
  five_hour: '5 часов',
  monthly: 'месяц'
};

const UNITS: Record<string, string> = { min: 'мин', h: 'ч', d: 'дн.' };

const SESSION_STATES: Record<string, string> = {
  idle: 'простаивает',
  stopped: 'остановлена',
  failed: 'сорвалась',
  stalled: 'зависла'
};

/** Число хаба («83», «2.1») по-русски: десятичная запятая. */
function number(value: string): string {
  return value.replace('.', ',');
}

function percent(value: string): string {
  return `${number(value)}${NBSP}%`;
}

function provider(value: string): string {
  const label = providerLabel(value);
  return label === 'Другой провайдер' ? value : label;
}

function windowName(value: string): string {
  return WINDOWS[value] ?? value;
}

/**
 * «14:32 UTC» хаба во время владельца: ближайший такой момент, не дальше
 * полусуток в прошлом (хаб пишет сброс, который ещё впереди).
 */
export function utcClock(hhmm: string, now: number = Date.now()): string {
  const match = /^(\d{1,2}):(\d{2})$/.exec(hhmm);
  if (!match) return hhmm;
  const base = new Date(now);
  let at = Date.UTC(base.getUTCFullYear(), base.getUTCMonth(), base.getUTCDate(), Number(match[1]), Number(match[2]));
  if (at < now - 12 * 3_600_000) at += 86_400_000;
  return fmt.clock(at);
}

type Rule = [RegExp, (match: RegExpExecArray, now: number) => string];

/** Окно в причине прогноза хаба: `weekly`, `five-hour`, `monthly`. */
const PROJECTED_WINDOWS: Record<string, string> = {
  weekly: 'неделя',
  weekly_fable: 'Fable, неделя',
  'five-hour': '5 ч',
  monthly: 'месяц'
};

const RULES: Rule[] = [
  [
    // Прогноз маршрута: за ожидаемое время задачи окно перейдёт порог.
    // Имя провайдера впереди необязательно: так же, как у причины «weekly 83% > 80%».
    /^(?:([a-z_]+) )?(weekly_fable|weekly|five-hour|monthly) (\d+)% now, projected (\d+)% in (\d+) min > (\d+)%$/,
    (m) =>
      (m[1] ? `${provider(m[1])} — ` : '') +
      `${PROJECTED_WINDOWS[m[2]!]} ${percent(m[3]!)}, через ${m[5]}${NBSP}мин будет ~${percent(m[4]!)} при пороге ${percent(m[6]!)}`
  ],
  [
    /^([a-z_]+) (weekly_fable|weekly|five_hour|monthly) ([\d.]+)% > ([\d.]+)%$/,
    (m) => `${provider(m[1]!)} — ${windowName(m[2]!)} ${percent(m[3]!)} при пороге ${percent(m[4]!)}`
  ],
  [
    /^quota paused(?: until (\d{1,2}:\d{2}) UTC)?$/,
    (m, now) => (m[1] ? `квота на паузе до ${utcClock(m[1], now)}` : 'квота на паузе')
  ],
  [
    /^([a-z_]+) (weekly_fable|weekly|five_hour|monthly) limits unknown(?: \(observed (\d+) (min|h|d) ago\))?$/,
    (m) =>
      `лимиты ${provider(m[1]!)} (${windowName(m[2]!)}) неизвестны` +
      (m[3] ? `: последнее наблюдение ${m[3]}${NBSP}${UNITS[m[4]!] ?? m[4]} назад` : '')
  ],
  [/^limits unknown$/, () => 'лимиты неизвестны'],
  [/^(\d+) of (\d+) (.+) sessions busy$/, (m) => `занято ${m[1]} из ${m[2]} сессий ${modelLabel(m[3]!)}`],
  [/^not in the owner's list$/, () => 'не в белом списке владельца'],
  [/^not available on this machine$/, () => 'нет на этой машине'],
  [/^excluded for workdir (.+)$/, (m) => `исключена для каталога ${m[1]}`],
  [/^level (\S+) not in candidate levels$/, (m) => `уровень ${m[1]} не входит в уровни кандидата`],
  [
    /^effort (?:Some\()?"?([^")]+)"?\)? not available for model (.+)$/,
    (m) => `усилие ${m[1]} недоступно для модели ${modelLabel(m[2]!)}`
  ],
  [/^permission mode (\S+) not available for (\S+)$/, (m) => `режим разрешений ${m[1]} недоступен для ${m[2]}`],
  [
    /^disk ([\d.]+) GB free < ([\d.]+) GB$/,
    (m) => `диск: свободно ${number(m[1]!)}${NBSP}ГБ при минимуме ${number(m[2]!)}${NBSP}ГБ`
  ],
  [/^disk ([\d.]+)% free < ([\d.]+)%$/, (m) => `диск: свободно ${percent(m[1]!)} при минимуме ${percent(m[2]!)}`],
  [/^load ([\d.]+) > ([\d.]+) per core$/, (m) => `нагрузка ${number(m[1]!)} на ядро при пороге ${number(m[2]!)}`],
  [
    /^memory ([\d.]+) GB available < ([\d.]+) GB$/,
    (m) => `память: доступно ${number(m[1]!)}${NBSP}ГБ при минимуме ${number(m[2]!)}${NBSP}ГБ`
  ],
  [
    /^(\d+) spawns? in the last hour; the next slot opens at (\d{1,2}:\d{2}) UTC$/,
    (m, now) => `${m[1]} ${fmt.plural(Number(m[1]), ['запуск', 'запуска', 'запусков'])} за час, следующий в ${utcClock(m[2]!, now)}`
  ],
  [
    /^(\d+) of (\d+) delegates are working$/,
    (m) => `уже работают ${m[1]} ${fmt.plural(Number(m[1]), ['помощник', 'помощника', 'помощников'])}`
  ],
  [/^the previous child started less than \d+s ago$/, () => 'пауза между запусками'],
  [/^the machine is not connected$/, () => 'машина не подключена'],
  [/^machine metrics stale$/, () => 'метрики машины устарели'],
  [/^nearest limit reset at (\d{1,2}:\d{2}) UTC$/, (m, now) => `ближайший сброс лимита в ${utcClock(m[1]!, now)}`],
  [/^quota limits are unavailable$/, () => 'лимиты сейчас недоступны'],
  [/^binding_conflict$/, () => 'конфликт привязки источников лимитов; исправьте настройку источников'],
  [/^quota_binding_changed$/, () => 'привязка источников лимитов изменилась; проверьте настройку заново'],
  [/^delivery_changed$/, () => 'условия следующей доставки изменились; сообщение перепроверяется'],
  [/^model_unlisted$/, () => 'ожидающая модель не подтверждена каталогом машины'],
  [/^quota_conflict$/, () => 'конфликт привязки источников лимитов'],
  [/^quota_hold$/, () => 'удержание лимита или резерва подписки'],
  [/^model id lacks a non-empty provider prefix$/, () => 'у модели нет непустого префикса провайдера; подписка не определена'],
  [/^pending model is not in the catalog$/, () => 'ожидающая модель не подтверждена каталогом машины'],
  [/^missing model$/, () => 'модель не выбрана'],
  [/^unknown harness$/, () => 'харнесс неизвестен'],
  [/^quota binding conflict for ([^/]+)\/(.+): foreign owner$/, (m) => bindingConflict(m[1]!, m[2]!, 'владелец снимка не совпадает')],
  [/^quota binding conflict for ([^/]+)\/(.+): target machine is missing$/, (m) => bindingConflict(m[1]!, m[2]!, 'машина из привязки не найдена у владельца')],
  [/^quota binding conflict for ([^/]+)\/(.+): multiple local accounts (.+) on the target machine; choose a binding$/, (m) => bindingConflict(m[1]!, m[2]!, `на машине несколько локальных меток одной подписки (${m[3]!}); выберите явную привязку`)],
  [/^quota binding conflict for ([^/]+)\/(.+): target account (.+) differs from local source (.+); choose a binding$/, (m) => bindingConflict(m[1]!, m[2]!, `автоматическая метка ${m[3]!} расходится с локальным источником ${m[4]!}; нужна явная привязка`)],
  [/^quota binding conflict for ([^/]+)\/(.+): manual target ([^ ]+) is unavailable; fix the binding$/, (m) => bindingConflict(m[1]!, m[2]!, `выбранная вручную пара ${m[3]!} больше не предлагается; исправьте привязку`)],
  [/^quota binding conflict for ([^/]+)\/(.+): native source cannot be redirected to (.+)$/, (m) => bindingConflict(m[1]!, m[2]!, `нативный источник нельзя перенаправить на ${m[3]!}`)],
  [/^quota binding conflict for ([^/]+)\/(.+): stored binding rule is invalid$/, (m) => bindingConflict(m[1]!, m[2]!, 'сохранённое правило привязки недопустимо; сбросьте его')]
];

function bindingConflict(harness: string, model: string, why: string): string {
  return `Конфликт привязки ${harnessTitle(harness)} · ${model}: ${why}`;
}

/** Одна причина: известный вид по-русски, иначе исходный текст. */
export function reasonText(raw: string | null | undefined, now: number = Date.now()): string {
  const text = (raw ?? '').trim().replace(/\.$/, '');
  if (!text) return '';
  for (const [pattern, render] of RULES) {
    const match = pattern.exec(text);
    if (match) return render(match, now);
  }
  return text;
}

function cleanupText(list: string): string | null {
  const names = list.split(', ').map((item) => {
    const match = /^(.+) (idle|stopped|failed|stalled) (\d+) h$/.exec(item);
    return match ? `«${match[1]}» ${SESSION_STATES[match[2]!] ?? match[2]} ${match[3]}${NBSP}ч` : null;
  });
  if (names.some((name) => name === null)) return null;
  return `Место освободит приём результата: ${names.join(', ')}`;
}

/**
 * Строка `detail` очереди или стража: части через «; », после точки — кандидаты
 * на уборку. Каждая часть переводится отдельно.
 */
export function detailText(raw: string | null | undefined, now: number = Date.now()): string {
  const text = (raw ?? '').trim();
  if (!text) return '';
  const whole = reasonText(text, now);
  if (whole !== text.replace(/\.$/, '')) return whole;
  const cleanup = /^(.*?)\.\s+(.+): session_accept frees their worktrees and target dirs\.?$/.exec(text);
  const main = cleanup ? cleanup[1]! : text;
  const parts = main
    .replace(/\.$/, '')
    .split('; ')
    .map((part) => reasonText(part, now))
    .filter(Boolean);
  const head = parts.join('; ');
  const tail = cleanup ? cleanupText(cleanup[2]!) : null;
  if (cleanup && !tail) return text;
  return tail ? `${head}. ${tail}` : head;
}

/** Коды структурного отказа «Запустить сейчас» (`details.spawn_refusal.code`). */
const REFUSAL_TEXT: Record<string, string> = {
  not_in_whitelist: 'не в белом списке владельца',
  permission_mode_too_wide: 'режим разрешений шире родительского',
  codex_sandbox_unavailable: 'песочница Codex недоступна на машине запуска',
  machine_unavailable: 'машина недоступна',
  capability_missing: 'требуется обновление воркера',
  no_executor_available: 'нет доступного исполнителя',
  invalid_arguments: 'некорректные параметры запуска',
  harness_unknown: 'агент не установлен на машине',
  model_unknown: 'модель отсутствует в каталоге агента',
  effort_not_allowed: 'усилие недоступно для модели',
  workdir_not_allowed: 'рабочий каталог вне разрешённых',
  domain_mismatch: 'каталог относится к другому домену памяти',
  remote_work_disabled: 'машина не принимает работу других машин',
  profile_unknown: 'инструкции не найдены',
  conversation_closed: 'разговор закрыт',
  queue_full: 'очередь запусков заполнена',
  rate_limited: 'слишком много запусков',
  machine_busy: 'машина занята',
  parent_stopped: 'сессия-родитель остановлена',
  parent_archived: 'сессия-родитель в архиве',
  cancelled: 'запуск отменён',
  expired: 'срок ожидания вышел',
  job_failed: 'задание запуска сорвалось',
  internal_error: 'внутренняя ошибка хаба'
};

/** Отказ «Запустить сейчас»: русский текст по коду, иначе сообщение хаба. */
export function refusalText(code: string, message: string): string {
  return REFUSAL_TEXT[code] ?? message.trim();
}

const QUEUE_REASONS: Record<string, string> = {
  rate: 'частота запусков',
  concurrency: 'исполнители заняты',
  limits: 'лимиты провайдера',
  resources: 'машина занята',
  machine_offline: 'машина запуска не в сети',
  children: 'Ждёт',
  stagger: 'Ждёт'
};

/** Причина постановки в очередь: `rate`, `concurrency`, `limits`, `resources`, `machine_offline`, `children`, `stagger`. */
export function queueReasonLabel(reason: string): string {
  return QUEUE_REASONS[reason] ?? reason;
}

const VERDICTS: Record<string, string> = {
  chosen: 'выбран',
  skipped: 'пропущен',
  level: 'не тот уровень',
  limits_over: 'выше порога',
  projected_over_threshold: 'превысит порог',
  limits_unknown: 'лимиты неизвестны',
  quota_paused: 'квота на паузе',
  quota_conflict: 'конфликт привязки',
  binding_conflict: 'конфликт привязки',
  parallel_busy: 'занят',
  excluded_workdir: 'исключён для каталога'
};

export function verdictLabel(verdict: string): string {
  return VERDICTS[verdict] ?? verdict;
}
