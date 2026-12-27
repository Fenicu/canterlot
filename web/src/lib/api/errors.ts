import {
  ApiError,
  AuthRequired,
  HUB_UNAVAILABLE,
  NetworkError,
} from "#lib/api/http.js";
import type { components } from "#lib/api/generated/openapi.js";

export type ErrorCode = components["schemas"]["ErrorCode"];

export type ErrorAction =
  | "retry_same_key"
  | "new_operation"
  | "restore_connection"
  | "check_acceptance"
  | "stop_process"
  | "sign_in_again"
  | "reload"
  | "none";

interface ErrorDescriptor {
  action: ErrorAction;
  message: string;
}

const ACTION_LABEL: Record<ErrorAction, string | null> = {
  retry_same_key: "Повторить",
  new_operation: "Отправить заново",
  restore_connection: "Проверить связь",
  check_acceptance: "Проверить принятие",
  stop_process: "Остановить процесс",
  sign_in_again: "Войти снова",
  reload: "Обновить страницу",
  none: null,
};

const ERROR_TABLE: Record<ErrorCode, ErrorDescriptor> = {
  unauthenticated: {
    action: "sign_in_again",
    message: "Требуется вход",
  },
  invalid_credentials: {
    action: "none",
    message: "Неверный логин или пароль",
  },
  too_many_attempts: {
    action: "none",
    message: "Слишком много попыток входа, повторите позже",
  },
  session_revoked: {
    action: "sign_in_again",
    message: "Сеанс завершён",
  },
  session_expired: {
    action: "sign_in_again",
    message: "Сеанс завершён из-за бездействия",
  },
  reauth_required: {
    action: "none",
    message: "Подтвердите вход паролем или ключом доступа",
  },
  wrong_password: {
    action: "none",
    message: "Неверный пароль",
  },
  qr_expired: {
    action: "none",
    message: "Код входа устарел или уже использован",
  },
  qr_approvals_exhausted: {
    action: "none",
    message: "Этот сеанс уже подтвердил 5 входов по QR",
  },
  passkey_rejected: {
    action: "none",
    message: "Ключ доступа не подошёл",
  },
  no_passkeys: {
    action: "none",
    message: "Ключи доступа не добавлены",
  },
  passkeys_unavailable: {
    action: "none",
    message: "Ключи доступа недоступны для адреса хаба",
  },
  origin_rejected: {
    action: "none",
    message:
      "Адрес приложения не разрешён в настройках хаба (allowed_origins)",
  },
  invalid_request: {
    action: "none",
    message: "Некорректный запрос",
  },
  invalid_offset: {
    action: "none",
    message: "Недопустимое смещение",
  },
  not_found: {
    action: "none",
    message: "Не найдено",
  },
  method_not_allowed: {
    action: "none",
    message: "Метод не поддерживается",
  },
  idempotency_conflict: {
    action: "new_operation",
    message: "Повтор не совпал с исходной отправкой, отправьте заново",
  },
  draft_revision_conflict: {
    action: "none",
    message: "Черновик уже изменён с другого устройства",
  },
  stale_revision: {
    action: "reload",
    message: "Настройки облака изменились, обновите их",
  },
  system_conversation: {
    action: "none",
    message: "Служебный разговор: сообщения и запуски в нём запрещены",
  },
  decision_conflict: {
    action: "none",
    message: "Решение уже принято с другого устройства",
  },
  request_not_open: {
    action: "none",
    message: "Запрос уже закрыт",
  },
  decision_invalid: {
    action: "none",
    message: "Ответ не подходит к вопросу",
  },
  cloud_hours_out_of_range: {
    action: "none",
    message: "Часов окна вне диапазона 1..=4",
  },
  resource_limit: {
    action: "none",
    message: "Превышен допустимый размер данных",
  },
  not_implemented: {
    action: "none",
    message: "Функция пока не реализована",
  },
  too_many_requests: {
    action: "retry_same_key",
    message: "Слишком много запросов, повторите позже",
  },
  db_unavailable: {
    action: "retry_same_key",
    message: "База данных временно недоступна",
  },
  internal: {
    action: "retry_same_key",
    message: "Внутренняя ошибка хаба",
  },
  queue_full: {
    action: "check_acceptance",
    message: "Очередь разговора заполнена",
  },
  conversation_closed: {
    action: "none",
    message: "Разговор закрыт",
  },
  execution_already_live: {
    action: "check_acceptance",
    message: "Исполнение уже запущено",
  },
  invalid_state: {
    action: "none",
    message: "Действие недопустимо в текущем состоянии",
  },
  not_pending: {
    action: "none",
    message: "Отложенное сообщение уже обработано",
  },
  schedule_time_out_of_range: {
    action: "none",
    message: "Время отправки вне допустимого диапазона",
  },
  too_many_scheduled: {
    action: "none",
    message: "Слишком много отложенных сообщений",
  },
  schedule_invalid: {
    action: "none",
    message: "Некорректное расписание",
  },
  schedule_revision_conflict: {
    action: "none",
    message: "Расписание изменено с другого устройства",
  },
  machine_not_found: {
    action: "none",
    message: "Машина не найдена",
  },
  machine_unavailable: {
    action: "restore_connection",
    message: "Машина недоступна",
  },
  machine_is_runner: {
    action: "none",
    message: "Машина — раннер: сессии на ней не запускаются",
  },
  machine_not_pending: {
    action: "none",
    message: "Машина уже подключена: код привязки больше не нужен",
  },
  ca_unavailable: {
    action: "none",
    message: "В настройках хаба не задан корневой сертификат tls_ca",
  },
  enroll_endpoint_missing: {
    action: "none",
    message: "В настройках хаба не задан адрес для новых машин [enroll] grpc_endpoint",
  },
  machine_offline: {
    action: "restore_connection",
    message: "Машина не на связи, попробуйте позже",
  },
  session_not_running: {
    action: "none",
    message: "Сессия не работает: сначала продолжите её",
  },
  not_open: {
    action: "none",
    message: "Запрос секрета уже закрыт",
  },
  not_delivered: {
    action: "none",
    message: "Значение ещё не доставлено",
  },
  limit: {
    action: "none",
    message: "Слишком много запросов секрета, ответьте на открытые",
  },
  capability_missing: {
    action: "none",
    message: "Требуется обновление воркера",
  },
  limits_mismatch: {
    action: "none",
    message: "Лимиты вложений машины не совпадают",
  },
  harness_unknown: {
    action: "none",
    message: "Этот агент не установлен на машине",
  },
  harness_auth_required: {
    action: "none",
    message: "Вход OpenCode на машине потерян",
  },
  model_unknown: {
    action: "none",
    message: "Модель отсутствует в каталоге харнесса",
  },
  model_not_in_catalog: {
    action: "none",
    message:
      "Модели нет в каталоге машины. Включите провайдера в «Модели OpenCode»",
  },
  effort_not_allowed: {
    action: "none",
    message: "Усилие недоступно для модели",
  },
  permission_mode_unknown: {
    action: "none",
    message: "Режим разрешений отсутствует в каталоге",
  },
  codex_sandbox_unavailable: {
    action: "none",
    message:
      "Песочница Codex недоступна на этой машине: режим «только чтение» и боковой чат выключены",
  },
  settings_midsession_unsupported: {
    action: "none",
    message: "Смена настроек во время исполнения не поддерживается",
  },
  profile_unknown: {
    action: "none",
    message: "Инструкции не найдены",
  },
  workdir_not_allowed: {
    action: "none",
    message: "Рабочий каталог вне разрешённых корней",
  },
  resume_harness_unsupported: {
    action: "none",
    message: "Продолжение истории доступно только для Claude Code",
  },
  group_not_found: {
    action: "none",
    message: "Группа не найдена",
  },
  group_name_taken: {
    action: "none",
    message: "Группа с таким именем уже существует",
  },
  conversation_deleted: {
    action: "none",
    message: "Сессия удалена",
  },
  conversation_live: {
    action: "stop_process",
    message: "Сначала остановите сессию",
  },
  archive_active: {
    action: "stop_process",
    message: "В сессии есть активная работа",
  },
  attachment_not_ready: {
    action: "check_acceptance",
    message: "Вложение ещё не готово",
  },
  attachment_not_uploadable: {
    action: "none",
    message: "Загрузка вложения уже завершена или прекращена",
  },
  attachment_unsupported: {
    action: "none",
    message: "Харнесс не принимает такое вложение",
  },
  attachment_unavailable: {
    action: "none",
    message: "Вложение больше недоступно",
  },
  offset_mismatch: {
    action: "none",
    message: "Загрузка сбилась, файл передаётся заново",
  },
  upload_in_progress: {
    action: "none",
    message: "Вложение уже загружается",
  },
  checksum_mismatch: {
    action: "none",
    message: "Содержимое не совпало с контрольной суммой",
  },
  attachment_conflict: {
    action: "none",
    message: "Вложение уже завершено с другой контрольной суммой",
  },
  preset_not_found: {
    action: "reload",
    message: "Инструкции не найдены",
  },
  preset_builtin: {
    action: "none",
    message: "Встроенные инструкции нельзя изменить или удалить",
  },
  preset_revision_conflict: {
    action: "reload",
    message: "Инструкции уже изменены",
  },
  preset_title_taken: {
    action: "none",
    message: "Инструкции с таким названием уже есть",
  },
  preset_limit_reached: {
    action: "none",
    message: "Слишком много инструкций",
  },
  preset_invalid: {
    action: "none",
    message: "Некорректные инструкции",
  },
  message_snippet_not_found: {
    action: "none",
    message: "Заготовка не найдена",
  },
  message_snippet_revision_conflict: {
    action: "reload",
    message: "Заготовка уже изменена",
  },
  message_snippet_title_taken: {
    action: "none",
    message: "Заготовка с таким названием уже есть",
  },
  message_snippet_limit_reached: {
    action: "none",
    message: "Слишком много заготовок",
  },
  message_snippet_invalid: {
    action: "none",
    message: "Некорректная заготовка",
  },
  spawn_whitelist_invalid: {
    action: "none",
    message: "Некорректный белый список",
  },
  limit_settings_invalid: {
    action: "none",
    message: "Некорректные пороги лимитов",
  },
  limit_sources_invalid: {
    action: "none",
    message: "Некорректная привязка источников лимитов",
  },
  limit_sources_conflict: {
    action: "reload",
    message: "Источники лимитов изменились, обновите данные",
  },
  go_accounts_invalid: {
    action: "none",
    message: "Проверьте настройки подписки OpenCode Go",
  },
  go_accounts_conflict: {
    action: "reload",
    message: "Не удалось применить изменения. Обновите данные подписки OpenCode Go",
  },
  provider_billing_invalid: {
    action: "none",
    message: "Некорректный день оплаты",
  },
  routing_policy_invalid: {
    action: "none",
    message: "Некорректная политика маршрутизации",
  },
  routing_policy_conflict: {
    action: "reload",
    message: "Политика уже изменена",
  },
  task_type_unknown: {
    action: "none",
    message: "Неизвестный тип задачи маршрутизации",
  },
  no_executor_available: {
    action: "none",
    message: "Нет доступного исполнителя",
  },
  machine_busy: {
    action: "none",
    message: "Машине не хватает ресурсов для новой сессии",
  },
  not_delegated: {
    action: "none",
    message: "Сессия не запущена агентом",
  },
  worktree_removed: {
    action: "none",
    message: "Рабочая копия уже убрана",
  },
  worktree_not_removed: {
    action: "none",
    message: "Сначала примите результат: рабочая копия ещё на машине",
  },
  too_many_terms: {
    action: "none",
    message: "Слишком много терминов словаря",
  },
  term_empty: {
    action: "none",
    message: "Шаблон и замена не могут быть пустыми",
  },
  term_too_long: {
    action: "none",
    message: "Шаблон или замена длиннее 100 символов",
  },
  duplicate_term: {
    action: "none",
    message: "Шаблоны совпадают после нормализации",
  },
  version_conflict: {
    action: "reload",
    message: "Запись уже изменена, обновите её",
  },
  looks_like_secret: {
    action: "none",
    message: "Текст похож на секрет",
  },
  subject_exists: {
    action: "none",
    message: "Запись с такой темой уже есть",
  },
  domain_full: {
    action: "none",
    message: "В домене слишком много записей памяти",
  },
  bad_level: {
    action: "none",
    message: "Уровень проекта требует проект",
  },
  changed_on_disk: { action: 'none', message: 'Файл изменился на машине' },
  too_large: { action: 'none', message: 'Файл больше 256 КиБ' },
  invalid_encoding: { action: 'none', message: 'Файл не в кодировке UTF-8' },
  symlink: { action: 'none', message: 'Файл — ссылка' },
  not_regular: { action: 'none', message: 'Не обычный файл' },
  outside_root: { action: 'none', message: 'Файл вне разрешённого каталога' },
  parent_missing: { action: 'none', message: 'Каталог файла не существует' },
  create_not_allowed: { action: 'none', message: 'Здесь нельзя создать файл' },
  not_latest: {
    action: "reload",
    message: "Просили не последний выпуск или выпуск не новее установленного",
  },
  not_enabled: {
    action: "none",
    message: "Обновлялка не включена в установке",
  },
  unavailable: {
    action: "restore_connection",
    message: "Обновлялка недоступна",
  },
  running: {
    action: "none",
    message: "Обновление уже идёт",
  },
  half_updated: {
    action: "none",
    message: "Файлы установки не совпадают с версией хаба",
  },
  downgrade_refused: {
    action: "none",
    message: "Обновление только вперёд: выпуск не новее установленного",
  },
  unknown_release: {
    action: "reload",
    message: "Выпуск не найден среди файлов релиза",
  },
  no_restore: {
    action: "none",
    message: "Этот выпуск уже пробовали: откат запрещён",
  },
  environment_mismatch: {
    action: "none",
    message: "Окружение установки не совпадает с запущенными контейнерами",
  },
  low_disk: {
    action: "none",
    message: "Не хватает места для обновления",
  },
  verify_failed: {
    action: "none",
    message: "Файлы выпуска не прошли проверку",
  },
  file_dropped: {
    action: "none",
    message: "В новом выпуске нет файла, который использует установка",
  },
  prepare_timeout: {
    action: "none",
    message: "Подготовка обновления не уложилась в срок",
  },
  updater_rejected: {
    action: "none",
    message: "Обновлялка не приняла заявку: версии протокола не совпадают",
  },
  benchmarks_refresh_too_soon: {
    action: "none",
    message: "Не чаще раза в 10 минут",
  },
  benchmarks_budget_low: {
    action: "none",
    message: "Лимит запросов Artificial Analysis почти исчерпан",
  },
  benchmarks_disabled: {
    action: "none",
    message: "Ключ Artificial Analysis не задан",
  },
};

