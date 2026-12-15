import { subscriptionName } from "#lib/limits/registry.js";
/** Подписи значений протокола: хранимые значения не меняются, сырая строка на экран не попадает. */

type Value = string | null | undefined;

function lookup(map: Record<string, string>, value: Value): string | undefined {
  return value && Object.hasOwn(map, value) ? map[value] : undefined;
}

export const PERMISSION_MODES = ["owner", "ask", "bypass", "read_only"] as const;

/** Новая сессия запускается без подтверждений: решение владельца. */
export const DEFAULT_PERMISSION_MODE = "bypass";

const PERMISSION_LABELS: Record<string, string> = {
  owner: "Как в настройках CLI",
  ask: "Спрашивать",
  bypass: "Без подтверждений",
  read_only: "Только чтение",
};

/** Пустой режим хранят сессии, созданные до выбора режима в форме: хаб запускает их как `owner`. */
export function permissionValue(value: Value): string {
  return value || "owner";
}

export function permissionLabel(value: Value): string {
  return lookup(PERMISSION_LABELS, permissionValue(value)) ?? "Другой режим";
}

const PERMISSION_HINTS: Record<string, Record<string, string>> = {
  claude: {
    owner:
      "Режим не передаётся: Claude Code берёт режим по умолчанию из своих настроек, ~/.claude/settings.json. В режиме «не спрашивать» (dontAsk) работает только список разрешённых действий, остальное отклоняется молча, без карточки.",
    ask: "Claude Code спрашивает о действиях вне списка разрешённых: решение приходит карточкой.",
    bypass: "Claude Code выполняет всё без подтверждений, карточек разрешений не будет.",
    read_only: "Режим plan: Claude Code читает и планирует, файлы не меняет.",
  },
  codex: {
    owner:
      "Режим не передаётся: Codex берёт approval_policy и sandbox_mode из своей конфигурации, ~/.codex/config.toml.",
    ask: "Codex работает без песочницы. Команды и правки могут выполняться без вопроса.",
    bypass: "Codex выполняет всё без подтверждений и без песочницы.",
    read_only: "Codex работает в песочнице только для чтения, но может запросить выход из неё карточкой.",
  },
  opencode: {
    owner:
      "Режим не передаётся: OpenCode берёт правила из своей конфигурации, opencode.json. По умолчанию это выполнение без вопросов.",
    ask: "OpenCode спрашивает перед каждым действием: решение приходит карточкой.",
    bypass: "OpenCode выполняет всё без подтверждений.",
    read_only:
      "OpenCode читает и ищет, а запись и команды модели не предлагаются.",
  },
  pi: {
    owner:
      "Режим не передаётся: действуют настройки и доверие самого Pi, гейт canterlot вызовы не задерживает. Расширения владельца могут спрашивать сами.",
    ask: "Pi спрашивает перед каждым несвободным инструментом: решение приходит карточкой.",
    bypass: "Pi выполняет всё без подтверждений, карточек разрешений не будет.",
    read_only:
      "Pi читает и ищет по свободным инструментам, а запись и команды гейт блокирует.",
  },
};

const PRESET_CHANGE_NOTE =
  "Смена инструкций перезапускает агента между ходами с сохранением истории. Пока идёт фоновая работа, смена ждёт её конца: задачи не останавливаются.";
const PRESET_CHANGE_NOTE_PI =
  "Смена инструкций перезапускает агента между ходами с сохранением истории. Pi не сообщает о фоновой работе, и перезапуск её не ждёт.";
const PRESET_CHANGE_NOTE_OPENCODE =
  "Смена инструкций действует со следующего хода без перезапуска, фоновые задачи продолжат работать. Переход на «Как у владельца» и обратно перезапускает агента и останавливает их.";

/** Хаб принимает картинку для любой сессии OpenCode: модель без такого ввода получает путь. */
export function modelImagesNote(images: boolean | null | undefined): string {
  return images === false
    ? "Модель не принимает картинки: вложение придёт ей путём к файлу."
    : "";
}

export function presetChangeNote(provider: Value): string {
  if (provider === "opencode") return PRESET_CHANGE_NOTE_OPENCODE;
  if (provider === "pi") return PRESET_CHANGE_NOTE_PI;
  return PRESET_CHANGE_NOTE;
}

export function permissionHint(value: Value, provider: Value): string {
  const family =
    provider === "codex" || provider === "opencode" || provider === "pi"
      ? provider
      : "claude";
  return lookup(PERMISSION_HINTS[family] ?? {}, permissionValue(value)) ?? "";
}

