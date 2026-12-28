use prost::Message;

use crate::worker::v1::{
    Command, ContentBlock, GoExecutionBinding, GoInput, GoLegacySuppression, GoPricing, GoStart,
    GoSteer, GoUsagePoll, GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult,
    GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, JournalRecords,
    NamedGoCommandOutcome, NamedGoCommandOutcomeKind, SettingsOverride, command, content_block,
};

/// Учётная запись лимитов по умолчанию: её несёт всё, что не назвало другую.
pub const OWNER_ACCOUNT: &str = "owner";
/// Самая длинная метка учётной записи.
pub const MAX_ACCOUNT_BYTES: usize = 40;

/// Метка учётной записи лимитов: 1..40 знаков `[a-z0-9-]`.
pub fn valid_account(account: &str) -> bool {
    !account.is_empty()
        && account.len() <= MAX_ACCOUNT_BYTES
        && account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Метка из поля протокола: пустое поле у старого воркера значит `owner`.
pub fn account_or_owner(account: &str) -> &str {
    if account.is_empty() {
        OWNER_ACCOUNT
    } else {
        account
    }
}

pub const MAX_ATTACHMENT_BYTES: u64 = 104_857_600;
pub const MAX_ATTACHMENTS_PER_INPUT: usize = 10;
pub const MAX_ATTACHMENT_NAME_BYTES: usize = 255;
pub const MAX_METRICS_EXECUTIONS: usize = 256;
/// Картинка, на которую смотрел агент: крупнее показывается только путь и размер.
pub const MAX_MEDIA_BYTES: u64 = 20_971_520;
/// Файл, который агент отдаёт владельцу: не больше 50 МиБ.
pub const MAX_SHARE_BYTES: u64 = 52_428_800;
pub const MAX_SHARE_TITLE_BYTES: usize = 512;
pub const MAX_SHARE_NOTE_BYTES: usize = 4096;
pub const MEDIA_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Текст пресета инструкций агента: данные уровня сообщения, в лимит меты не входит.
pub const MAX_PRESET_TEXT_BYTES: usize = 65_536;
/// Аргументы одного вызова инструмента агента по каналу данных.
pub const MAX_AGENT_CALL_BYTES: usize = 262_144;

/// Подсказка следующего сообщения: длиннее обрезается по границе символа.
pub const MAX_PROMPT_SUGGESTION_BYTES: usize = 2048;

const MAX_GO_OPAQUE_ID_BYTES: usize = 128;
const MAX_GO_MODEL_BYTES: usize = 256;

fn valid_go_opaque_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_GO_OPAQUE_ID_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn valid_go_model(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_GO_MODEL_BYTES
        && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Структурная проверка привязки независимо от локального реестра: границы,
/// закрытый набор харнессов и только известный вид тарификации.
pub fn valid_go_binding(binding: &GoExecutionBinding) -> bool {
    valid_account(&binding.account)
        && valid_go_opaque_id(&binding.profile_id)
        && valid_go_opaque_id(&binding.binding_revision)
        && matches!(binding.harness.as_str(), "pi" | "opencode")
        && valid_go_model(&binding.model)
        && matches!(
            GoPricing::try_from(binding.pricing),
            Ok(GoPricing::Free | GoPricing::Paid)
        )
}

pub fn valid_go_start(value: &GoStart) -> bool {
    let (Some(binding), Some(start)) = (&value.binding, &value.start) else {
        return false;
    };
    valid_go_binding(binding) && start.harness == binding.harness && start.model == binding.model
}

fn valid_go_settings(binding: &GoExecutionBinding, settings: Option<&SettingsOverride>) -> bool {
    settings.is_none_or(|settings| settings.model.is_empty() || settings.model == binding.model)
}

pub fn valid_go_input(value: &GoInput) -> bool {
    let (Some(binding), Some(input)) = (&value.binding, &value.input) else {
        return false;
    };
    valid_go_binding(binding) && valid_go_settings(binding, input.settings.as_ref())
}

pub fn valid_go_steer(value: &GoSteer) -> bool {
    let (Some(binding), Some(steer)) = (&value.binding, &value.steer) else {
        return false;
    };
    valid_go_binding(binding) && valid_go_settings(binding, steer.settings.as_ref())
}

/// Закрытый список коротких причин отказа именованной команде Go. Неизвестная
/// причина сворачивается к общему отказу, чтобы провод и журнал не получили
/// недоверенную строку.
pub const NAMED_GO_REJECTION_REASON_CODES: &[&str] = &[
    "already_transmitted",
    "unsupported_command",
    "capability_missing",
    "resource_limit",
    "generation_mismatch",
    "stale_generation",
    "execution_closed",
    "hub_capability_missing",
    "harness_unavailable",
    "workdir_not_allowed",
    "workdir_not_canonical",
    "attachment_unavailable",
    "resume_transcript_missing",
    "supervisor_start_failed",
    "fork_failed",
    "unknown_profile",
    "go_profile_account_invalid",
    "go_profile_harness_invalid",
    "go_profile_confirmation_required",
    "go_profile_key_missing",
    "go_profile_key_too_large",
    "go_profile_key_invalid",
    "go_profile_key_interactive",
    "go_profile_already_exists",
    "go_profile_source_duplicate",
    "go_profile_not_found",
    "go_profile_revision_stale",
    "go_profile_rotation_busy",
    "go_profile_commit_uncertain",
    "go_profile_state_invalid",
    "go_profile_config_invalid",
    "go_profile_source_missing",
    "go_profile_source_changed",
    "go_profile_source_linked",
    "go_profile_source_overpermissive",
    "go_opencode_harness_disabled",
    "go_opencode_profile_mismatch",
    "go_opencode_identity_invalid",
    "go_opencode_state_invalid",
    "go_opencode_lock_timeout",
    "go_opencode_warmup_failed",
    "go_opencode_warmup_aborted",
    "go_opencode_warmup_crashed",
    "go_opencode_warmup_identity_changed",
    "go_opencode_draining",
    "go_profile_binding_invalid",
    "go_profile_model_disallowed",
    "go_profile_model_switch_unsupported",
    "go_profile_model_not_in_catalog",
    "go_profile_effort_unsupported",
    "go_profile_session_mismatch",
    "go_profile_projection_failed",
    "go_profile_harness_disabled",
    "go_profile_private_tmpfs_required",
    "go_registry_adapter_conflict",
    "go_profile_config_missing",
];

pub fn valid_named_go_rejection_reason(reason: &str) -> bool {
    NAMED_GO_REJECTION_REASON_CODES.contains(&reason)
}

pub fn normalize_named_go_rejection_reason(reason: &str) -> &'static str {
    NAMED_GO_REJECTION_REASON_CODES
        .iter()
        .copied()
        .find(|known| *known == reason)
        .unwrap_or("unsupported_command")
}

/// Верхняя граница закодированного исхода именованной команды.
pub const MAX_NAMED_GO_COMMAND_OUTCOME_BYTES: usize = 512;

/// Структурная проверка исхода именованной команды: канонические
/// идентификаторы, известный вид, причина только у отказа из закрытого списка.
pub fn valid_named_go_command_outcome(outcome: &NamedGoCommandOutcome) -> bool {
    let kind = match NamedGoCommandOutcomeKind::try_from(outcome.kind) {
        Ok(kind) => kind,
        Err(_) => return false,
    };
    if outcome.encoded_len() > MAX_NAMED_GO_COMMAND_OUTCOME_BYTES
        || !valid_go_pin_uuid(&outcome.command_id)
        || !valid_go_pin_uuid(&outcome.restore_generation)
        || !valid_go_pin_uuid(&outcome.connection_id)
        || outcome.dispatch_attempt == 0
        || i32::try_from(outcome.dispatch_attempt).is_err()
    {
        return false;
    }
    match kind {
        NamedGoCommandOutcomeKind::Unspecified => false,
        NamedGoCommandOutcomeKind::Rejected => valid_named_go_rejection_reason(&outcome.reason),
        NamedGoCommandOutcomeKind::Admitted
        | NamedGoCommandOutcomeKind::Duplicate
        | NamedGoCommandOutcomeKind::Stale
        | NamedGoCommandOutcomeKind::Collision
        | NamedGoCommandOutcomeKind::DroppedInvalidId => outcome.reason.is_empty(),
    }
}

/// Верхняя безопасная граница представимого времени провода: 9999-12-31T23:59:59.999Z.
pub const MAX_GO_EPOCH_MS: u64 = 253_402_300_799_999;
/// Верхняя безопасная граница секунд сброса, та же дата без миллисекунд.
pub const MAX_GO_EPOCH_SECONDS: u64 = 253_402_300_799;
/// Общий предел `Retry-After` для типизированного отказа опроса.
pub const MAX_GO_POLL_RETRY_AFTER_SECONDS: u32 = 3600;

fn valid_go_pin_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 || bytes.iter().all(|byte| *byte == b'0' || *byte == b'-') {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
    })
}