export interface DescribedError {
  action: ErrorAction;
  actionLabel: string | null;
  message: string;
  correlationId?: string;
}

export type ErrorReason = components["schemas"]["ErrorReason"];

/** Причина отказа из `details.reason`: каждую хаб публикует в схеме, тип ловит пропуск. */
export const REASON_TEXT: Record<ErrorReason, string> = {
  closed_without_decision: "Запрос закрыт без ответа",
  generation_advanced: "Исполнение перезапущено, запрос устарел",
  invalid_idempotency_key: "Повтор не совпал с исходной отправкой, отправьте заново",
  input_not_queued: "Сообщение уже ушло из очереди",
  native_input_immutable: "Это сообщение Go уже нельзя изменить",
  no_running_turn: "Ход уже кончился: сообщение уйдёт следующим",
  hung_episode_resolved: "Карточка устарела: ход уже продолжился или закончился",
  request_open: "Дождитесь ответа на запрос",
  compacting: "Дождитесь конца сжатия",
  unsupported_harness: "Харнесс этой сессии так не умеет",
  named_conversation: "Это действие недоступно в чате с закреплённой подпиской OpenCode Go",
  go_binding_conflict: "Привязка чата не совпадает с выбранным профилем OpenCode Go",
  go_declaration_changed: "Профиль OpenCode Go изменился. Обновите список подписок",
  go_pair_conflict: "Не удалось однозначно определить источник лимитов подписки OpenCode Go",
  go_policy_refused: "Настройки подписки OpenCode Go не разрешают это действие",
  go_quota_blocked: "Запуск приостановлен. Проверьте лимиты подписки OpenCode Go",
  go_rotation_blocked: "Сейчас нельзя сменить ключ профиля OpenCode Go",
  go_pricing_unavailable: "Не удалось подтвердить тариф модели OpenCode Go",
  go_model_not_declared: "Эта модель недоступна в закреплённом профиле OpenCode Go",
  go_intent_mismatch: "Для другой подписки OpenCode Go создайте новый чат",
  go_branch_unsupported: "В чате с закреплённой подпиской OpenCode Go нельзя создать ветку",
  go_side_unsupported: "В чате с закреплённой подпиской OpenCode Go нельзя открыть боковой чат",
  capability_missing: "Требуется обновление воркера",
  revision_conflict: "Сообщение уже изменено в другом месте",
  steer_in_flight: "Сообщение вливается в ход, дождитесь конца хода",
  empty_content: "Сообщение не должно быть пустым",
  content_too_long: "Сообщение длиннее 256 КиБ",
  objective_required: "Нужна формулировка цели",
  objective_invalid: "Формулировка цели слишком длинная",
  objective_unexpected: "Для этого действия формулировка цели не нужна",
  budget_invalid: "Бюджет цели должен быть положительным",
  attachment_unavailable: "Вложение недоступно",
  attachment_not_ready: "Вложение ещё загружается",
  attachment_not_found: "Вложение недоступно",
  run_in_progress: "Идёт ход: сжать можно между ходами",
  no_live_execution: "Сессия не запущена",
  conversation_closed: "Разговор закрыт",
  nul_character: "В сообщении недопустимый нулевой символ",
  spawn_refused: "Запуск сейчас отклонён",
  side_of_side: "У бокового чата нет своего бокового чата",
  side_not_started: "Сессия ещё не начиналась: продолжать нечего",
  side_parent_busy: "Основная сессия пока занята или перезапускается: подождите",
  branch_side_chat: "Из бокового чата ветку не создать",
  branch_not_owner_input: "Ветка начинается только с вашего сообщения",
  branch_input_not_delivered: "Сообщение ещё не доставлено агенту",
  branch_input_rewound: "Сообщение откачено: ветку с него не начать",
  rewind_retiring: "Идёт откат: подождите, пока сессия перезапустится",
  rewind_unseeded: "Откат ещё не вступил в силу: сначала отправьте сообщение",
  command_in_flight: "Предыдущее действие ещё не подтверждено: подождите, а после команды цели остановите сессию",
  side_chat: "В боковом чате отката нет",
  not_owner_input: "Откатить можно только к вашему сообщению",
  not_delivered: "Сообщение ещё не принято агентом",
  input_rewound: "Это сообщение уже откачено",
  steer_into_foreign_turn: "Сообщение отправлено в ход, который начали не вы",
  turn_running: "Идёт ход: откатить можно между ходами",
  queue_not_empty: "В очереди ждут сообщения: отмените их или дождитесь отправки",
  unconfirmed_delivery: "Сначала разберитесь с неподтверждённым сообщением",
  compaction_open: "Дождитесь конца сжатия",
  rewind_unresolved: "Прошлый откат ещё не вступил в силу",
  secret_request_open: "Сначала ответьте на запрос секрета",
  background_work: "Идут фоновые работы: дождитесь их конца",
  not_startable: "Сессию сейчас нельзя запустить",
  rewind_stale: "Лента изменилась: откройте откат заново",
  rewind_dispatched: "История уже ушла агенту: вернуть нельзя",
  logout: "Выполнен выход",
  owner: "Сеанс завершён с другого устройства",
  others: "Сеанс завершён с другого устройства",
  password_changed: "Пароль сменён",
  idle: "Сеанс завершён из-за бездействия",
  server: "Сеансы завершены на хабе",
  limit: "Слишком много сеансов: этот самый давний",
  cascade: "Завершён сеанс, который подтвердил этот вход",
};