const CODEX_SANDBOX_NOTE =
  "Песочница Codex недоступна на этой машине, поэтому режим «только чтение» выключен.";

/** Подсказка выбора режима: у выбранного режима своя, плюс почему на машине нет «только чтения». */
export function permissionPickerHint(
  value: Value,
  provider: Value,
  sandboxUnavailable: string | null | undefined,
): string {
  return [permissionHint(value, provider), sandboxUnavailable ? CODEX_SANDBOX_NOTE : ""]
    .filter(Boolean)
    .join(" ");
}

/** Каталог машины пуст: у агента нет ни одной доступной модели. */
export const NO_MODELS_HINT =
  "Этому агенту на машине недоступна ни одна модель: проверьте его вход и список провайдеров.";

const EFFORT_LABELS: Record<string, string> = {
  default: "По умолчанию",
  none: "Без рассуждений",
  minimal: "Минимальное",
  low: "Низкое",
  medium: "Обычное",
  high: "Высокое",
  xhigh: "Очень высокое",
  max: "Максимальное",
};

export function effortLabel(value: Value): string {
  return lookup(EFFORT_LABELS, value) ?? "Другое усилие";
}

const EXECUTION_STATES: Record<string, string> = {
  idle: "Не запущено",
  live: "Работает",
  created: "Создаётся",
  starting: "Запускается",
  running: "Работает",
  stopping: "Останавливается",
  stopped: "Остановлено",
  failed: "Сбой",
  owner_lost: "Связь с исполнением потеряна",
};

export function executionStateLabel(value: Value): string {
  return lookup(EXECUTION_STATES, value) ?? "Состояние неизвестно";
}

const FAILURES: Record<string, string> = {
  owner_lost: "потерян владелец исполнения",
  context_exhausted: "исчерпан контекст",
  crashed: "процесс завершился с ошибкой",
  start_failed: "не удалось запустить",
  codex_state_backfill_stuck:
    "застряло обновление базы Codex: перенесите state_5.sqlite из домашнего каталога canterlot и запустите снова",
  protocol_incompatible: "несовместимый протокол агента",
  start_rejected: "запуск отклонён машиной",
  codex_sandbox_unavailable:
    "песочница Codex недоступна на машине: смените режим сессии или проверьте песочницу",
  worktree_not_git: "исходная папка не репозиторий git",
  worktree_base_unknown: "неизвестная база для рабочей копии",
  worktree_failed: "не удалось подготовить рабочую копию",
  cli_incompatible: "несовместимая версия CLI",
  auth_required: "агенту нужна авторизация",
  provider_go_access:
    "подписка OpenCode Go не активна: приостановлена, истекла или закончилась, продлите её в OpenCode Console",
  provider_region:
    "модель недоступна в регионе, выбранном в настройках OpenCode: выберите другую модель или смените регион в настройках OpenCode",
  provider_account_disabled:
    "аккаунт провайдера отключён: вход заново не поможет, нужна апелляция у провайдера",
  provider_billing:
    "оплата или баланс провайдера: проверьте баланс API или подписку",
  storage_failure: "ошибка хранилища на машине",
  supervisor_died: "процесс сопровождения завершился",
  admin_resolved: "закрыто администратором",
  invalid_instructions: "инструкции не подошли агенту",
  session_stuck: "один и тот же отказ провайдера подряд",
};

/** Причина сбоя строчными: подставляется после «Сбой:» и в текст карточки. */
export function failureLabel(value: Value): string {
  return lookup(FAILURES, value) ?? "причина неизвестна";
}

/** Короткая причина остановки очереди: одна строка для шапки, списка и карточки. */
const PAUSES: Record<string, string> = {
  user_stop: "вы остановили работу",
  fatal_error: "ошибка агента",
  repeated_failure: "одна и та же ошибка повторилась три раза подряд",
  process_exited: "процесс агента завершился",
  limit_reached: "достигнут лимит провайдера",
  unconfirmed_delivery: "приём сообщения не подтверждён",
  owner_lost: "потерян владелец исполнения",
  restore_pending: "ждёт сверки после восстановления",
  hibernated: "сессия усыплена",
  session_stuck: "один и тот же отказ провайдера подряд",
  context_exhausted: "исчерпан контекст",
};

export function pauseReasonLabel(value: Value): string {
  return lookup(PAUSES, value) ?? "очередь остановлена";
}