fn valid_go_poll_pins(
    account: &str,
    profile_id: &str,
    binding_revision: &str,
    attempt: u64,
    restore_generation: &str,
    connection_id: &str,
) -> bool {
    valid_account(account)
        && valid_go_pin_uuid(profile_id)
        && valid_go_pin_uuid(binding_revision)
        && attempt != 0
        && valid_go_pin_uuid(restore_generation)
        && valid_go_pin_uuid(connection_id)
}

pub fn valid_go_usage_poll(request: &GoUsagePoll) -> bool {
    valid_go_poll_pins(
        &request.account,
        &request.profile_id,
        &request.binding_revision,
        request.attempt,
        &request.restore_generation,
        &request.connection_id,
    )
}

fn valid_go_poll_window(window: &GoUsagePollWindow) -> bool {
    let Ok(status) = GoUsageWindowStatus::try_from(window.status) else {
        return false;
    };
    let known_status = matches!(
        status,
        GoUsageWindowStatus::Ok | GoUsageWindowStatus::RateLimited
    );
    known_status
        && window.percent.is_some_and(|percent| percent <= 100)
        && window.resets_at_seconds > 0
        && window.resets_at_seconds <= MAX_GO_EPOCH_SECONDS
        && window.resets_at_nanos < 1_000_000_000
}