/** Причина отказа, если хаб её прислал и она известна вкладке. */
export function errorReason(err: unknown): ErrorReason | undefined {
  if (!(err instanceof ApiError)) return undefined;
  const reason = err.details?.reason;
  return typeof reason === "string" && reason in REASON_TEXT
    ? (reason as ErrorReason)
    : undefined;
}

/** Текст отказа запуска: модель из подробностей, если хаб её прислал. */
export function modelNotInCatalogText(model?: string): string {
  const named = model
    ? `Модели нет в каталоге машины: ${model}`
    : "Модели нет в каталоге машины";
  return `${named}. Включите провайдера в «Модели OpenCode»`;
}

const NETWORK_TEXT = "Нет связи с хабом";
const UNAVAILABLE_TEXT = "Хаб недоступен, повторяю";

/** Время суток «14:20» из отметки хаба; без отметки — null. */
function clock(value?: string | null): string | null {
  if (!value) return null;
  const at = new Date(value);
  if (Number.isNaN(at.getTime())) return null;
  return `${String(at.getHours()).padStart(2, "0")}:${String(at.getMinutes()).padStart(2, "0")}`;
}

/** Отказ ручного обновления Artificial Analysis: срок из подробностей, если он есть. */
export function benchmarkErrorText(err: unknown): string | undefined {
  if (!(err instanceof ApiError)) return undefined;
  if (err.code === "benchmarks_refresh_too_soon") {
    const at = clock(err.details?.retry_at);
    return at ? `Не чаще раза в 10 минут, можно в ${at}` : "Не чаще раза в 10 минут";
  }
  if (err.code === "benchmarks_budget_low") {
    const at = clock(err.details?.nearest_reset);
    return at
      ? `Лимит запросов Artificial Analysis почти исчерпан, сброс в ${at}`
      : "Лимит запросов Artificial Analysis почти исчерпан";
  }
  if (err.code === "benchmarks_disabled") return "Ключ Artificial Analysis не задан";
  return undefined;
}