const COMPACTION: Record<string, string> = {
  requested: "Контекст сжимается",
  failed: "Сжатие не удалось",
};

/** Ход сжатия контекста на карточке застрявшей сессии. */
export function compactionLabel(value: Value): string | undefined {
  return lookup(COMPACTION, value);
}

/** Причина повтора запроса к модели из `Evidence::Working.retry` хаба. */
export interface RetryFacts {
  attempt: number;
  max_retries?: number | null;
  delay_ms: number;
  http_status?: number | null;
  category: string;
  no_response_waited_ms?: number | null;
}

const RETRY_CATEGORY: Record<string, string> = {
  overloaded: "перегрузка",
  rate_limit: "лимит",
  server_error: "ошибка сервера",
  authentication_failed: "ошибка доступа",
  oauth_org_not_allowed: "ошибка доступа",
  account_on_hold: "ошибка доступа",
  billing_error: "оплата или баланс",
  cloud_credential_error: "ошибка доступа",
  invalid_request: "ошибка запроса",
  model_not_found: "ошибка запроса",
  max_output_tokens: "ошибка запроса",
};

/** «3 мин 05 с», «45 с»: секунды при минутах с ведущим нулём, чтобы ширина не прыгала. */
function minutesSeconds(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  return minutes > 0
    ? `${minutes} мин ${String(seconds).padStart(2, "0")} с`
    : `${seconds} с`;
}

function isRetryFacts(value: unknown): value is RetryFacts {
  const retry = value as Partial<RetryFacts> | null | undefined;
  return (
    !!retry &&
    typeof retry === "object" &&
    Number.isFinite(retry.attempt) &&
    Number.isFinite(retry.delay_ms) &&
    typeof retry.category === "string"
  );
}

/**
 * Подпись фазы при повторе запроса к модели или `null`, когда фаза не повтор.
 * Типизированная причина от хаба важнее строки: `summary` читают только старые хабы
 * (`retry <попытка>` от OpenCode, `retry <попытка>/<потолок>` от Claude Code).
 * Отсчёт «через N с» считается от `since` (начало фазы на хабе) и исчезает на нуле.
 */
export function retryText(input: {
  retry: unknown;
  summary: Value;
  since: number | null;
  now: number;
}): string | null {
  if (isRetryFacts(input.retry)) {
    const retry = input.retry;
    const attempt = retry.max_retries
      ? `попытка ${retry.attempt} из ${retry.max_retries}`
      : `попытка ${retry.attempt}`;
    const left =
      input.since === null ? 0 : retry.delay_ms - Math.max(0, input.now - input.since);
    const countdown = left > 0 ? `через ${minutesSeconds(Math.ceil(left / 1000) * 1000)}` : "";
    if (retry.no_response_waited_ms) {
      return [`Нет ответа ${minutesSeconds(retry.no_response_waited_ms)}`, attempt, countdown]
        .filter(Boolean)
        .join(" · ");
    }
    const reason = lookup(RETRY_CATEGORY, retry.category) ?? "ошибка";
    const status = retry.http_status ? ` (${retry.http_status})` : "";
    return [`Повторяет запрос к модели: ${attempt}`, `${reason}${status}`, countdown]
      .filter(Boolean)
      .join(" · ");
  }
  const legacy =
    typeof input.summary === "string" ? /^retry (\d+)(?:\/(\d+))?$/.exec(input.summary) : null;
  if (!legacy) return null;
  return legacy[2]
    ? `Повторяет запрос к модели, попытка ${legacy[1]} из ${legacy[2]}`
    : `Повторяет запрос к модели, попытка ${legacy[1]}`;
}

const OUTCOMES: Record<string, string> = {
  user_stop: "Остановлено вами",
  force_stopped: "Остановлено принудительно",
  normal_exit: "Завершено штатно",
  start_cancelled: "Запуск отменён",
  machine_shutdown: "Остановлено перед выключением машины",
  rewound: "Остановлено для отката",
  rewind_undone: "Остановлено: откат отменён",
};

export function executionOutcomeLabel(value: Value): string {
  const known = lookup(OUTCOMES, value);
  if (known) return known;
  const failure = lookup(FAILURES, value);
  return failure ? capitalize(failure) : "Итог неизвестен";
}