fn valid_go_poll_success(success: &GoUsagePollSuccess) -> bool {
    success.fetched_at_ms > 0
        && success.fetched_at_ms <= MAX_GO_EPOCH_MS
        && success.rolling.as_ref().is_some_and(valid_go_poll_window)
        && success.weekly.as_ref().is_some_and(valid_go_poll_window)
        && success.monthly.as_ref().is_some_and(valid_go_poll_window)
}

fn valid_go_poll_failure(failure: &GoUsagePollFailure) -> bool {
    let Ok(code) = GoUsagePollFailureCode::try_from(failure.code) else {
        return false;
    };
    if matches!(code, GoUsagePollFailureCode::Unspecified) {
        return false;
    }
    let retry_allowed = matches!(
        code,
        GoUsagePollFailureCode::RateLimited | GoUsagePollFailureCode::ServerError
    );
    failure
        .retry_after_seconds
        .is_none_or(|seconds| retry_allowed && seconds <= MAX_GO_POLL_RETRY_AFTER_SECONDS)
}

/// Структурная проверка именованного результата без правил свежести: точная
/// корреляция, XOR исхода, полные окна, проценты с присутствием и безопасные сроки.
pub fn valid_go_usage_poll_result(result: &GoUsagePollResult) -> bool {
    valid_go_poll_pins(
        &result.account,
        &result.profile_id,
        &result.binding_revision,
        result.attempt,
        &result.restore_generation,
        &result.connection_id,
    ) && match (&result.success, &result.failure) {
        (Some(success), None) => valid_go_poll_success(success),
        (None, Some(failure)) => valid_go_poll_failure(failure),
        _ => false,
    }
}

/// Структурная проверка адресного статуса подавления: ровно одно допустимое
/// локальное имя учётной записи; списка владельца здесь нет.
pub fn valid_go_legacy_suppression(status: &GoLegacySuppression) -> bool {
    valid_account(&status.account)
}

pub const CAPABILITY_GO_LEGACY_SHUTDOWN_V1: &str = "go_legacy_shutdown_v1";
pub const CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1: &str = "go_legacy_suppression_ack_v1";

