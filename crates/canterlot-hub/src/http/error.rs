use std::future::Future;

use axum::{Json, http::StatusCode, response::IntoResponse, response::Response};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    dberr,
    delivery::{SubmitError, control::ControlError},
    executions::ExecutionError,
    idempotency::IdempotencyConflict,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Browser,
    Auth,
    HubDb,
    Delivery,
    WorkerDisk,
    CliStart,
    AdapterProtocol,
    AgentService,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    SafeSameKey,
    ExplicitNewOperation,
    AfterCondition,
    Never,
}

/// Единый реестр кодов: перечисление, строка `docs/design/api.md` §Errors и схема OpenAPI
/// описывают одно и то же, расхождение ловит тест `error_code_table_in_api_md_...`.
macro_rules! error_codes {
    ($($variant:ident => $wire:literal, $status:literal, $scope:ident, $retry:ident, $message:literal;)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, ToSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum ErrorCode {
            $($variant),+
        }

        impl ErrorCode {
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire),+
                }
            }

            pub fn status(self) -> StatusCode {
                match self {
                    $(Self::$variant => StatusCode::from_u16($status).expect("valid status")),+
                }
            }

            pub fn scope(self) -> ErrorScope {
                match self {
                    $(Self::$variant => ErrorScope::$scope),+
                }
            }

            pub fn retry(self) -> Retry {
                match self {
                    $(Self::$variant => Retry::$retry),+
                }
            }

            pub fn message(self) -> &'static str {
                match self {
                    $(Self::$variant => $message),+
                }
            }
        }
    };
}