/** Текст для экрана: причина, затем код по таблице, затем сообщение хаба; латиницу владельцу не показываем. */
export function errorText(err: unknown, fallback: string): string {
  if (err instanceof ApiError) {
    const benchmark = benchmarkErrorText(err);
    if (benchmark) return benchmark;
    const reason = errorReason(err);
    if (reason) return REASON_TEXT[reason];
    if (err.code === "model_not_in_catalog") {
      return modelNotInCatalogText(err.details?.model ?? undefined);
    }
    const known = (ERROR_TABLE as Partial<Record<string, ErrorDescriptor>>)[
      err.code
    ];
    if (known) return known.message;
    if (/[А-Яа-яЁё]/.test(err.message)) return err.message;
    return `Непредвиденная ошибка хаба, код запроса ${err.correlationId}`;
  }
  if (err instanceof NetworkError)
    return err.message === HUB_UNAVAILABLE ? UNAVAILABLE_TEXT : NETWORK_TEXT;
  if (err instanceof Error && /[А-Яа-яЁё]/.test(err.message)) return err.message;
  return fallback;
}

export function describeError(err: ApiError | unknown): DescribedError {
  if (err instanceof AuthRequired) {
    return {
      action: "sign_in_again",
      actionLabel: ACTION_LABEL.sign_in_again,
      message: "Требуется вход",
    };
  }

  if (err instanceof NetworkError) {
    return {
      action: "restore_connection",
      actionLabel: ACTION_LABEL.restore_connection,
      message:
        err.message === HUB_UNAVAILABLE ? UNAVAILABLE_TEXT : NETWORK_TEXT,
    };
  }

  if (err instanceof ApiError) {
    const reason = errorReason(err);
    const descriptor = (
      ERROR_TABLE as Partial<Record<string, ErrorDescriptor>>
    )[err.code];
    if (reason) {
      return {
        action: descriptor?.action ?? "none",
        actionLabel: ACTION_LABEL[descriptor?.action ?? "none"],
        message: REASON_TEXT[reason],
        correlationId: err.correlationId,
      };
    }
    const fromRetry: ErrorAction | undefined =
      err.retry === "safe_same_key"
        ? "retry_same_key"
        : err.retry === "explicit_new_operation"
          ? "new_operation"
          : undefined;
    const action = fromRetry ?? descriptor?.action ?? "none";
    if (descriptor || fromRetry) {
      return {
        action,
        actionLabel: ACTION_LABEL[action],
        message: descriptor?.message ?? err.message,
        correlationId: err.correlationId,
      };
    }

    return {
      action: "none",
      actionLabel: null,
      message: `Непредвиденная ошибка хаба, код запроса ${err.correlationId}`,
      correlationId: err.correlationId,
    };
  }

  return {
    action: "none",
    actionLabel: null,
    message: "Непредвиденная ошибка клиентского приложения",
  };
}