/// Проверка формы запроса. Принимающая сторона отдельно сверяет сеанс и пару.
pub fn valid_go_legacy_drain(request: &crate::worker::v1::GoLegacyDrain) -> bool {
    (valid_account(&request.account) || (request.machine_shutdown && request.account.is_empty()))
        && valid_go_pin_uuid(&request.connection_id)
        && valid_go_pin_uuid(&request.request_id)
        && (request.inspected_fence.is_empty()
            || (request.machine_shutdown && valid_go_pin_uuid(&request.inspected_fence)))
}

/// Пробелы по краям убраны, текст не длиннее `MAX_PROMPT_SUGGESTION_BYTES`; пустой — `None`.
pub fn bound_prompt_suggestion(text: &str) -> Option<String> {
    // NUL не хранится в тексте PostgreSQL.
    let text = text.replace('\0', "");
    let mut text = text.trim();
    if text.len() > MAX_PROMPT_SUGGESTION_BYTES {
        let mut end = MAX_PROMPT_SUGGESTION_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text = text[..end].trim_end();
    }
    (!text.is_empty()).then(|| text.to_owned())
}

/// Рабочая папка: входит в ключ `machine_workdirs`, длиннее не принимается и подсказка.
pub const MAX_WORKDIR_BYTES: usize = 2048;
pub const MAX_WORKDIR_SUGGESTIONS: usize = 30;
/// Историй Claude Code в одном ответе формы.
pub const MAX_CLAUDE_HISTORIES: usize = 50;
/// Путь пробы: данные уровня сообщения, длиннее не принимается и не отвечается.
pub const MAX_PROBE_PATH_BYTES: usize = 4096;
/// Столько байт начала файла проба отдаёт, когда просят больше.
pub const MAX_PROBE_HEAD_BYTES: u32 = 4096;
/// Строк в каталоге активного исполнения: больше — ответ не принимается целиком.
pub const MAX_SESSION_CATALOG_ENTRIES: usize = 256;
/// Байт закодированного ответа каталога исполнения.
pub const MAX_SESSION_CATALOG_REPLY_BYTES: usize = 65_536;
/// Имя навыка в каталоге исполнения: байты, не символы.
pub const MAX_SESSION_CATALOG_NAME_BYTES: usize = 64;

/// Подпись навыка каталога исполнения: те же строгие правила, что у проекции
/// Codex (`strict_name_ok` у воркера), — одна визуально однозначная компонента
/// пути без разделителей, управляющих и невидимых заполнителей.
pub fn valid_session_catalog_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_SESSION_CATALOG_NAME_BYTES
        || name.contains("..")
        || !name
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace() && ch != '/' && ch != '\\')
    {
        return false;
    }
    let first = name.chars().next().is_some_and(char::is_alphanumeric);
    let last = name.chars().last().is_some_and(char::is_alphanumeric);
    first
        && last
        && name.chars().all(|ch| {
            (ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                && !session_catalog_visually_unsafe(ch)
        })
}

// Невидимые заполнители: хангыльские U+115F/U+1160/U+3164/U+FFA0,
// кхмерские U+17B4/U+17B5 и прочие форматные знаки не различаются для глаза,
// хотя часть из них проходит проверку alphanumeric.
fn session_catalog_visually_unsafe(ch: char) -> bool {
    let code = ch as u32;
    matches!(code,
        0x00AD
        | 0x0300..=0x036F
        | 0x0483..=0x0489
        | 0x115F..=0x1160
        | 0x17B4..=0x17B5
        | 0x180E
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x2064
        | 0x20D0..=0x20F0
        | 0x3164
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFA0
        | 0xFFF9..=0xFFFB
        | 0xFDD0..=0xFDEF
        | 0x1BCA0..=0x1BCAF)
        || (code & 0xFFFE) == 0xFFFE
}