error_codes! {
    Unauthenticated => "unauthenticated", 401, Auth, AfterCondition, "Требуется вход";
    InvalidCredentials => "invalid_credentials", 401, Auth, Never, "Неверный логин или пароль";
    TooManyAttempts => "too_many_attempts", 429, Auth, SafeSameKey, "Слишком много попыток входа, повторите позже";
    SessionRevoked => "session_revoked", 401, Auth, Never, "Сеанс завершён";
    SessionExpired => "session_expired", 401, Auth, AfterCondition, "Сеанс завершён из-за бездействия";
    ReauthRequired => "reauth_required", 403, Auth, AfterCondition, "Подтвердите вход паролем или ключом доступа";
    WrongPassword => "wrong_password", 403, Auth, Never, "Неверный пароль";
    QrExpired => "qr_expired", 410, Auth, Never, "Код входа устарел или уже использован";
    QrApprovalsExhausted => "qr_approvals_exhausted", 409, Auth, Never, "Этот сеанс уже подтвердил 5 входов по QR";
    PasskeyRejected => "passkey_rejected", 403, Auth, Never, "Ключ доступа не подошёл";
    NoPasskeys => "no_passkeys", 409, Auth, Never, "Ключи доступа не добавлены";
    PasskeysUnavailable => "passkeys_unavailable", 409, Auth, Never, "Ключи доступа недоступны для адреса хаба";
    OriginRejected => "origin_rejected", 403, Auth, Never, "Запрос отклонён: недопустимый источник";
    InvalidRequest => "invalid_request", 400, Browser, Never, "Некорректный запрос";
    InvalidOffset => "invalid_offset", 400, Browser, Never, "Недопустимое смещение";
    NotFound => "not_found", 404, Browser, Never, "Не найдено";
    MethodNotAllowed => "method_not_allowed", 405, Browser, Never, "Метод не поддерживается";
    IdempotencyConflict => "idempotency_conflict", 409, Browser, Never, "Ключ идемпотентности уже использован с другим запросом";
    DraftRevisionConflict => "draft_revision_conflict", 409, Browser, AfterCondition, "Черновик уже изменён с другого устройства";
    StaleRevision => "stale_revision", 409, Browser, AfterCondition, "Настройки облака изменились, обновите их";
    DecisionConflict => "decision_conflict", 409, Browser, Never, "Решение уже принято с другого устройства";
    RequestNotOpen => "request_not_open", 409, Browser, Never, "Запрос уже закрыт";
    DecisionInvalid => "decision_invalid", 422, Browser, Never, "Ответ не подходит к вопросу";
    CloudHoursOutOfRange => "cloud_hours_out_of_range", 422, Browser, Never, "Часов окна вне диапазона 1..=4";
    ResourceLimit => "resource_limit", 413, Browser, Never, "Превышен допустимый размер данных";
    NotImplemented => "not_implemented", 501, HubDb, Never, "Функция пока не реализована";
    TooManyRequests => "too_many_requests", 429, HubDb, SafeSameKey, "Слишком много запросов, повторите позже";
    DbUnavailable => "db_unavailable", 503, HubDb, SafeSameKey, "База данных временно недоступна";
    Internal => "internal", 500, HubDb, SafeSameKey, "Внутренняя ошибка хаба";
    QueueFull => "queue_full", 409, Delivery, AfterCondition, "Очередь разговора заполнена";
    ConversationClosed => "conversation_closed", 409, Delivery, Never, "Разговор закрыт";
    ExecutionAlreadyLive => "execution_already_live", 409, Delivery, AfterCondition, "Исполнение уже запущено";
    InvalidState => "invalid_state", 409, Delivery, Never, "Действие недопустимо в текущем состоянии";
    NotPending => "not_pending", 409, Browser, Never, "Отложенное сообщение уже обработано";
    ScheduleTimeOutOfRange => "schedule_time_out_of_range", 422, Browser, Never, "Время отправки вне допустимого диапазона";
    TooManyScheduled => "too_many_scheduled", 409, Browser, Never, "Слишком много отложенных сообщений";
    ScheduleInvalid => "schedule_invalid", 422, Browser, Never, "Некорректное расписание";
    ScheduleRevisionConflict => "schedule_revision_conflict", 409, Browser, AfterCondition, "Расписание изменено с другого устройства";
    MachineNotFound => "machine_not_found", 404, Browser, Never, "Машина не найдена";
    MachineUnavailable => "machine_unavailable", 409, Delivery, AfterCondition, "Машина недоступна";
    MachineIsRunner => "machine_is_runner", 409, Browser, Never, "Машина — раннер: сессии на ней не запускаются";
    MachineNotPending => "machine_not_pending", 409, Browser, Never, "Машина уже подключена: код привязки больше не нужен";
    CaUnavailable => "ca_unavailable", 409, Browser, Never, "В настройках хаба не задан корневой сертификат tls_ca";
    EnrollEndpointMissing => "enroll_endpoint_missing", 409, Browser, Never, "В настройках хаба не задан адрес для новых машин [enroll] grpc_endpoint";
    SystemConversation => "system_conversation", 409, Browser, Never, "Служебный разговор: сообщения и запуски в нём запрещены";
    MachineOffline => "machine_offline", 409, Delivery, AfterCondition, "Машина не на связи";
    ChangedOnDisk => "changed_on_disk", 409, Browser, AfterCondition, "Файл изменился на машине";
    TooLarge => "too_large", 413, Browser, Never, "Файл больше 256 КиБ";
    InvalidEncoding => "invalid_encoding", 422, Browser, Never, "Файл не в кодировке UTF-8";
    Symlink => "symlink", 409, Browser, Never, "Файл — ссылка";
    NotRegular => "not_regular", 409, Browser, Never, "Не обычный файл";
    OutsideRoot => "outside_root", 409, Browser, Never, "Файл вне разрешённого каталога";
    ParentMissing => "parent_missing", 409, Browser, Never, "Каталог файла не существует";
    CreateNotAllowed => "create_not_allowed", 409, Browser, Never, "Создавать файл можно только в рабочем каталоге или корне репозитория";
    SessionNotRunning => "session_not_running", 409, Browser, AfterCondition, "Сессия не работает: сначала продолжите её";
    NotOpen => "not_open", 409, Browser, Never, "Запрос секрета уже закрыт";
    NotDelivered => "not_delivered", 409, Browser, Never, "Значение ещё не доставлено";
    Limit => "limit", 409, Browser, AfterCondition, "Слишком много запросов секрета, ответьте на открытые";
    CapabilityMissing => "capability_missing", 409, Delivery, AfterCondition, "Требуется обновление воркера";
    LimitsMismatch => "limits_mismatch", 409, Browser, Never, "Лимиты вложений машины не совпадают";
    HarnessUnknown => "harness_unknown", 422, Browser, Never, "Харнесс отсутствует в каталоге машины";
    HarnessAuthRequired => "harness_auth_required", 409, Delivery, Never, "Вход OpenCode на машине потерян";
    ModelUnknown => "model_unknown", 422, Browser, Never, "Модель отсутствует в каталоге харнесса";
    ModelNotInCatalog => "model_not_in_catalog", 409, Browser, Never, "Модели нет в каталоге машины";
    EffortNotAllowed => "effort_not_allowed", 422, Browser, Never, "Усилие недоступно для модели";
    PermissionModeUnknown => "permission_mode_unknown", 422, Browser, Never, "Режим разрешений отсутствует в каталоге";
    CodexSandboxUnavailable => "codex_sandbox_unavailable", 409, Browser, Never, "Песочница Codex недоступна на этой машине: режим «только чтение» и боковой чат выключены";
    SettingsMidsessionUnsupported => "settings_midsession_unsupported", 422, Browser, Never, "Смена настроек во время исполнения не поддерживается";
    ProfileUnknown => "profile_unknown", 422, Browser, Never, "Пресет инструкций не найден";
    WorkdirNotAllowed => "workdir_not_allowed", 422, Browser, Never, "Рабочий каталог вне разрешённых корней";
    ResumeHarnessUnsupported => "resume_harness_unsupported", 422, Browser, Never, "Продолжение истории доступно только для Claude Code";
    GroupNotFound => "group_not_found", 404, Browser, Never, "Группа не найдена";
    GroupNameTaken => "group_name_taken", 409, Browser, Never, "Группа с таким именем уже существует";
    ArchiveActive => "archive_active", 409, Browser, Never, "В сессии есть активная работа";
    ConversationDeleted => "conversation_deleted", 404, Browser, Never, "Сессия удалена";
    ConversationLive => "conversation_live", 409, Browser, AfterCondition, "Сначала остановите сессию";
    AttachmentNotReady => "attachment_not_ready", 409, Browser, AfterCondition, "Вложение ещё не готово";
    AttachmentNotUploadable => "attachment_not_uploadable", 409, Browser, Never, "Загрузка вложения уже завершена или прекращена";
    AttachmentUnsupported => "attachment_unsupported", 422, Browser, Never, "Харнесс не принимает такое вложение";
    AttachmentUnavailable => "attachment_unavailable", 409, Browser, Never, "Вложение больше недоступно";
    OffsetMismatch => "offset_mismatch", 409, Browser, AfterCondition, "Смещение загрузки не совпадает с принятым";
    UploadInProgress => "upload_in_progress", 409, Browser, AfterCondition, "Вложение уже загружается";
    ChecksumMismatch => "checksum_mismatch", 422, Browser, Never, "Содержимое не совпало с контрольной суммой";
    AttachmentConflict => "attachment_conflict", 409, Browser, Never, "Вложение уже завершено с другой контрольной суммой";
    PresetNotFound => "preset_not_found", 404, Browser, Never, "Пресет не найден";
    PresetBuiltin => "preset_builtin", 409, Browser, Never, "Встроенный пресет нельзя изменить или удалить";
    PresetRevisionConflict => "preset_revision_conflict", 409, Browser, AfterCondition, "Пресет уже изменён";
    PresetTitleTaken => "preset_title_taken", 409, Browser, Never, "Пресет с таким названием уже есть";
    PresetLimitReached => "preset_limit_reached", 409, Browser, AfterCondition, "Слишком много пресетов";
    PresetInvalid => "preset_invalid", 422, Browser, Never, "Некорректный пресет";
    MessageSnippetNotFound => "message_snippet_not_found", 404, Browser, Never, "Заготовка не найдена";
    MessageSnippetRevisionConflict => "message_snippet_revision_conflict", 409, Browser, AfterCondition, "Заготовка уже изменена";
    MessageSnippetTitleTaken => "message_snippet_title_taken", 409, Browser, Never, "Заготовка с таким названием уже есть";
    MessageSnippetLimitReached => "message_snippet_limit_reached", 409, Browser, AfterCondition, "Слишком много заготовок";
    MessageSnippetInvalid => "message_snippet_invalid", 422, Browser, Never, "Некорректная заготовка";
    SpawnWhitelistInvalid => "spawn_whitelist_invalid", 422, Browser, Never, "Некорректный белый список";
    LimitSettingsInvalid => "limit_settings_invalid", 422, Browser, Never, "Некорректные пороги лимитов";
    LimitSourcesInvalid => "limit_sources_invalid", 422, Browser, Never, "Некорректная привязка источников лимитов";
    LimitSourcesConflict => "limit_sources_conflict", 409, Browser, AfterCondition, "Источники лимитов изменились, обновите данные";
    GoAccountsInvalid => "go_accounts_invalid", 422, Browser, Never, "Некорректный запрос источников OpenCode Go";
    GoAccountsConflict => "go_accounts_conflict", 409, Browser, AfterCondition, "Состояние источников OpenCode Go изменилось, обновите данные";
    ProviderBillingInvalid => "provider_billing_invalid", 422, Browser, Never, "Некорректный день оплаты";
    RoutingPolicyInvalid => "routing_policy_invalid", 422, Browser, Never, "Некорректная политика маршрутизации";
    RoutingPolicyConflict => "routing_policy_conflict", 409, Browser, AfterCondition, "Политика уже изменена";
    TaskTypeUnknown => "task_type_unknown", 404, Browser, Never, "Неизвестный тип задачи маршрутизации";
    NoExecutorAvailable => "no_executor_available", 422, Browser, AfterCondition, "Нет доступного исполнителя";
    MachineBusy => "machine_busy", 409, Browser, AfterCondition, "Машине не хватает ресурсов для новой сессии";
    NotDelegated => "not_delegated", 409, Browser, Never, "Сессия не запущена агентом";
    WorktreeRemoved => "worktree_removed", 409, Delivery, Never, "Рабочая копия уже убрана";
    WorktreeNotRemoved => "worktree_not_removed", 409, Browser, AfterCondition, "Сначала примите результат: рабочая копия ещё на машине";
    TooManyTerms => "too_many_terms", 422, Browser, Never, "Слишком много терминов словаря";
    TermEmpty => "term_empty", 422, Browser, Never, "Шаблон и замена не могут быть пустыми";
    TermTooLong => "term_too_long", 422, Browser, Never, "Шаблон или замена длиннее 100 символов";
    DuplicateTerm => "duplicate_term", 422, Browser, Never, "Шаблоны совпадают после нормализации";
    VersionConflict => "version_conflict", 409, Browser, AfterCondition, "Запись уже изменена, обновите её";
    LooksLikeSecret => "looks_like_secret", 422, Browser, Never, "Текст похож на секрет";
    SubjectExists => "subject_exists", 409, Browser, Never, "Запись с такой темой уже есть";
    DomainFull => "domain_full", 409, Browser, AfterCondition, "В домене слишком много записей памяти";
    BadLevel => "bad_level", 422, Browser, Never, "Уровень проекта требует проект";
    NotLatest => "not_latest", 409, Browser, Never, "Просили не последний выпуск или выпуск не новее установленного";
    NotEnabled => "not_enabled", 409, Browser, Never, "Обновлялка не включена в установке";
    Unavailable => "unavailable", 409, Browser, AfterCondition, "Обновлялка недоступна";
    Running => "running", 409, Browser, AfterCondition, "Обновление уже идёт";
    HalfUpdated => "half_updated", 409, Browser, Never, "Файлы установки не совпадают с версией хаба";
    DowngradeRefused => "downgrade_refused", 409, Browser, Never, "Обновление только вперёд: выпуск не новее установленного";
    UnknownRelease => "unknown_release", 409, Browser, Never, "Выпуск не найден среди файлов релиза";
    NoRestore => "no_restore", 409, Browser, Never, "Этот выпуск уже пробовали: откат запрещён";
    EnvironmentMismatch => "environment_mismatch", 409, Browser, Never, "Окружение установки не совпадает с запущенными контейнерами";
    LowDisk => "low_disk", 409, Browser, AfterCondition, "Не хватает места для обновления";
    VerifyFailed => "verify_failed", 409, Browser, Never, "Файлы выпуска не прошли проверку";
    FileDropped => "file_dropped", 409, Browser, Never, "В новом выпуске нет файла, который использует установка";
    PrepareTimeout => "prepare_timeout", 409, Browser, AfterCondition, "Подготовка обновления не уложилась в срок";
    UpdaterRejected => "updater_rejected", 409, Browser, Never, "Обновлялка не приняла заявку: версии протокола не совпадают";
    BenchmarksRefreshTooSoon => "benchmarks_refresh_too_soon", 409, Browser, AfterCondition, "Справочные данные обновлялись только что";
    BenchmarksBudgetLow => "benchmarks_budget_low", 409, Browser, AfterCondition, "Лимит запросов Artificial Analysis почти исчерпан";
    BenchmarksDisabled => "benchmarks_disabled", 409, Browser, Never, "Ключ Artificial Analysis не задан";
}