const SCOPE_STATUSES: Record<string, string> = {
  idle: "Не подключено",
  loading_snapshot: "Загружается",
  subscribing: "Подключается",
  live: "На связи",
  gap_recovery: "Восстанавливает пропуск",
  reconnecting: "Переподключается",
  forbidden: "Нет доступа",
  deleted: "Сессия удалена",
  incompatible: "Нужно обновить приложение",
  degraded: "Синхронизация не удаётся",
};

export function scopeStatusLabel(value: Value): string {
  return lookup(SCOPE_STATUSES, value) ?? "Состояние неизвестно";
}

const DIAGNOSTIC_KINDS: Record<string, string> = {
  limit_reached: "Достигнут лимит",
  block_conflicting_final: "Расхождение итогового текста",
  adapter_diagnostic: "Сообщение адаптера",
  state_divergence: "Расхождение состояния",
  block_revision_gap: "Пропуск в потоке блока",
  block_checksum_mismatch: "Контрольная сумма блока не совпала",
};

export function diagnosticKindLabel(value: Value): string {
  return lookup(DIAGNOSTIC_KINDS, value) ?? "Служебное событие";
}

const DIAGNOSTIC_EVENT_TYPES: Record<string, string> = {
  codex_state_backfill: "Codex обновляет свою базу",
  codex_state_backfill_stuck: "застряло обновление базы Codex",
};

/** Причина события адаптера по-русски; неизвестную показываем как есть. */
export function diagnosticEventLabel(value: Value): string | undefined {
  return lookup(DIAGNOSTIC_EVENT_TYPES, value);
}

const BLOCK_ENDS: Record<string, string> = {
  interrupted: "Прервано",
  stopped: "Исполнение остановлено",
  process_exited: "Процесс агента завершился",
  machine_rebooted: "Машина перезагружена",
};

export function blockEndLabel(value: Value): string {
  const known = lookup(BLOCK_ENDS, value);
  if (known) return known;
  const failure = lookup(FAILURES, value);
  return failure ? capitalize(failure) : "Ответ оборвался";
}

const REJECTIONS: Record<string, string> = {
  generation_closed: "Исполнение уже завершено",
  execution_stopped: "Исполнение остановлено",
  execution_terminal: "Исполнение завершилось",
  too_late: "Сообщение уже передано агенту",
  transmission_started: "Сообщение уже передаётся агенту",
  already_transmitted: "Сообщение уже передано агенту",
  undetermined: "Приём не подтверждён",
  unsupported_command: "Машина не поддерживает это действие",
  capability_missing: "Машина не поддерживает это действие",
  request_closed: "Запрос уже закрыт",
};

export function rejectionLabel(value: Value): string {
  return lookup(REJECTIONS, value) ?? "Сообщение не принято";
}

const BRANCH_START_REASONS: Record<string, string> = {
  harness_unsupported: "Выбранный агент не умеет начинать ветку нативно",
  harness_differs: "Другой агент получает историю текстом",
  machine_mismatch: "Родная сессия источника осталась на другой машине",
  no_cut_point: "У сообщения нет точки разреза в родной сессии",
  execution_rewound: "Исполнение сообщения отменено откатом",
  prefix_inside_cut: "Нужная часть истории входит в само сообщение",
  capability_missing: "Воркер машины ещё не умеет нативную ветку, обновите воркер",
  compaction_boundary: "Сообщение раньше сжатия контекста Claude Code",
  model_unknown: "Выбранная модель неизвестна на этой машине",
  media_incompatible: "В истории есть картинки, а модель их не принимает",
  fork_failed: "Прошлая попытка нативного старта не удалась",
};

/** Почему ветка начнётся текстом; будущий код не показывается владельцу как есть. */
export function branchStartReasonLabel(value: Value): string {
  return lookup(BRANCH_START_REASONS, value) ?? "История будет передана текстом";
}

/** Путь старта ветки одной строкой: владелец читает её на телефоне. */
export function branchStartPathLabel(value: Value): string {
  return value === "native" ? "Контекст агента переносится целиком" : "История передаётся текстом";
}

const SETTING_KEYS: Record<string, string> = {
  model: "модель",
  effort: "усилие",
  permission_mode: "режим разрешений",
  instruction_profile: "инструкции",
};

export function settingKeyLabel(value: Value): string {
  return lookup(SETTING_KEYS, value) ?? "настройка";
}

const AVAILABILITY: Record<string, string> = {
  available: "В сети",
  ready: "В сети",
  degraded: "Связь нестабильна",
  unavailable: "Не в сети",
};

export function availabilityLabel(value: Value): string {
  return lookup(AVAILABILITY, value) ?? "Не в сети";
}