/// Крупных каталогов сборки в одном отчёте сторожа.
pub const MAX_WATCH_HOTSPOTS: usize = 15;
/// Переживших исполнение процессов в одном отчёте сторожа.
pub const MAX_WATCH_LEAKED: usize = 64;
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_MESSAGE_BYTES: usize = 1_048_576;
pub const MAX_INPUT_TEXT_BYTES: usize = 262_144;
pub const MAX_INPUT_META_BYTES: usize = 65_536;
pub const MAX_EVENT_BATCH_BYTES: usize = 524_288;
pub const MAX_FILE_CHUNK_BYTES: usize = 131_072;
pub const IPC_MAX_MESSAGE_BYTES: usize = 1_048_576;
pub const IPC_PROTOCOL_VERSION: u32 = 1;
/// Сопровождение пропускает неизвестное сообщение IPC и держит связь.
pub const IPC_CAP_IGNORE_UNKNOWN: &str = "ignore_unknown_v1";
/// Сопровождение принимает `CompactRequest`.
pub const IPC_CAP_COMPACT: &str = "compact_v1";
/// Сопровождение принимает `Deliver` с командой `SteerInput`.
pub const IPC_CAP_STEER: &str = "steer_v1";
/// Сопровождение принимает `goal` с командой `GoalCommand`.
pub const IPC_CAP_GOALS: &str = "goals_v1";
/// Сопровождение проверяет охрану `InterruptRequest` (`expected_turn_id`, `progress_checkpoint`)
/// по готовым событиям адаптера. Старое сопровождение поля игнорирует и прервало бы любой ход.
pub const IPC_CAP_GUARDED_INTERRUPT: &str = "guarded_interrupt_v1";
/// Сопровождение понимает `StopRequest.machine_shutdown` и срок `deadline_ms`.
pub const IPC_CAP_SHUTDOWN_STOP: &str = "shutdown_stop_v1";
/// Сопровождение принимает `RequestSessionCatalog` и отвечает `SessionCatalogReply`.
pub const IPC_CAP_SESSION_CATALOG_CODEX_V1: &str = "session_catalog_codex_v1";
/// Сопровождение принимает `RequestSessionCatalog` харнесса Pi и отвечает
/// `SessionCatalogReply` с проектной проекцией живого Pi.
pub const IPC_CAP_SESSION_CATALOG_PI_V1: &str = "session_catalog_pi_v1";
/// Сопровождение принимает `RequestSessionCatalog` OpenCode 2.4.6 и отвечает
/// `SessionCatalogReply` с проектной проекцией живого сервера.
pub const IPC_CAP_SESSION_CATALOG_OPENCODE_V1: &str = "session_catalog_opencode_v1";
/// Сопровождение принимает именованные конверты Go (`GoStart`, `GoDeliver`) и
/// сверяет неизменяемую привязку до запуска, подтверждения и передачи.
pub const IPC_CAP_GO_EXECUTION_V1: &str = "go_execution_v1";
/// Сопровождение принимает нативные конверты Go только при собственной
/// отдельной возможности; прежние возможности её не подразумевают.
pub const IPC_CAP_GO_NATIVE_EXECUTION_V1: &str =
    crate::go_native_execution::CAPABILITY_GO_NATIVE_EXECUTION_V1;
/// Всё, что объявляет эта сборка в `Attached.ipc_capabilities`.
pub const IPC_CAPABILITIES: &[&str] = &[
    IPC_CAP_IGNORE_UNKNOWN,
    IPC_CAP_COMPACT,
    IPC_CAP_STEER,
    IPC_CAP_GOALS,
    IPC_CAP_GUARDED_INTERRUPT,
    IPC_CAP_SHUTDOWN_STOP,
    IPC_CAP_SESSION_CATALOG_CODEX_V1,
    IPC_CAP_SESSION_CATALOG_PI_V1,
    IPC_CAP_SESSION_CATALOG_OPENCODE_V1,
    IPC_CAP_GO_EXECUTION_V1,
    IPC_CAP_GO_NATIVE_EXECUTION_V1,
];
pub const MAX_SJ_BATCH_RECORDS: usize = 256;
pub const MAX_BLOCK_DELTA_BYTES: usize = 16_384;
pub const BLOCK_FINAL_INLINE_MAX_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitError {
    InputText { actual: usize },
    InputMeta { actual: usize },
    InstructionsText { actual: usize },
    Message { actual: usize },
    EventBatch { actual: usize },
}