/// Причины отказа в `details.reason` и код, с которым каждая уходит владельцу:
/// конфликт состояния идёт 409, ошибка самого запроса 400.
macro_rules! error_reasons {
    ($($variant:ident => $wire:literal, $code:ident;)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, ToSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum ErrorReason {
            $($variant),+
        }

        impl ErrorReason {
            pub const ALL: &'static [ErrorReason] = &[$(ErrorReason::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire),+
                }
            }

            pub fn code(self) -> ErrorCode {
                match self {
                    $(Self::$variant => ErrorCode::$code),+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $($wire => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

error_reasons! {
    ClosedWithoutDecision => "closed_without_decision", RequestNotOpen;
    GenerationAdvanced => "generation_advanced", RequestNotOpen;
    InvalidIdempotencyKey => "invalid_idempotency_key", InvalidRequest;
    InputNotQueued => "input_not_queued", InvalidState;
    NativeInputImmutable => "native_input_immutable", InvalidState;
    NoRunningTurn => "no_running_turn", InvalidState;
    HungEpisodeResolved => "hung_episode_resolved", InvalidState;
    RequestOpen => "request_open", InvalidState;
    Compacting => "compacting", InvalidState;
    UnsupportedHarness => "unsupported_harness", InvalidState;
    NamedConversation => "named_conversation", InvalidState;
    CapabilityMissing => "capability_missing", CapabilityMissing;
    RevisionConflict => "revision_conflict", InvalidState;
    SteerInFlight => "steer_in_flight", InvalidState;
    EmptyContent => "empty_content", InvalidRequest;
    ContentTooLong => "content_too_long", InvalidRequest;
    ObjectiveRequired => "objective_required", InvalidRequest;
    ObjectiveInvalid => "objective_invalid", InvalidRequest;
    ObjectiveUnexpected => "objective_unexpected", InvalidRequest;
    BudgetInvalid => "budget_invalid", InvalidRequest;
    AttachmentUnavailable => "attachment_unavailable", AttachmentUnavailable;
    AttachmentNotReady => "attachment_not_ready", AttachmentNotReady;
    AttachmentNotFound => "attachment_not_found", AttachmentUnavailable;
    RunInProgress => "run_in_progress", InvalidState;
    NoLiveExecution => "no_live_execution", InvalidState;
    ConversationClosed => "conversation_closed", ConversationClosed;
    NulCharacter => "nul_character", InvalidRequest;
    SpawnRefused => "spawn_refused", InvalidState;
    SideOfSide => "side_of_side", InvalidState;
    SideNotStarted => "side_not_started", InvalidState;
    SideParentBusy => "side_parent_busy", InvalidState;
    BranchSideChat => "branch_side_chat", InvalidState;
    BranchNotOwnerInput => "branch_not_owner_input", InvalidState;
    BranchInputNotDelivered => "branch_input_not_delivered", InvalidState;
    BranchInputRewound => "branch_input_rewound", InvalidState;
    RewindRetiring => "rewind_retiring", InvalidState;
    RewindUnseeded => "rewind_unseeded", InvalidState;
    CommandInFlight => "command_in_flight", InvalidState;
    SideChat => "side_chat", InvalidState;
    NotOwnerInput => "not_owner_input", InvalidState;
    NotDelivered => "not_delivered", InvalidState;
    InputRewound => "input_rewound", InvalidState;
    SteerIntoForeignTurn => "steer_into_foreign_turn", InvalidState;
    TurnRunning => "turn_running", InvalidState;
    QueueNotEmpty => "queue_not_empty", InvalidState;
    UnconfirmedDelivery => "unconfirmed_delivery", InvalidState;
    CompactionOpen => "compaction_open", InvalidState;
    RewindUnresolved => "rewind_unresolved", InvalidState;
    SecretRequestOpen => "secret_request_open", InvalidState;
    BackgroundWork => "background_work", InvalidState;
    NotStartable => "not_startable", InvalidState;
    RewindStale => "rewind_stale", InvalidState;
    RewindDispatched => "rewind_dispatched", InvalidState;
    Logout => "logout", SessionRevoked;
    Owner => "owner", SessionRevoked;
    Others => "others", SessionRevoked;
    PasswordChanged => "password_changed", SessionRevoked;
    Idle => "idle", SessionExpired;
    Server => "server", SessionRevoked;
    Limit => "limit", SessionRevoked;
    Cascade => "cascade", SessionRevoked;
    GoBindingConflict => "go_binding_conflict", InvalidState;
    GoDeclarationChanged => "go_declaration_changed", InvalidState;
    GoPairConflict => "go_pair_conflict", InvalidState;
    GoPolicyRefused => "go_policy_refused", InvalidState;
    GoQuotaBlocked => "go_quota_blocked", InvalidState;
    GoRotationBlocked => "go_rotation_blocked", InvalidState;
    GoPricingUnavailable => "go_pricing_unavailable", InvalidState;
    GoModelNotDeclared => "go_model_not_declared", InvalidState;
    GoIntentMismatch => "go_intent_mismatch", InvalidState;
    GoBranchUnsupported => "go_branch_unsupported", InvalidState;
    GoSideUnsupported => "go_side_unsupported", InvalidState;
}

/// Отказ команды управления: код по причине, сама причина в `details.reason`.
pub fn refusal(reason: &'static str) -> ApiError {
    match ErrorReason::parse(reason) {
        Some(known) => ApiError::new(known.code()).with_details(ErrorDetails {
            reason: Some(known.as_str().into()),
            ..Default::default()
        }),
        None => {
            tracing::warn!(
                kind = "unlisted_error_reason",
                reason,
                "refusal reason is not in ErrorReason"
            );
            ApiError::new(ErrorCode::InvalidRequest)
        }
    }
}

pub(super) fn invalid_field(field: &'static str) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest).with_details(ErrorDetails {
        field: Some(field.into()),
        ..Default::default()
    })
}

impl From<crate::side::SideError> for ApiError {
    fn from(error: crate::side::SideError) -> Self {
        use crate::side::SideError as E;
        match error {
            E::NotFound => Self::new(ErrorCode::NotFound),
            E::UnsupportedHarness => refusal("unsupported_harness"),
            E::CapabilityMissing => Self::new(ErrorCode::CapabilityMissing),
            E::CodexSandboxUnavailable => Self::new(ErrorCode::CodexSandboxUnavailable),
            E::ParentIsSide => refusal("side_of_side"),
            E::NoNativeId => refusal("side_not_started"),
            E::ParentBusy => refusal("side_parent_busy"),
            E::Live => refusal("run_in_progress"),
            E::Busy => ApiError::new(ErrorCode::DbUnavailable),
            E::GuardedCopy => ApiError::new(ErrorCode::InvalidState),
            E::NamedProfile => refusal("go_side_unsupported"),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::branches::BranchError> for ApiError {
    fn from(error: crate::branches::BranchError) -> Self {
        use crate::branches::BranchError as E;
        match error {
            E::NotFound => Self::new(ErrorCode::NotFound),
            E::SideChat => refusal("branch_side_chat"),
            E::NotOwnerInput => refusal("branch_not_owner_input"),
            E::NotDelivered => refusal("branch_input_not_delivered"),
            E::InputRewound => refusal("branch_input_rewound"),
            E::NamedProfile => refusal("go_branch_unsupported"),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::rewinds::RewindError> for ApiError {
    fn from(error: crate::rewinds::RewindError) -> Self {
        use crate::rewinds::RewindError as E;
        match error {
            E::NotFound => Self::new(ErrorCode::NotFound),
            E::Refused(why) => refusal(why.as_str()),
            E::Stale => refusal("rewind_stale"),
            E::Dispatched => refusal("rewind_dispatched"),
            E::IdempotencyConflict => Self::new(ErrorCode::IdempotencyConflict),
            E::ProviderBusy => Self::new(ErrorCode::DbUnavailable),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::conversations::SettingsError> for ApiError {
    fn from(error: crate::conversations::SettingsError) -> Self {
        use crate::conversations::SettingsError as E;
        Self::new(match error {
            E::NotFound => ErrorCode::NotFound,
            E::ModelUnknown => ErrorCode::ModelUnknown,
            E::ModelNotInCatalog { model, machine } => {
                return Self::new(ErrorCode::ModelNotInCatalog).with_details(ErrorDetails {
                    model: Some(model),
                    machine: Some(machine.to_string()),
                    ..Default::default()
                });
            }
            E::CapabilityMissing => ErrorCode::CapabilityMissing,
            E::EffortNotAllowed => ErrorCode::EffortNotAllowed,
            E::PermissionModeUnknown => ErrorCode::PermissionModeUnknown,
            E::CodexSandboxUnavailable => ErrorCode::CodexSandboxUnavailable,
            E::PresetUnknown => ErrorCode::ProfileUnknown,
            E::MidsessionUnsupported => ErrorCode::SettingsMidsessionUnsupported,
            E::NamedConversation => return refusal("named_conversation"),
            E::IdempotencyConflict => ErrorCode::IdempotencyConflict,
            E::Db(error) => return error.into(),
        })
    }
}

impl From<crate::crunch::CrunchError> for ApiError {
    fn from(error: crate::crunch::CrunchError) -> Self {
        use crate::crunch::CrunchError as E;
        match error {
            E::NotFound => Self::new(ErrorCode::NotFound),
            E::InvalidState => Self::new(ErrorCode::InvalidState),
            E::NotPending => Self::new(ErrorCode::NotPending),
            E::IdempotencyConflict => Self::new(ErrorCode::IdempotencyConflict),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::scheduler::ScheduleError> for ApiError {
    fn from(error: crate::scheduler::ScheduleError) -> Self {
        use crate::scheduler::ScheduleError as E;
        match error {
            E::NotFound => Self::new(ErrorCode::NotFound),
            E::NotPending => Self::new(ErrorCode::NotPending),
            E::TimeOutOfRange => Self::new(ErrorCode::ScheduleTimeOutOfRange),
            E::TooManyPending => Self::new(ErrorCode::TooManyScheduled),
            E::InvalidContent(reason) => match ErrorReason::parse(reason) {
                Some(_) => refusal(reason),
                None => invalid_field("content"),
            },
            E::Attachment(error) => error.into(),
            E::IdempotencyConflict => Self::new(ErrorCode::IdempotencyConflict),
            E::Db(error) => error.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveReason {
    Crunch,
    Scheduled,
    LiveExecution,
}

/// Детали ответа владельцу; содержимое решения не должно попадать в журналы ошибок.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct ErrorDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub reasons: Option<Vec<ArchiveReason>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub winner_decision: Option<super::conversations::DecisionBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(
        nullable = false,
        pattern = "^(open|decision_saved|decision_transmitting|decision_applied|decision_unconfirmed|decision_not_applied|closed_without_decision)$"
    )]
    pub current_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = ErrorReason, nullable = false)]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub question_id: Option<String>,
    /// Поле запроса, которое не прошло проверку (`preset_invalid`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub field: Option<String>,
    /// Текущая версия пресета (`preset_revision_conflict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub current_revision: Option<i64>,
    /// Актуальный общий черновик (`draft_revision_conflict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub draft: Option<crate::drafts::DraftView>,
    /// Разбор кандидатов маршрута (`no_executor_available`): не текст в `reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub candidates: Option<Vec<crate::session_tools::routing::Considered>>,
    /// Ближайший сброс лимита провайдера (`no_executor_available`) или квоты
    /// Artificial Analysis (`benchmarks_budget_low`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub nearest_reset: Option<chrono::DateTime<chrono::Utc>>,
    /// Когда ручное обновление снова разрешено (`benchmarks_refresh_too_soon`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub retry_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Нарушенные пороги стража машины (`machine_busy`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub violations: Option<Vec<String>>,
    /// Отказ «Запустить сейчас» (`spawn_refused`): код, сообщение и состояние элемента.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub spawn_refusal: Option<crate::session_tools::spawn_queue::SpawnRefusal>,
    /// Через сколько секунд повторить попытку входа (`too_many_attempts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub retry_after_seconds: Option<u64>,
    /// Текущая версия записи памяти (`version_conflict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub current_version: Option<i32>,
    /// Класс находки детектора секретов (`looks_like_secret`); значение не возвращается.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub class: Option<String>,
    /// Запись, которая уже держит тему (`subject_exists`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub existing_id: Option<Uuid>,
    /// Версия записи, которая уже держит тему (`subject_exists`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub existing_version: Option<i32>,
    /// Предел записей домена (`domain_full`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub limit: Option<u32>,
    /// Текущий отпечаток файла (`changed_on_disk`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub current_digest: Option<String>,
    /// Подробность отказа обновлялки: имена сервисов, файлов и переменных, без значений.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub detail: Option<String>,
    /// Модель отказа `model_not_in_catalog`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub model: Option<String>,
    /// Машина отказа `model_not_in_catalog`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub machine: Option<String>,
}

impl ErrorDetails {
    pub fn archive_active(reasons: Vec<ArchiveReason>) -> Self {
        Self {
            reasons: Some(reasons),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub scope: ErrorScope,
    pub retry: Retry,
    pub message: &'static str,
    pub details: Option<Box<ErrorDetails>>,
    pub correlation_id: Uuid,
    /// Текущее смещение загрузки вложения для заголовка `Upload-Offset`.
    pub upload_offset: Option<u64>,
    /// Ошибка получена из временного сбоя базы (40P01/40001), а не из любого `Internal`.
    transient: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: &'static str,
    pub scope: ErrorScope,
    pub retry: Retry,
    pub correlation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub details: Option<Box<ErrorDetails>>,
}

#[derive(Serialize, ToSchema)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

tokio::task_local! {
    static CORRELATION: Uuid;
}

/// Идентификатор корреляции текущего запроса; вне запроса его нет.
pub fn current_correlation() -> Option<Uuid> {
    CORRELATION.try_with(|id| *id).ok()
}

pub(crate) async fn with_correlation<F: Future>(id: Uuid, future: F) -> F::Output {
    CORRELATION.scope(id, future).await
}

impl ApiError {
    pub fn new(code: ErrorCode) -> Self {
        Self {
            status: code.status(),
            code,
            scope: code.scope(),
            retry: code.retry(),
            message: code.message(),
            details: None,
            correlation_id: current_correlation().unwrap_or(Uuid::nil()),
            upload_offset: None,
            transient: false,
        }
    }

    pub fn with_details(mut self, details: ErrorDetails) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    pub(crate) fn transient(&self) -> bool {
        self.transient
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code.as_str())
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let correlation_id = if self.correlation_id.is_nil() {
            current_correlation().unwrap_or_else(Uuid::now_v7)
        } else {
            self.correlation_id
        };
        let body = ErrorEnvelope {
            error: ErrorBody {
                code: self.code,
                message: self.message,
                scope: self.scope,
                retry: self.retry,
                correlation_id,
                details: self.details,
            },
        };
        let mut response = (self.status, Json(body)).into_response();
        if let Some(offset) = self.upload_offset {
            response
                .headers_mut()
                .insert("upload-offset", axum::http::HeaderValue::from(offset));
        }
        response
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        let info = dberr::describe(&error);
        let mut api = ApiError::new(if info.is_unavailable() {
            ErrorCode::DbUnavailable
        } else {
            ErrorCode::Internal
        });
        // Повторять имеет смысл только временный сбой самой базы, а не всякий
        // `Internal`: детерминированный отказ не изменится от второй попытки.
        api.transient = crate::db::is_transient(&error);
        tracing::error!(
            kind = "db_error",
            sqlstate = info.sqlstate.as_deref().unwrap_or("-"),
            constraint = info.constraint.as_deref().unwrap_or("-"),
            class = info.class,
            correlation_id = %api.correlation_id,
            "database error"
        );
        api
    }
}

impl From<crate::secrets::SecretError> for ApiError {
    fn from(error: crate::secrets::SecretError) -> Self {
        use crate::secrets::SecretError as E;
        match error {
            E::NotFound | E::ConversationNotFound => Self::new(ErrorCode::NotFound),
            E::NotOpen => Self::new(ErrorCode::NotOpen),
            E::OwnerStopped => Self::new(ErrorCode::ConversationClosed),
            E::SessionNotRunning => Self::new(ErrorCode::SessionNotRunning),
            E::Rewinding => refusal("rewind_retiring"),
            E::NotDelivered => Self::new(ErrorCode::NotDelivered),
            E::MachineOffline => Self::new(ErrorCode::MachineOffline),
            E::Limit => Self::new(ErrorCode::Limit),
            E::TooLarge => Self::new(ErrorCode::ResourceLimit),
            E::InvalidName | E::InvalidPurpose => Self::new(ErrorCode::InvalidRequest)
                .with_details(ErrorDetails {
                    field: Some("name".into()),
                    ..Default::default()
                }),
            E::Database(error) => error.into(),
        }
    }
}

impl From<IdempotencyConflict> for ApiError {
    fn from(_: IdempotencyConflict) -> Self {
        ApiError::new(ErrorCode::IdempotencyConflict)
    }
}

impl From<SubmitError> for ApiError {
    fn from(error: SubmitError) -> Self {
        match error {
            SubmitError::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            SubmitError::KeyRaceLost => ApiError::new(ErrorCode::Internal),
            SubmitError::Attachment(error) => error.into(),
            SubmitError::InvalidRequest {
                reason: "invalid_retry",
            } => {
                let mut error = ApiError::new(ErrorCode::InvalidRequest);
                error.status = StatusCode::UNPROCESSABLE_ENTITY;
                error
            }
            SubmitError::InvalidRequest { reason } => refusal(reason),
            SubmitError::InvalidContent { .. } => invalid_field("content"),
            SubmitError::QueueFull { .. } => ApiError::new(ErrorCode::QueueFull),
            SubmitError::ResourceLimit { .. } => ApiError::new(ErrorCode::ResourceLimit),
            SubmitError::ConversationNotFound => ApiError::new(ErrorCode::NotFound),
            SubmitError::SystemConversation => ApiError::new(ErrorCode::SystemConversation),
            SubmitError::ConversationClosed => ApiError::new(ErrorCode::ConversationClosed),
            SubmitError::GuardedCopy => ApiError::new(ErrorCode::InvalidState),
            SubmitError::CodexSandboxUnavailable => {
                ApiError::new(ErrorCode::CodexSandboxUnavailable)
            }
            SubmitError::Db(error) => error.into(),
        }
    }
}

impl From<ControlError> for ApiError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::NotFound => ApiError::new(ErrorCode::NotFound),
            ControlError::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            ControlError::InvalidRequest { reason } => refusal(reason),
            ControlError::CodexSandboxUnavailable => {
                ApiError::new(ErrorCode::CodexSandboxUnavailable)
            }
            ControlError::GuardedCopy => ApiError::new(ErrorCode::InvalidState),
            ControlError::AttachmentUnsupported => ApiError::new(ErrorCode::AttachmentUnsupported),
            ControlError::Db(error) => error.into(),
        }
    }
}

impl From<crate::deletion::DeleteError> for ApiError {
    fn from(error: crate::deletion::DeleteError) -> Self {
        use crate::deletion::DeleteError;
        match error {
            DeleteError::NotFound => ApiError::new(ErrorCode::NotFound),
            DeleteError::Deleted => ApiError::new(ErrorCode::ConversationDeleted),
            DeleteError::Live => ApiError::new(ErrorCode::ConversationLive),
            DeleteError::WorktreeNotRemoved => ApiError::new(ErrorCode::WorktreeNotRemoved),
            DeleteError::Referenced | DeleteError::NotTrashed => {
                ApiError::new(ErrorCode::InvalidState)
            }
            DeleteError::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            DeleteError::Busy => ApiError::new(ErrorCode::DbUnavailable),
            DeleteError::Db(error) => error.into(),
        }
    }
}

impl From<ExecutionError> for ApiError {
    fn from(error: ExecutionError) -> Self {
        match error {
            ExecutionError::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            ExecutionError::AlreadyLive { .. } => ApiError::new(ErrorCode::ExecutionAlreadyLive),
            ExecutionError::ConversationNotFound => ApiError::new(ErrorCode::NotFound),
            ExecutionError::ConversationClosed => ApiError::new(ErrorCode::ConversationClosed),
            ExecutionError::MachineIsRunner => ApiError::new(ErrorCode::MachineIsRunner),
            ExecutionError::SystemConversation => ApiError::new(ErrorCode::SystemConversation),
            ExecutionError::HarnessAuthRequired => ApiError::new(ErrorCode::HarnessAuthRequired),
            ExecutionError::WorktreeRemoved => ApiError::new(ErrorCode::WorktreeRemoved),
            ExecutionError::CodexSandboxUnavailable => {
                ApiError::new(ErrorCode::CodexSandboxUnavailable)
            }
            ExecutionError::ParentRewinding => refusal("side_parent_busy"),
            ExecutionError::ProviderBusy => ApiError::new(ErrorCode::DbUnavailable),
            ExecutionError::BranchUnconfirmed => refusal("unconfirmed_delivery"),
            ExecutionError::GuardedCopy => ApiError::new(ErrorCode::InvalidState),
            ExecutionError::NamedBindingRequired => refusal("named_conversation"),
            ExecutionError::InvalidTransition { .. } => ApiError::new(ErrorCode::InvalidState),
            ExecutionError::Db(error) => error.into(),
        }
    }
}

impl From<crate::session_tools::accept::AcceptError> for ApiError {
    fn from(error: crate::session_tools::accept::AcceptError) -> Self {
        use crate::session_tools::accept::AcceptError as E;
        match error {
            E::NotFound | E::NotParent => ApiError::new(ErrorCode::NotFound),
            E::NotDelegated => ApiError::new(ErrorCode::NotDelegated),
            E::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            E::Busy => ApiError::new(ErrorCode::DbUnavailable),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::go_owner::OwnerChatError> for ApiError {
    fn from(error: crate::go_owner::OwnerChatError) -> Self {
        use crate::go_owner::OwnerChatError as E;
        fn named(error: crate::go_named::NamedError) -> ApiError {
            use crate::go_named::NamedError as N;
            match error {
                N::Create(error) => error.into(),
                N::Submit(error) => error.into(),
                N::Execution(error) => error.into(),
                N::Db(error) => error.into(),
                N::ModelNotDeclared => refusal("go_model_not_declared"),
                N::Invalid("effort_not_declared") => ApiError::new(ErrorCode::EffortNotAllowed),
                N::Invalid("conversation_closed") => ApiError::new(ErrorCode::ConversationClosed),
                N::Invalid("machine_not_found") => ApiError::new(ErrorCode::MachineNotFound),
                N::Invalid("legacy_intent" | "explicit_account_mismatch") => {
                    invalid_field("go_intent")
                }
                N::Invalid(_) => ApiError::new(ErrorCode::InvalidRequest),
                N::DeclarationMissing | N::DeclarationChanged(_) => {
                    refusal("go_declaration_changed")
                }
                N::PairNotNamed | N::PairConflict(_) => refusal("go_pair_conflict"),
                N::PricingMismatch | N::PricingUnavailable => refusal("go_pricing_unavailable"),
                N::PolicyDenied(_) => refusal("go_policy_refused"),
                N::QuotaUnavailable(_) | N::FreeBlocked => refusal("go_quota_blocked"),
                N::RotationBlocked(_) => refusal("go_rotation_blocked"),
                N::ImmutableConflict(_) | N::ConversationMismatch => refusal("go_binding_conflict"),
                N::ConversationNotFound => ApiError::new(ErrorCode::NotFound),
                N::InputState(_) => refusal("input_not_queued"),
                N::GuardedCopy => ApiError::new(ErrorCode::InvalidState),
                N::Unsupported => ApiError::new(ErrorCode::CapabilityMissing),
                N::NoLiveExecution => refusal("no_live_execution"),
            }
        }
        fn account(error: crate::go_accounts::GoAccountError) -> ApiError {
            use crate::go_accounts::GoAccountError as G;
            match error {
                G::Route(crate::session_tools::routing::RouteError::NoExecutor {
                    considered,
                    reset,
                }) => crate::conversations::RouteRefusal::NoExecutor { considered, reset }.into(),
                G::Route(crate::session_tools::routing::RouteError::UnknownTask { .. }) => {
                    ApiError::new(ErrorCode::TaskTypeUnknown)
                }
                G::Policy(error) => policy(error),
                G::Named(error) => named(error),
                G::Invalid("machine_not_found") => ApiError::new(ErrorCode::MachineNotFound),
                G::Invalid("legacy_intent" | "explicit_account_mismatch") => {
                    invalid_field("go_intent")
                }
                G::Invalid("turn_assignment" | "turn_pair" | "chat_not_started") => {
                    refusal("go_binding_conflict")
                }
                G::Invalid(_) => ApiError::new(ErrorCode::InvalidRequest),
                G::LegacySelected => ApiError::new(ErrorCode::NoExecutorAvailable),
                G::Db(error) => error.into(),
            }
        }
        fn policy(error: crate::go_policy::GoPolicyError) -> ApiError {
            use crate::go_policy::GoPolicyError as P;
            match error {
                P::Db(error) => error.into(),
                P::Invalid(_) => ApiError::new(ErrorCode::InvalidRequest),
                P::Conflict(_) => ApiError::new(ErrorCode::StaleRevision),
                P::ApprovalConflict(_) => refusal("go_policy_refused"),
                P::ApprovalNotFound | P::ConversationNotFound => ApiError::new(ErrorCode::NotFound),
            }
        }
        match error {
            E::Create(error) => (*error).into(),
            E::Settings(error) => error.into(),
            E::Submit(error) => error.into(),
            E::Control(error) => error.into(),
            E::GoAccount(error) => account(error),
            E::Named(error) => named(error),
            E::Policy(error) => policy(error),
            E::InvalidField(field) => invalid_field(field),
            E::InvalidState(reason) => refusal(reason),
            E::AttachmentUnsupported => ApiError::new(ErrorCode::AttachmentUnsupported),
            E::MachineUnavailable => ApiError::new(ErrorCode::MachineUnavailable),
            E::CapabilityMissing => ApiError::new(ErrorCode::CapabilityMissing),
            E::NotFound => ApiError::new(ErrorCode::NotFound),
            E::IdempotencyConflict => ApiError::new(ErrorCode::IdempotencyConflict),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::conversations::CreateError> for ApiError {
    fn from(e: crate::conversations::CreateError) -> Self {
        use crate::conversations::CreateError as E;
        Self::new(match e {
            E::MachineNotFound => ErrorCode::MachineNotFound,
            E::MachineUnavailable => ErrorCode::MachineUnavailable,
            E::MachineIsRunner => ErrorCode::MachineIsRunner,
            E::CapabilityMissing => ErrorCode::CapabilityMissing,
            E::HarnessUnknown => ErrorCode::HarnessUnknown,
            E::ModelUnknown => ErrorCode::ModelUnknown,
            E::ModelNotInCatalog { model, machine } => {
                return Self::new(ErrorCode::ModelNotInCatalog).with_details(ErrorDetails {
                    model: Some(model),
                    machine: Some(machine.to_string()),
                    ..Default::default()
                });
            }
            E::EffortNotAllowed => ErrorCode::EffortNotAllowed,
            E::PermissionModeUnknown => ErrorCode::PermissionModeUnknown,
            E::CodexSandboxUnavailable => ErrorCode::CodexSandboxUnavailable,
            E::ProfileUnknown => ErrorCode::ProfileUnknown,
            E::WorkdirNotAllowed => ErrorCode::WorkdirNotAllowed,
            E::ResumeHarnessUnsupported => ErrorCode::ResumeHarnessUnsupported,
            E::Route(refusal) => return refusal.into(),
            E::Branch(error) => return error.into(),
            E::Submit(error) => return (*error).into(),
            // Делегата с родителем создаёт только спавн; у владельца родителя нет.
            E::DomainMismatch => return invalid_field("workdir"),
            E::Owner(error) => return (*error).into(),
            E::GroupNotFound => ErrorCode::GroupNotFound,
            E::Invalid(field) => return invalid_field(field),
            E::IdempotencyConflict => ErrorCode::IdempotencyConflict,
            E::Db(e) => return e.into(),
        })
    }
}
impl From<crate::conversations::RouteRefusal> for ApiError {
    fn from(refusal: crate::conversations::RouteRefusal) -> Self {
        use crate::conversations::RouteRefusal as R;
        match refusal {
            R::Disabled => invalid_field("route"),
            R::UnknownTask => Self::new(ErrorCode::TaskTypeUnknown),
            R::NoExecutor { considered, reset } => Self::new(ErrorCode::NoExecutorAvailable)
                .with_details(ErrorDetails {
                    candidates: Some(considered),
                    nearest_reset: reset,
                    ..Default::default()
                }),
            R::MachineBusy { violations } => {
                Self::new(ErrorCode::MachineBusy).with_details(ErrorDetails {
                    violations: Some(violations),
                    ..Default::default()
                })
            }
        }
    }
}
impl From<crate::conversations::UpdateError> for ApiError {
    fn from(e: crate::conversations::UpdateError) -> Self {
        use crate::conversations::UpdateError as E;
        Self::new(match e {
            E::NotFound => ErrorCode::NotFound,
            E::GroupNotFound => ErrorCode::GroupNotFound,
            E::Invalid(field) => return invalid_field(field),
            E::IdempotencyConflict => ErrorCode::IdempotencyConflict,
            E::ArchiveActive(reasons) => {
                return Self::new(ErrorCode::ArchiveActive).with_details(
                    ErrorDetails::archive_active(
                        reasons
                            .into_iter()
                            .filter_map(|r| match r {
                                "crunch" => Some(ArchiveReason::Crunch),
                                "scheduled" => Some(ArchiveReason::Scheduled),
                                "live_execution" => Some(ArchiveReason::LiveExecution),
                                _ => None,
                            })
                            .collect(),
                    ),
                );
            }
            E::Db(e) => return e.into(),
        })
    }
}
impl From<crate::groups::GroupError> for ApiError {
    fn from(e: crate::groups::GroupError) -> Self {
        use crate::groups::GroupError as E;
        Self::new(match e {
            E::NotFound => ErrorCode::NotFound,
            E::NameTaken => ErrorCode::GroupNameTaken,
            E::Invalid => ErrorCode::InvalidRequest,
            E::IdempotencyConflict => ErrorCode::IdempotencyConflict,
            E::Db(e) => return e.into(),
        })
    }
}

impl From<crate::presets::PresetError> for ApiError {
    fn from(e: crate::presets::PresetError) -> Self {
        use crate::presets::PresetError as E;
        match e {
            E::NotFound => Self::new(ErrorCode::PresetNotFound),
            E::Builtin => Self::new(ErrorCode::PresetBuiltin),
            E::RevisionConflict { current } => Self::new(ErrorCode::PresetRevisionConflict)
                .with_details(ErrorDetails {
                    current_revision: Some(current),
                    ..Default::default()
                }),
            E::TitleTaken => Self::new(ErrorCode::PresetTitleTaken),
            E::LimitReached => Self::new(ErrorCode::PresetLimitReached),
            E::Invalid { field } => {
                Self::new(ErrorCode::PresetInvalid).with_details(ErrorDetails {
                    field: Some(field.to_owned()),
                    ..Default::default()
                })
            }
            E::IdempotencyConflict => Self::new(ErrorCode::IdempotencyConflict),
            E::Db(e) => e.into(),
        }
    }
}

impl From<crate::message_snippets::MessageSnippetError> for ApiError {
    fn from(e: crate::message_snippets::MessageSnippetError) -> Self {
        use crate::message_snippets::MessageSnippetError as E;
        match e {
            E::NotFound => Self::new(ErrorCode::MessageSnippetNotFound),
            E::RevisionConflict { current } => Self::new(ErrorCode::MessageSnippetRevisionConflict)
                .with_details(ErrorDetails {
                    current_revision: Some(current),
                    ..Default::default()
                }),
            E::TitleTaken => Self::new(ErrorCode::MessageSnippetTitleTaken),
            E::LimitReached => Self::new(ErrorCode::MessageSnippetLimitReached),
            E::Invalid { field } => {
                Self::new(ErrorCode::MessageSnippetInvalid).with_details(ErrorDetails {
                    field: Some(field.to_owned()),
                    ..Default::default()
                })
            }
            E::IdempotencyConflict => Self::new(ErrorCode::IdempotencyConflict),
            E::Db(e) => e.into(),
        }
    }
}

impl From<crate::memory::store::MemoryError> for ApiError {
    fn from(error: crate::memory::store::MemoryError) -> Self {
        use crate::memory::store::MemoryError as E;
        match error {
            E::LooksLikeSecret { class } => {
                Self::new(ErrorCode::LooksLikeSecret).with_details(ErrorDetails {
                    class: Some(class.as_str().to_owned()),
                    ..Default::default()
                })
            }
            E::TooLarge { .. } => Self::new(ErrorCode::ResourceLimit),
            E::SubjectExists { id, version } => {
                Self::new(ErrorCode::SubjectExists).with_details(ErrorDetails {
                    existing_id: Some(id),
                    existing_version: Some(version),
                    ..Default::default()
                })
            }
            E::VersionConflict { current_version } => Self::new(ErrorCode::VersionConflict)
                .with_details(ErrorDetails {
                    current_version: Some(current_version),
                    ..Default::default()
                }),
            E::NotFound | E::MemoryUnavailable => Self::new(ErrorCode::NotFound),
            // Лимит записей считают для агента; владельца он не касается.
            E::RateLimited { .. } => Self::new(ErrorCode::TooManyRequests),
            E::DomainFull { limit } => {
                Self::new(ErrorCode::DomainFull).with_details(ErrorDetails {
                    limit: Some(limit),
                    ..Default::default()
                })
            }
            E::BadLevel => Self::new(ErrorCode::BadLevel),
            E::Invalid { field } => invalid_field(field),
            E::Db(error) => error.into(),
        }
    }
}

impl From<crate::attachments::AttachmentError> for ApiError {
    fn from(error: crate::attachments::AttachmentError) -> Self {
        use crate::attachments::AttachmentError as E;
        let offset = error.upload_offset();
        let code = match error {
            E::NotFound => ErrorCode::NotFound,
            E::TooLarge | E::ExcessBytes { .. } | E::TooMany => ErrorCode::ResourceLimit,
            E::InvalidName | E::Invalid | E::BodyInterrupted { .. } => ErrorCode::InvalidRequest,
            E::ChecksumMismatch => ErrorCode::ChecksumMismatch,
            E::OffsetMismatch { .. } => ErrorCode::OffsetMismatch,
            E::UploadInProgress { .. } => ErrorCode::UploadInProgress,
            E::NotUploadable => ErrorCode::AttachmentNotUploadable,
            E::NotReady => ErrorCode::AttachmentNotReady,
            E::Unavailable => ErrorCode::AttachmentUnavailable,
            E::Unsupported => ErrorCode::AttachmentUnsupported,
            E::Conflict => ErrorCode::AttachmentConflict,
            E::InvalidState => ErrorCode::InvalidState,
            E::TooManyUploads => ErrorCode::TooManyRequests,
            E::CapabilityMissing => ErrorCode::CapabilityMissing,
            E::LimitsMismatch => ErrorCode::LimitsMismatch,
            E::IdempotencyConflict => ErrorCode::IdempotencyConflict,
            E::Db(error) => return error.into(),
            E::Blob(error) => {
                let api = ApiError::new(ErrorCode::Internal);
                tracing::error!(
                    kind = "attachment_blob_error",
                    error = %error,
                    correlation_id = %api.correlation_id,
                    "blob store failed"
                );
                return api;
            }
        };
        let mut api = ApiError::new(code);
        api.upload_offset = offset;
        api
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted_after<'a>(source: &'a str, marker: &str) -> Vec<&'a str> {
        source
            .match_indices(marker)
            .filter_map(|(at, _)| {
                let rest = &source[at + marker.len()..];
                rest.find('"').map(|end| &rest[..end])
            })
            .collect()
    }

    /// Причины, которые `control.rs` действительно отдаёт наружу: литералы в
    /// полях `reason` литералов `ControlError::InvalidRequest`. Совпадения в
    /// шаблонах `match` (`SubmitError::InvalidContent { reason: "empty" }`)
    /// отказами не являются.
    fn control_refusal_reasons(source: &str) -> Vec<&str> {
        const MARKER: &str = "ControlError::InvalidRequest";
        let mut reasons = Vec::new();
        let mut rest = source;
        while let Some(at) = rest.find(MARKER) {
            rest = &rest[at + MARKER.len()..];
            let Some(open) = rest.find('{') else { break };
            rest = &rest[open + 1..];
            let Some(field) = rest.trim_start().strip_prefix("reason:") else {
                continue;
            };
            let Some(literal) = field.trim_start().strip_prefix('"') else {
                continue;
            };
            if let Some(end) = literal.find('"') {
                reasons.push(&literal[..end]);
            }
        }
        reasons
    }

    #[test]
    fn control_refusals_ignore_match_patterns() {
        let source = r#"
            .map_err(|error| match error {
                SubmitError::InvalidContent { reason: "empty" } => {
                    ControlError::InvalidRequest {
                        reason: "empty_content",
                    }
                }
                _ => ControlError::InvalidRequest {
                    reason: "content_too_long",
                },
            })
        "#;
        assert_eq!(
            control_refusal_reasons(source),
            vec!["empty_content", "content_too_long"]
        );
    }

    #[test]
    fn every_control_refusal_reason_is_published() {
        let control = include_str!("../delivery/control.rs");
        let idempotency = include_str!("../idempotency.rs");
        let mut found = control_refusal_reasons(control);
        found.extend(quoted_after(idempotency, "Err(\""));
        assert!(!found.is_empty());
        let unlisted: Vec<_> = found
            .into_iter()
            .filter(|reason| ErrorReason::parse(reason).is_none())
            .collect();
        assert!(unlisted.is_empty(), "add to error_reasons!: {unlisted:?}");
    }

    #[test]
    fn native_input_immutable_refusal_is_published_409_invalid_state() {
        let reason = ErrorReason::parse("native_input_immutable").expect("published reason");
        assert_eq!(reason.as_str(), "native_input_immutable");
        assert_eq!(
            serde_json::to_value(reason).unwrap(),
            serde_json::json!("native_input_immutable")
        );
        assert_eq!(reason.code(), ErrorCode::InvalidState);
        let error = refusal(reason.as_str());
        assert_eq!(error.code, ErrorCode::InvalidState);
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.scope, ErrorScope::Delivery);
        assert_eq!(error.retry, Retry::Never);
        assert_eq!(error.message, "Действие недопустимо в текущем состоянии");
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|details| details.reason.as_deref()),
            Some("native_input_immutable")
        );
        let wire = serde_json::to_value(ErrorBody {
            code: error.code,
            message: error.message,
            scope: error.scope,
            retry: error.retry,
            correlation_id: Uuid::nil(),
            details: error.details,
        })
        .unwrap();
        assert_eq!(wire["code"], "invalid_state");
        assert_eq!(wire["details"]["reason"], "native_input_immutable");
        assert_eq!(wire["details"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn state_conflicts_answer_409_and_request_errors_400() {
        for reason in ErrorReason::ALL {
            let error = refusal(reason.as_str());
            assert_eq!(error.code, reason.code(), "{reason:?}");
            assert_eq!(
                error.details.as_ref().and_then(|d| d.reason.as_deref()),
                Some(reason.as_str())
            );
        }
        for reason in [
            "input_not_queued",
            "native_input_immutable",
            "revision_conflict",
            "steer_in_flight",
            "no_running_turn",
            "hung_episode_resolved",
            "request_open",
            "compacting",
            "unsupported_harness",
            "named_conversation",
            "run_in_progress",
            "no_live_execution",
            "attachment_not_ready",
            "attachment_unavailable",
            "attachment_not_found",
            "capability_missing",
            "conversation_closed",
        ] {
            assert_eq!(refusal(reason).status, StatusCode::CONFLICT, "{reason}");
        }
        for reason in [
            "invalid_idempotency_key",
            "empty_content",
            "nul_character",
            "content_too_long",
        ] {
            assert_eq!(refusal(reason).status, StatusCode::BAD_REQUEST, "{reason}");
        }
    }

    #[test]
    fn named_chat_guards_share_one_published_refusal() {
        let cases = [
            ApiError::from(SubmitError::InvalidRequest {
                reason: "named_conversation",
            }),
            ApiError::from(ControlError::InvalidRequest {
                reason: "named_conversation",
            }),
            ApiError::from(ExecutionError::NamedBindingRequired),
            ApiError::from(crate::conversations::SettingsError::NamedConversation),
        ];
        for error in cases {
            assert_eq!(error.code, ErrorCode::InvalidState);
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert_eq!(
                error
                    .details
                    .as_ref()
                    .and_then(|details| details.reason.as_deref()),
                Some("named_conversation")
            );
        }
        assert_eq!(
            ErrorReason::NamedConversation.code(),
            ErrorCode::InvalidState
        );
    }

    #[test]
    fn unknown_reason_stays_a_bare_invalid_request() {
        let error = refusal("something_new");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.details.is_none());
    }
}