const PROVIDERS: Record<string, string> = {
  claude: "Claude",
  codex: "Codex",
  opencode: "OpenCode",
  pi: "Pi",
  kimi: "Kimi",
  gemini: "Gemini",
};

/** Подписки называет реестр лимитов, остальные провайдеры — местный список. */
export function providerLabel(value: Value): string {
  const id = value?.toLowerCase();
  return (id ? subscriptionName(id) : undefined) ?? lookup(PROVIDERS, id) ?? "Другой провайдер";
}

function capitalize(text: string): string {
  return text.charAt(0).toLocaleUpperCase("ru-RU") + text.slice(1);
}

/** Название инструмента, через который идёт сессия: как в макете, без слова Code. */
export function harnessLabel(harness: { title?: string; provider?: string } | null | undefined): string {
  return lookup(PROVIDERS, harness?.provider?.toLowerCase()) ?? harness?.title ?? "Агент";
}

const HARNESS_TITLES: Record<string, string> = {
  claude_code: "Claude Code",
  claude: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  pi: "Pi",
  "synthetic-codex": "Codex",
  "synthetic-opencode": "OpenCode",
  "synthetic-pi": "Pi",
};

/** Подпись харнесса по его идентификатору из каталога и привязок. */
export function harnessTitle(value: Value): string {
  const id = value?.toLowerCase();
  return (id ? lookup(HARNESS_TITLES, id) : undefined)
    ?? lookup(PROVIDERS, id)
    ?? value
    ?? "Агент";
}

/**
 * Человеческое имя модели: `claude-fable-5-2` — «Fable 5.2», `opus[1m]` — «Opus 1M»,
 * `gpt-6.1-sol` — «GPT-6.1 Sol». У `провайдер/модель` остаётся модель как есть.
 */
export const modelLabel = (value: string): string => {
  const base = value.replace(/\[1m\]$/i, '');
  if (base !== value) return `${modelLabel(base)} 1M`;
  const claude = /^claude-([a-z]+)-(\d+)(?:-(\d{1,2}))?(?:-\d{8})?$/.exec(value);
  if (claude) {
    const [, family = '', major, minor] = claude;
    return `${capitalize(family)} ${minor ? `${major}.${minor}` : major}`;
  }
  const gpt = /^gpt-(\d+(?:\.\d+)?)((?:-[a-z0-9]+)*)$/.exec(value);
  if (gpt) {
    const [, version = '', rest = ''] = gpt;
    return [`GPT-${version}`, ...rest.split('-').filter(Boolean).map(capitalize)].join(' ');
  }
  if (/^[a-z]+$/.test(value)) return capitalize(value);
  return value.slice(value.indexOf('/') + 1);
};

/** Провайдеры моделей одного харнесса: у OpenCode это Zen и подписка Go, бесплатный лимит у каждого свой. */
const MODEL_PROVIDERS: Record<string, string> = {
  opencode: "OpenCode Zen",
  "opencode-go": "OpenCode Go",
};

/** Название провайдера по началу id модели (`opencode/big-pickle`); без названия — сам id. */
export function modelProviderLabel(model: string): string {
  const id = model.includes("/") ? model.slice(0, model.indexOf("/")) : model;
  return lookup(MODEL_PROVIDERS, id) ?? id;
}

/**
 * Бесплатный лимит называет провайдера моделей, а не модель: он общий для его бесплатных
 * моделей на машине. «Бесплатный лимит OpenCode Zen до 00:00».
 */
export function freeLimitText(model: string, when = ""): string {
  const label = `Бесплатный лимит ${modelProviderLabel(model)}`;
  return when ? `${label} до ${when}` : label;
}

/**
 * Модель сессии для шапки и строки: конкретная версия, если хаб её знает
 * (`fable[1m]` → «Fable 5.2 1M»), иначе имя псевдонима.
 */
export function resolvedModelLabel(model: string, resolved?: string | null): string {
  if (!resolved || resolved === model) return modelLabel(model);
  const wide = /\[1m\]$/i.test(model) && !/\[1m\]$/i.test(resolved);
  return `${modelLabel(resolved)}${wide ? ' 1M' : ''}`;
}

/** Подсказка по требованию: какой псевдоним во что разрешился, `fable[1m] → claude-fable-5-2`. */
export function modelAliasNote(model: string, resolved?: string | null): string {
  return resolved && resolved !== model ? `${model} → ${resolved}` : '';
}