pub fn check_deliver_input(cmd: &Command) -> Result<(), LimitError> {
    let message_bytes = cmd.encoded_len();
    if message_bytes > MAX_MESSAGE_BYTES {
        return Err(LimitError::Message {
            actual: message_bytes,
        });
    }

    // Защищённые предложения проверяются по вложенным запускам и вводам, но
    // по всей команде целиком: обёртка входит и в общий предел выше, и в
    // мету ввода ниже. Копий на проверку не делается.
    let start_instructions = match &cmd.kind {
        Some(command::Kind::StartExecution(start)) => start.instructions.as_ref(),
        Some(command::Kind::GuardedStart(guarded)) => guarded
            .start
            .as_ref()
            .and_then(|start| start.instructions.as_ref()),
        Some(command::Kind::GoStart(go)) => go
            .start
            .as_ref()
            .and_then(|start| start.instructions.as_ref()),
        Some(command::Kind::GoNativeStart(go)) => go
            .start
            .as_ref()
            .and_then(|start| start.instructions.as_ref()),
        _ => None,
    };
    if let Some(instructions) = start_instructions
        && instructions.text.len() > MAX_PRESET_TEXT_BYTES
    {
        return Err(LimitError::InstructionsText {
            actual: instructions.text.len(),
        });
    }
    // У защищённого ввода без вложенного сообщения прежний путь сразу успешен.
    if matches!(
        &cmd.kind,
        Some(command::Kind::GuardedInput(guarded)) if guarded.input.is_none()
    ) {
        return Ok(());
    }
    let (content, settings): (Option<&[ContentBlock]>, Option<&SettingsOverride>) = match &cmd.kind
    {
        Some(command::Kind::DeliverInput(input)) => {
            (Some(input.content.as_slice()), input.settings.as_ref())
        }
        Some(command::Kind::GuardedInput(guarded)) => match guarded.input.as_ref() {
            Some(input) => (Some(input.content.as_slice()), input.settings.as_ref()),
            None => (None, None),
        },
        Some(command::Kind::GoInput(go)) => match go.input.as_ref() {
            Some(input) => (Some(input.content.as_slice()), input.settings.as_ref()),
            None => (None, None),
        },
        Some(command::Kind::GoSteer(go)) => match go.steer.as_ref() {
            Some(steer) => (Some(steer.content.as_slice()), steer.settings.as_ref()),
            None => (None, None),
        },
        Some(command::Kind::GoNativeInput(go)) => match go.input.as_ref() {
            Some(input) => (Some(input.content.as_slice()), input.settings.as_ref()),
            None => (None, None),
        },
        Some(command::Kind::GoNativeSteer(go)) => match go.steer.as_ref() {
            Some(steer) => (Some(steer.content.as_slice()), steer.settings.as_ref()),
            None => (None, None),
        },
        _ => return Ok(()),
    };
    let text_bytes = content
        .unwrap_or_default()
        .iter()
        .map(|block| match &block.block {
            Some(content_block::Block::Text(text)) => text.text.len(),
            Some(content_block::Block::Attachment(_)) | None => 0,
        })
        .sum::<usize>();
    if text_bytes > MAX_INPUT_TEXT_BYTES {
        return Err(LimitError::InputText { actual: text_bytes });
    }
    let instructions_bytes = settings
        .and_then(|settings| settings.instructions.as_ref())
        .map(|instructions| instructions.text.len())
        .unwrap_or(0);
    if instructions_bytes > MAX_PRESET_TEXT_BYTES {
        return Err(LimitError::InstructionsText {
            actual: instructions_bytes,
        });
    }

    let meta_bytes = message_bytes - text_bytes - instructions_bytes;
    if meta_bytes > MAX_INPUT_META_BYTES {
        return Err(LimitError::InputMeta { actual: meta_bytes });
    }

    Ok(())
}

pub fn check_record_batch(batch: &JournalRecords) -> Result<(), LimitError> {
    let actual = batch.encoded_len();
    if actual > MAX_EVENT_BATCH_BYTES {
        return Err(LimitError::EventBatch { actual });
    }

    Ok(())
}

pub fn check_ipc_message<M: Message>(message: &M) -> Result<(), LimitError> {
    let actual = message.encoded_len();
    if actual > IPC_MAX_MESSAGE_BYTES {
        return Err(LimitError::Message { actual });
    }

    Ok(())
}
